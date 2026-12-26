//! What the three clouds share: the app's setup, the login (a refresh token
//! kept through the platform, an access token in memory), and the rules their
//! files follow. Each cloud only knows its own API.

use crate::error::{Kind, StoreError};
use crate::http;
use crate::oauth::{self, PendingLogin, Provider, Redirect, TokenCache};
use crate::platform::Platform;
use crate::secret::Secret;
use crate::store::{Precondition, Revision, Store};
use crate::lock::Locks;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

/// What the app gives for a cloud (spec §7.1): its OAuth client and where the
/// login is kept. Client ids and secrets are the app's; SyncKit holds none.
#[derive(Debug, Clone)]
pub struct CloudSetup {
    pub client_id: String,
    /// Google's Desktop clients need their secret even with PKCE.
    pub client_secret: Option<String>,
    /// Where the browser's answer comes back (its port is registered with the provider).
    pub redirect: Redirect,
    /// The credential key the refresh token is kept under.
    pub credential_key: String,
}

/// A cloud: a store with a sign-in.
pub trait Cloud: Store {
    /// The cloud's login.
    fn login(&self) -> &Login;
}

/// A cloud's login: the refresh token kept through the platform, the access
/// token kept in memory while it lives.
pub struct Login {
    provider: Provider,
    platform: Arc<dyn Platform>,
    credential_key: String,
    tokens: TokenCache,
}

/// How often a renewal starts over when the login changed under it.
const RENEWAL_TRIES: usize = 3;

impl Login {
    /// The login for a provider, in the app's setup.
    pub(crate) fn new(provider: Provider, platform: Arc<dyn Platform>, setup: CloudSetup) -> Self {
        Login { provider, platform, credential_key: setup.credential_key, tokens: TokenCache::new() }
    }

    /// Whether a refresh token is kept (a sign-in happened).
    pub fn connected(&self) -> bool {
        self.platform.credential_get(&self.credential_key).is_some()
    }

    /// Starts a sign-in: open the returned login's `url` in the browser. A
    /// loopback login listens already; finish it with `finish`. A login on the
    /// app's scheme finishes with `finish_answer` when the answer comes back.
    pub fn begin(&self) -> Result<PendingLogin, StoreError> {
        if self.provider.client_id.is_empty() {
            return Err(StoreError::unsupported(format!("{} is not set up: the app gave no client id.", self.provider.label)));
        }
        oauth::begin(&self.provider, self.platform.as_ref())
    }

    /// Waits for the browser on the loopback address and keeps the login.
    pub fn finish(&self, login: PendingLogin) -> Result<(), StoreError> {
        let refresh = oauth::finish(&self.provider, login, self.kept())?;
        self.keep(&refresh)
    }

    /// Finishes a sign-in on the app's scheme with the address the browser
    /// came back to, and keeps the login.
    pub fn finish_answer(&self, answer: &str) -> Result<(), StoreError> {
        let refresh = oauth::finish_answer(&self.provider, self.platform.as_ref(), answer, self.kept())?;
        self.keep(&refresh)
    }

    /// Forgets the login, a sign-in still waiting for the browser, and the
    /// access token. The cloud's files stay where they are.
    pub fn disconnect(&self) {
        self.changing(|| {
            self.platform.credential_delete(&self.credential_key);
            if let Redirect::Scheme { pending_key, .. } = &self.provider.redirect {
                self.platform.credential_delete(pending_key);
            }
            self.tokens.clear();
        })
    }

    /// Runs `change` to the kept login (a sign-in, a disconnect, a renewal's
    /// result) while no other login on the same key in this process changes
    /// it, so a renewal compares and keeps in one step.
    fn changing<T>(&self, change: impl FnOnce() -> T) -> T {
        static LOGINS: OnceLock<Locks> = OnceLock::new();
        LOGINS.get_or_init(Locks::default).one_at_a_time(("login", &self.credential_key), change)
    }

    /// The kept refresh token.
    fn kept(&self) -> Option<Secret> {
        self.platform.credential_get(&self.credential_key)
    }

    /// Keeps the refresh token of a new sign-in, then drops an access token of
    /// an earlier account (in this order, so a sync running meanwhile can't
    /// keep the old account's token after the drop).
    fn keep(&self, refresh: &Secret) -> Result<(), StoreError> {
        self.changing(|| {
            self.platform.credential_set(&self.credential_key, refresh).map_err(StoreError::other)?;
            self.tokens.clear();
            Ok(())
        })
    }

    /// An access token: the kept one while it lives, else a fresh one.
    /// `NotConnected` when no sign-in happened. A provider that hands out a new
    /// refresh token with every refresh (Microsoft) has the newest one kept;
    /// a failed save leaves the kept one, which stays valid. A renewal keeps
    /// its tokens, or reports its failure, only while the login it renewed is
    /// still the one kept: after a disconnect or a new sign-in meanwhile it
    /// starts over from what is kept now. That holds for every login on the
    /// key in this process; the app changing the credential itself in the same
    /// moment can still lose to the renewal.
    pub(crate) fn access(&self) -> Result<Secret, StoreError> {
        for _ in 0..RENEWAL_TRIES {
            if let Some(token) = self.tokens.fresh() {
                return Ok(token);
            }
            let refresh = self.kept().ok_or_else(|| StoreError::new(Kind::NotConnected, format!("{} is not connected.", self.provider.label)))?;
            let renewed = self.provider.refresh(refresh.expose());
            let kept = self.changing(|| {
                if self.kept().as_ref() != Some(&refresh) {
                    return None;
                }
                Some(renewed.map(|(access, lives, rotated)| {
                    if let Some(fresh) = rotated {
                        let _ = self.platform.credential_set(&self.credential_key, &fresh);
                    }
                    self.tokens.keep(&access, lives);
                    access
                }))
            });
            if let Some(answer) = kept {
                return answer;
            }
        }
        Err(StoreError::new(Kind::Busy, format!("The {} login kept changing while it was renewed.", self.provider.label)))
    }

    /// Takes an access token as if a refresh had just handed it out.
    #[cfg(test)]
    pub(crate) fn assume(&self, access: &str) {
        self.tokens.keep(&Secret::new(access), 3600);
    }

    /// The `Authorization` header for a request, wiped when dropped.
    fn bearer(&self) -> Result<Secret, StoreError> {
        Ok(Secret::new(format!("Bearer {}", self.access()?.expose())))
    }

    /// Makes a request with the login: `request` gets the `Authorization`
    /// header's value. An access token the cloud turns down (401) is renewed
    /// once and the request made again, as a token may end before the time
    /// it was given for; a second 401 is the answer.
    pub(crate) fn authorized(&self, request: impl Fn(&str) -> Result<http::Reply, StoreError>) -> Result<http::Reply, StoreError> {
        let reply = self.settle(request(self.bearer()?.expose()))?;
        if reply.status != 401 {
            return Ok(reply);
        }
        self.tokens.clear();
        self.settle(request(self.bearer()?.expose()))
    }

    /// Sends a request with the login, and an optional content type.
    #[cfg(any(feature = "gdrive", feature = "onedrive"))]
    pub(crate) fn send(&self, method: &str, url: &str, content_type: Option<&str>, body: &[u8]) -> Result<http::Reply, StoreError> {
        let content_type = content_type.map(|value| ("Content-Type", value));
        self.send_with(method, url, content_type.as_slice(), body)
    }

    /// Sends a request with the login and these headers.
    #[cfg(any(feature = "gdrive", feature = "onedrive"))]
    pub(crate) fn send_with(&self, method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<http::Reply, StoreError> {
        self.authorized(|bearer| {
            let mut all = vec![("Authorization", bearer)];
            all.extend_from_slice(headers);
            http::send(method, url, &all, body)
        })
    }

    /// The answer when its status is one of `ok`, else the failure it
    /// stands for (`what` names the call in the message).
    pub(crate) fn expect(&self, reply: http::Reply, ok: &[u16], what: &str) -> Result<http::Reply, StoreError> {
        match ok.contains(&reply.status) {
            true => Ok(reply),
            false => self.settle(Err(http::from_reply(what, &reply))),
        }
    }

    /// Passes a call's outcome on; a turned-down login drops the access token,
    /// so the next call signs in again and says what is wrong instead of
    /// reusing a revoked token until it expires. A login that may not do
    /// this (`Forbidden`) keeps its token.
    pub(crate) fn settle<T>(&self, result: Result<T, StoreError>) -> Result<T, StoreError> {
        if matches!(&result, Err(e) if e.kind == Kind::SignIn) {
            self.tokens.clear();
        }
        result
    }
}

/// How often a download is tried while the file keeps changing under it.
#[cfg(any(feature = "gdrive", feature = "onedrive"))]
const DOWNLOAD_TRIES: usize = 3;

/// Reads a file whose download does not name its revision: `attempt` reads
/// the revision, downloads, and reads the revision again, answering `None`
/// when it moved meanwhile. A file that keeps changing through
/// `DOWNLOAD_TRIES` downloads is `Changed`.
#[cfg(any(feature = "gdrive", feature = "onedrive"))]
pub(crate) fn steady(path: &str, label: &str, attempt: impl Fn() -> Result<Option<(Vec<u8>, Revision)>, StoreError>) -> Result<(Vec<u8>, Revision), StoreError> {
    for _ in 0..DOWNLOAD_TRIES {
        if let Some(read) = attempt()? {
            return Ok(read);
        }
    }
    Err(changed(path, label))
}

/// Whether a revision read now is the one `tag` names.
#[cfg(any(feature = "dropbox", feature = "gdrive"))]
pub(crate) fn is_at(now: Option<Revision>, tag: &str) -> bool {
    matches!(now, Some(Revision::Strong(now)) if now == tag)
}

/// The failure a condition that no longer holds stands for: another device
/// wrote first.
pub(crate) fn changed(path: &str, label: &str) -> StoreError {
    StoreError::new(Kind::Changed, format!("{path} in {label} changed meanwhile"))
}

/// The revision a file's metadata names under `key`.
pub(crate) fn revision_in(metadata: &serde_json::Value, key: &str, label: &str) -> Result<Revision, StoreError> {
    metadata[key].as_str().map(|tag| Revision::Strong(tag.to_string())).ok_or_else(|| StoreError::data(format!("{label} named no revision of the file")))
}

/// The time a file's metadata names under `key`, for `Store::modified`;
/// `None` when it names none, or one that cannot be parsed.
pub(crate) fn time_in(metadata: &serde_json::Value, key: &str) -> Option<SystemTime> {
    rfc3339(metadata[key].as_str()?)
}

/// The time an RFC 3339 text names (`2026-12-26T10:20:30.5Z`), as the clouds
/// write their times.
fn rfc3339(text: &str) -> Option<SystemTime> {
    let number = |text: &str| text.bytes().all(|b| b.is_ascii_digit()).then(|| text.parse::<i64>().ok()).flatten();
    // Numbers of a fixed width, and what follows each.
    let field = |at: usize, width: usize, after: &[u8]| {
        let digits = text.get(at..at + width)?;
        after.contains(text.as_bytes().get(at + width)?).then(|| number(digits)).flatten()
    };
    let (year, month, day) = (field(0, 4, b"-")?, field(5, 2, b"-")?, field(8, 2, b"Tt ")?);
    let (hour, minute, second) = (field(11, 2, b":")?, field(14, 2, b":")?, field(17, 2, b".Zz+-")?);
    let zone_at = 19 + text[19..].find(['Z', 'z', '+', '-'])?;
    let (fraction, zone) = (&text[19..zone_at], &text[zone_at..]);
    let nanos = match fraction.strip_prefix('.') {
        Some(digits) if !digits.is_empty() => number(&format!("{:0<9.9}", digits))?,
        Some(_) => return None,
        None => 0,
    };
    let offset = match zone {
        "Z" | "z" => 0,
        _ => {
            let (hours, minutes) = zone[1..].split_once(':').filter(|(h, m)| h.len() == 2 && m.len() == 2)?;
            let seconds = number(hours)? * 3600 + number(minutes)? * 60;
            if zone.starts_with('-') { -seconds } else { seconds }
        }
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 => 28 + i64::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    // A leap second is written as 60.
    if !(1..=days_in_month).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days since 1970, counting years from March so a leap day is a year's last.
    let (y, m) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let days = y * 365 + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + day - 1 - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset;
    let whole = Duration::from_secs(seconds.unsigned_abs());
    let time = if seconds < 0 { SystemTime::UNIX_EPOCH.checked_sub(whole) } else { SystemTime::UNIX_EPOCH.checked_add(whole) };
    time?.checked_add(Duration::from_nanos(nanos.unsigned_abs()))
}

/// The revision a delete must find, from its condition: none, or `IfMatch`'s.
pub(crate) fn delete_tag<'a>(when: &'a Precondition, label: &str) -> Result<Option<&'a str>, StoreError> {
    match when {
        Precondition::None => Ok(None),
        Precondition::IfAbsent => Err(StoreError::unsupported("A delete can't wait for a file to be absent.")),
        Precondition::IfMatch(revision) => tag(revision, label).map(Some),
    }
}

/// The tag of a revision the cloud handed out: always a strong one. Any other
/// kind was never this cloud's, so a condition on it is a mistake in the caller.
pub(crate) fn tag<'a>(revision: &'a Revision, label: &str) -> Result<&'a str, StoreError> {
    match revision {
        Revision::Strong(tag) => Ok(tag),
        _ => Err(StoreError::unsupported(format!("{label} names its files' versions by its own tags, not by {revision:?}"))),
    }
}

/// Refuses a folder other than the app folder's root: the clouds keep their
/// files side by side.
pub(crate) fn root_only(dir: &str, label: &str) -> Result<(), StoreError> {
    match dir.trim_matches('/') {
        "" => Ok(()),
        _ => Err(StoreError::unsupported(format!("{label} keeps its files in one folder"))),
    }
}

/// A JSON answer, or `Data` naming what was being read.
pub(crate) fn json(body: &[u8], what: &str) -> Result<serde_json::Value, StoreError> {
    serde_json::from_slice(body).map_err(|e| StoreError::data(format!("{what} is not ours: {e}")))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::platform::Network;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A platform for tests: credentials in memory.
    #[derive(Default)]
    pub struct MemPlatform(pub Mutex<HashMap<String, String>>);

    impl Platform for MemPlatform {
        fn credential_get(&self, key: &str) -> Option<Secret> {
            self.0.lock().unwrap().get(key).map(|v| Secret::new(v.as_str()))
        }
        fn credential_set(&self, key: &str, value: &Secret) -> Result<(), String> {
            self.0.lock().unwrap().insert(key.into(), value.expose().into());
            Ok(())
        }
        fn credential_delete(&self, key: &str) {
            self.0.lock().unwrap().remove(key);
        }
        fn network(&self) -> Network {
            Network::Unmetered
        }
        fn open_browser(&self, _url: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// A login for tests whose token endpoint is the local `server`.
    fn login_at(server: &str, platform: Arc<dyn Platform>) -> Login {
        let mut cloud = provider(setup("key"));
        cloud.token_url = Box::leak(format!("{server}/token").into_boxed_str());
        Login::new(cloud, platform, setup("key"))
    }

    /// A provider for tests, with the setup's client.
    fn provider(setup: CloudSetup) -> Provider {
        Provider {
            label: "Cloud",
            authorize_url: "https://login.example/authorize",
            token_url: "https://login.example/token",
            scope: None,
            extra: &[],
            scope_on_token: false,
            client_id: setup.client_id,
            client_secret: setup.client_secret,
            redirect: setup.redirect,
        }
    }

    /// A setup with the given client id, keeping its login under "cloud".
    pub fn setup(client_id: &str) -> CloudSetup {
        CloudSetup {
            client_id: client_id.into(),
            client_secret: None,
            redirect: Redirect::Loopback { port: 0, path: "/cloud" },
            credential_key: "cloud".into(),
        }
    }

    #[test]
    fn without_a_login_a_cloud_is_not_connected() {
        let platform = Arc::new(MemPlatform::default());
        let login = Login::new(provider(setup("key")), platform.clone(), setup("key"));
        assert!(!login.connected());
        assert_eq!(login.access().unwrap_err().kind, Kind::NotConnected);
        login.keep(&Secret::new("refresh")).unwrap();
        assert!(login.connected());
        login.disconnect();
        assert!(platform.0.lock().unwrap().is_empty());
    }

    #[test]
    fn a_sign_in_on_the_app_scheme_waits_in_the_credential_store_once() {
        let platform = Arc::new(MemPlatform::default());
        let mut scheme = setup("key");
        scheme.redirect = Redirect::Scheme { uri: "app:/cb".into(), pending_key: "cloud-login".into() };
        let login = Login::new(provider(scheme.clone()), platform.clone(), scheme);
        let url = login.begin().unwrap().url;
        assert!(platform.0.lock().unwrap().contains_key("cloud-login"));
        let state = url::Url::parse(&url).unwrap().query_pairs().find(|(k, _)| k == "state").unwrap().1.into_owned();
        // A refusal in the browser still uses the waiting sign-in up.
        let refused = login.finish_answer(&format!("app:/cb?error=access_denied&state={state}"));
        assert_eq!(refused.unwrap_err().kind, Kind::SignIn);
        assert!(!platform.0.lock().unwrap().contains_key("cloud-login"));
        assert_eq!(login.finish_answer("app:/cb?code=c&state=s").unwrap_err().kind, Kind::SignIn);
    }

    #[test]
    fn a_token_turned_down_is_renewed_once() {
        let server = crate::http::tests::serve_requests_with_headers(|line, headers, _| {
            let bearer = headers.iter().find(|(name, _)| name == "authorization").map(|(_, value)| value.as_str()).unwrap_or_default();
            let (status, body) = match line.contains("/token") {
                true => (200, r#"{"access_token":"fresh","expires_in":3600}"#),
                false if bearer == "Bearer fresh" && !line.contains("/revoked") => (200, "ok"),
                false => (401, "no"),
            };
            crate::http::tests::respond(status, "", body)
        });
        let login = login_at(&server, Arc::new(MemPlatform::default()));
        login.keep(&Secret::new("refresh")).unwrap();
        let call = |path: &str| login.authorized(|bearer| http::send("GET", &format!("{server}{path}"), &[("Authorization", bearer)], &[]));
        login.assume("stale");
        assert_eq!(call("/api").unwrap().body, b"ok");
        // A second refusal is the answer, for the caller to sort.
        login.assume("stale");
        assert_eq!(call("/revoked").unwrap().status, 401);
    }

    /// A login whose token endpoint answers `access-<refresh>` and rotates
    /// the refresh token to `<refresh>+`, running `meanwhile` once during the
    /// first renewal.
    fn renewing(meanwhile: impl FnOnce(&Login) + Send + 'static) -> (Arc<Login>, Arc<MemPlatform>) {
        let platform = Arc::new(MemPlatform::default());
        let made = Arc::new(OnceLock::<Arc<Login>>::new());
        let (hook, served) = (Mutex::new(Some(meanwhile)), made.clone());
        let server = crate::http::tests::serve_requests(move |_, body| {
            let refresh = url::form_urlencoded::parse(body).find(|(k, _)| k == "refresh_token").unwrap().1.into_owned();
            if let Some(meanwhile) = hook.lock().unwrap().take() {
                meanwhile(served.get().unwrap());
            }
            let tokens = serde_json::json!({ "access_token": format!("access-{refresh}"), "expires_in": 3600, "refresh_token": format!("{refresh}+") });
            crate::http::tests::respond(200, "", &tokens.to_string())
        });
        let login = Arc::new(login_at(&server, platform.clone()));
        login.keep(&Secret::new("r1")).unwrap();
        let _ = made.set(login.clone());
        (login, platform)
    }

    #[test]
    fn a_renewal_keeps_the_rotated_token() {
        let (login, platform) = renewing(|_| {});
        assert_eq!(login.access().unwrap().expose(), "access-r1");
        assert_eq!(platform.credential_get("cloud").unwrap().expose(), "r1+");
    }

    #[test]
    fn a_disconnect_during_a_renewal_stays_a_disconnect() {
        let (login, platform) = renewing(|login| login.disconnect());
        assert_eq!(login.access().unwrap_err().kind, Kind::NotConnected);
        assert!(platform.0.lock().unwrap().is_empty());
        assert!(!login.connected());
    }

    #[test]
    fn a_login_the_app_deletes_during_a_renewal_stays_deleted() {
        let (login, platform) = renewing(|login| login.platform.credential_delete("cloud"));
        assert_eq!(login.access().unwrap_err().kind, Kind::NotConnected);
        assert!(platform.0.lock().unwrap().is_empty());
    }

    #[test]
    fn a_login_another_instance_renews_meanwhile_is_taken_up() {
        let (login, platform) = renewing(|login| login.platform.credential_set("cloud", &Secret::new("r9")).unwrap());
        assert_eq!(login.access().unwrap().expose(), "access-r9");
        assert_eq!(platform.credential_get("cloud").unwrap().expose(), "r9+");
    }

    #[test]
    fn a_sign_in_during_a_renewal_is_the_one_kept() {
        let (login, platform) = renewing(|login| login.keep(&Secret::new("r2")).unwrap());
        assert_eq!(login.access().unwrap().expose(), "access-r2", "the new account's token, renewed again");
        assert_eq!(platform.credential_get("cloud").unwrap().expose(), "r2+");
    }

    #[test]
    fn the_clouds_times_are_read_and_a_garbled_one_is_none() {
        let at = |seconds: u64, millis: u64| Some(SystemTime::UNIX_EPOCH + Duration::from_millis(seconds * 1000 + millis));
        for (text, time) in [
            ("1970-01-01T00:00:00Z", at(0, 0)),
            ("2020-09-13T12:26:40Z", at(1_600_000_000, 0)),
            ("2020-09-13T12:26:40.123Z", at(1_600_000_000, 123)),
            ("2020-09-13T12:26:40.5Z", at(1_600_000_000, 500)),
            ("2020-09-13T12:26:40.1230000009Z", at(1_600_000_000, 123)),
            ("2020-09-13T15:26:40+03:00", at(1_600_000_000, 0)),
            ("2020-09-13T06:56:40.5-05:30", at(1_600_000_000, 500)),
            ("2024-02-29T00:00:00Z", at(1_709_164_800, 0)),
            ("2024-03-01T00:00:00Z", at(1_709_251_200, 0)),
            ("2000-12-31T23:59:59Z", at(978_307_199, 0)),
            ("1969-12-31T23:59:59Z", SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(1))),
        ] {
            assert_eq!(rfc3339(text), time, "{text}");
        }
        for garbled in [
            "", "yesterday", "2020-09-13", "2020-09-13T12:26:40", "2020-09-13T12:26Z", "2020-13-13T12:26:40Z", "2020-00-13T12:26:40Z",
            "2023-02-29T00:00:00Z", "2020-09-00T12:26:40Z", "2020-09-13T24:26:40Z", "2020-09-13T12:26:40.Z", "2020-09-13T12:26:40.xZ", "2020-09-13T12:26:40Zz",
            "2020-09-13T12:26:40+3", "2020-09-13T12:26:40+0300", "+020-09-13T12:26:40Z", "2020-09-13T12:26:40é", "é020-09-13T12:26:40Z",
        ] {
            assert_eq!(rfc3339(garbled), None, "{garbled}");
        }
        assert_eq!(time_in(&serde_json::json!({ "time": 5 }), "time"), None);
    }

    #[test]
    fn a_cloud_without_a_client_id_says_so() {
        let login = Login::new(provider(setup("")), Arc::new(MemPlatform::default()), setup(""));
        assert_eq!(login.begin().err().map(|e| e.kind), Some(Kind::Unsupported));
    }

    #[test]
    fn the_clouds_take_only_their_own_tags_and_keep_one_folder() {
        assert_eq!(tag(&Revision::Strong("r1".into()), "Dropbox").unwrap(), "r1");
        assert_eq!(tag(&Revision::Hash("ab".into()), "Dropbox").unwrap_err().kind, Kind::Unsupported);
        assert!(root_only("", "Dropbox").is_ok() && root_only("/", "Dropbox").is_ok());
        assert!(root_only("books", "Dropbox").is_err());
    }
}
