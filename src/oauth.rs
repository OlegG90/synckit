//! Sign-in to the clouds (spec §4.4): OAuth 2 with PKCE (S256) in the system
//! browser, the answer coming back to a loopback address (desktop) or the
//! app's own scheme (a phone). A provider is data, not code: its addresses,
//! scopes and client come from the cloud's module and from the app.

use crate::error::{Kind, StoreError};
use crate::http;
use crate::platform::Platform;
use crate::secret::Secret;
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a loopback sign-in waits for the browser to come back.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
/// How long one connection to the loopback address may take to say what it wants.
const CONNECTION_TIME: Duration = Duration::from_secs(5);
/// The most of a request's first line read.
const REQUEST_LINE_BYTES: usize = 8 * 1024;
/// How long a scheme sign-in (a phone) waits for its answer.
const SCHEME_WAIT_MS: u64 = 15 * 60 * 1000;
/// How long a sign-in keeps trading its code while the network is out of
/// reach. A phone blocks an app's network while the browser is in front, so
/// the trade goes through once the person is back in the app; a desktop's
/// network is never blocked that way, so it fails at once.
#[cfg(target_os = "android")]
const CODE_TRADE_WAIT: Duration = Duration::from_secs(300);
#[cfg(not(target_os = "android"))]
const CODE_TRADE_WAIT: Duration = Duration::ZERO;
/// How long a sign-in waits between tries of its code trade.
const CODE_TRADE_PAUSE: Duration = Duration::from_secs(2);

/// Where the browser sends its answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redirect {
    /// `http://localhost:<port><path>`, heard on `::1` and `127.0.0.1` only.
    Loopback { port: u16, path: &'static str },
    /// The app's own scheme (`com.example.app:/oauth2redirect`), caught by an
    /// intent filter; the app hands the answer over. The sign-in waits under
    /// `pending_key` in the credential store, as the app may be ended while
    /// the browser is open.
    Scheme { uri: String, pending_key: String },
}

impl Redirect {
    /// The redirect address the provider is told.
    pub fn uri(&self) -> String {
        match self {
            Redirect::Loopback { port, path } => format!("http://localhost:{port}{path}"),
            Redirect::Scheme { uri, .. } => uri.clone(),
        }
    }
}

/// An OAuth provider as data.
#[derive(Debug, Clone)]
pub struct Provider {
    /// The cloud's name in messages.
    pub label: &'static str,
    pub authorize_url: &'static str,
    pub token_url: &'static str,
    pub scope: Option<&'static str>,
    /// Further authorize parameters (offline access, a consent screen).
    pub extra: &'static [(&'static str, &'static str)],
    /// Whether every token request names the scope (Microsoft).
    pub scope_on_token: bool,
    /// The app's client id.
    pub client_id: String,
    /// The app's client secret, where the provider requires one (Google's
    /// Desktop clients) even with PKCE.
    pub client_secret: Option<String>,
    pub redirect: Redirect,
}

impl Provider {
    /// The authorize address for a sign-in.
    pub(crate) fn auth_url(&self, challenge: &str, state: &str) -> String {
        let base = format!("{}?", self.authorize_url);
        let mut url = url::form_urlencoded::Serializer::for_suffix(base.clone(), base.len());
        url.append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect.uri())
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state);
        if let Some(scope) = self.scope {
            url.append_pair("scope", scope);
        }
        url.extend_pairs(self.extra);
        url.finish()
    }

    /// A token request's form: the grant's own fields, the client, and its
    /// secret and scope where the provider wants them.
    fn token_form(&self, grant: &[(&str, &str)]) -> String {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.append_pair("client_id", &self.client_id).extend_pairs(grant);
        if let Some(secret) = &self.client_secret {
            form.append_pair("client_secret", secret);
        }
        if let (true, Some(scope)) = (self.scope_on_token, self.scope) {
            form.append_pair("scope", scope);
        }
        form.finish()
    }

    /// Posts a token request; a 400 there means the refresh token or the code
    /// was turned down (`invalid_grant`), so it counts as a sign-in to redo.
    fn post(&self, form: &str) -> Result<Vec<u8>, StoreError> {
        let reply = http::send("POST", self.token_url, &[("Content-Type", "application/x-www-form-urlencoded")], form.as_bytes())?;
        let what = format!("{} login", self.label);
        match reply.status {
            200 => Ok(reply.body),
            400 => Err(StoreError { kind: Kind::SignIn, ..http::from_reply(&what, &reply) }),
            _ => Err(http::from_reply(&what, &reply)),
        }
    }

    /// Trades a refresh token for an access token, how long it lives, and the
    /// new refresh token when the provider hands one out with every refresh.
    pub(crate) fn refresh(&self, refresh: &str) -> Result<(Secret, u64, Option<Secret>), StoreError> {
        let form = zeroize::Zeroizing::new(self.token_form(&[("grant_type", "refresh_token"), ("refresh_token", refresh)]));
        let body = zeroize::Zeroizing::new(self.post(&form)?);
        let tokens = token_json(&body, self.label)?;
        let access = Secret::new(access_from(&tokens, self.label)?);
        let lives = tokens["expires_in"].as_u64().unwrap_or(3600);
        let rotated = tokens["refresh_token"].as_str().filter(|fresh| *fresh != refresh).map(Secret::new);
        Ok((access, lives, rotated))
    }

    /// Trades a sign-in's code for a refresh token, trying again while the
    /// network is out of reach (see `CODE_TRADE_WAIT`). A re-authorisation may
    /// come back without a new refresh token; the kept one goes on then.
    fn exchange(&self, code: &str, verifier: &str, kept: Option<Secret>) -> Result<Secret, StoreError> {
        let redirect = self.redirect.uri();
        let form = zeroize::Zeroizing::new(self.token_form(&[("grant_type", "authorization_code"), ("code", code), ("code_verifier", verifier), ("redirect_uri", &redirect)]));
        let body = zeroize::Zeroizing::new(retry_offline(|| self.post(&form), CODE_TRADE_WAIT, CODE_TRADE_PAUSE)?);
        let tokens = token_json(&body, self.label)?;
        access_from(&tokens, self.label)?;
        match tokens["refresh_token"].as_str() {
            Some(fresh) => Ok(Secret::new(fresh)),
            None => kept.ok_or_else(|| StoreError::new(Kind::SignIn, format!("login: {} gave no refresh token (ask for offline access again)", self.label))),
        }
    }
}

/// A token endpoint's answer.
fn token_json(body: &[u8], label: &str) -> Result<serde_json::Value, StoreError> {
    serde_json::from_slice(body).map_err(|e| StoreError::data(format!("{label} login: {e}")))
}

/// The access token in a token endpoint's answer.
fn access_from(tokens: &serde_json::Value, label: &str) -> Result<String, StoreError> {
    tokens["access_token"].as_str().map(str::to_string).ok_or_else(|| StoreError::data(format!("login: {label} gave no access token")))
}

/// Runs `attempt` until it succeeds, fails for another reason than an
/// unreachable network, or `wait` has passed.
fn retry_offline<T>(mut attempt: impl FnMut() -> Result<T, StoreError>, wait: Duration, pause: Duration) -> Result<T, StoreError> {
    let start = Instant::now();
    loop {
        match attempt() {
            Err(e) if e.kind == Kind::Offline && start.elapsed() < wait => std::thread::sleep(pause),
            result => return result,
        }
    }
}

/// An access token kept until shortly before it expires; it lives in memory only.
pub(crate) struct TokenCache(Mutex<Option<(Secret, Instant)>>);

impl TokenCache {
    pub(crate) const fn new() -> Self {
        TokenCache(Mutex::new(None))
    }

    /// The kept token, unless it is about to expire.
    pub(crate) fn fresh(&self) -> Option<Secret> {
        let kept = self.0.lock().unwrap();
        kept.as_ref().filter(|(_, until)| Instant::now() < *until).map(|(token, _)| token.clone())
    }

    /// Keeps a token for `lives` seconds, minus a minute of slack.
    pub(crate) fn keep(&self, token: &Secret, lives: u64) {
        let until = Instant::now() + Duration::from_secs(lives.saturating_sub(60));
        *self.0.lock().unwrap() = Some((token.clone(), until));
    }

    /// Forgets the token (a new sign-in, a disconnect, a refused token).
    pub(crate) fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }
}

/// A sign-in waiting for the browser: open `url`, then finish it.
pub struct PendingLogin {
    pub url: String,
    verifier: String,
    state: String,
    listener: Option<Loopback>,
}

/// Starts a sign-in. A loopback redirect listens now, so the browser always
/// lands; a scheme redirect keeps the sign-in in the credential store.
pub(crate) fn begin(provider: &Provider, platform: &dyn Platform) -> Result<PendingLogin, StoreError> {
    let verifier = random_string(64);
    let state = random_string(16);
    let url = provider.auth_url(&challenge(&verifier), &state);
    let listener = match &provider.redirect {
        Redirect::Loopback { port, .. } => Some(bind(*port)?),
        Redirect::Scheme { pending_key, .. } => {
            let kept = Secret::new(format!("{state} {verifier} {}", now_ms()));
            platform.credential_set(pending_key, &kept).map_err(|e| StoreError::new(Kind::Http { status: 0 }, e))?;
            None
        }
    };
    Ok(PendingLogin { url, verifier, state, listener })
}

/// Waits for the browser's code on the loopback address (or the timeout) and
/// trades it for the refresh token.
pub(crate) fn finish(provider: &Provider, login: PendingLogin, kept: Option<Secret>) -> Result<Secret, StoreError> {
    let listener = login.listener.ok_or_else(|| StoreError::unsupported("This sign-in comes back on the app's scheme."))?;
    let code = wait_for_code(listener, &login.state, provider.label)?;
    provider.exchange(&code, &login.verifier, kept)
}

/// Finishes a scheme sign-in with the address the browser came back to; the
/// waiting sign-in is used once, even when it fails.
pub(crate) fn finish_answer(provider: &Provider, platform: &dyn Platform, answer: &str, kept: Option<Secret>) -> Result<Secret, StoreError> {
    let Redirect::Scheme { pending_key, .. } = &provider.redirect else {
        return Err(StoreError::unsupported("This sign-in comes back on a loopback address."));
    };
    let waiting = platform.credential_get(pending_key).ok_or_else(|| sign_in("login: no sign-in is waiting"))?;
    platform.credential_delete(pending_key);
    let (state, verifier) = read_pending(waiting.expose(), now_ms())?;
    let code = code_in_answer(answer, &state, provider.label)?;
    provider.exchange(&code, &verifier, kept)
}

/// A sign-in failure.
fn sign_in(message: impl Into<String>) -> StoreError {
    StoreError::new(Kind::SignIn, message)
}

/// The state and verifier of a kept sign-in, unless it is malformed or older
/// than `SCHEME_WAIT_MS`.
fn read_pending(kept: &str, now: u64) -> Result<(String, String), StoreError> {
    let mut parts = kept.split(' ');
    let (Some(state), Some(verifier), Some(started)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(sign_in("login: no sign-in is waiting"));
    };
    let started: u64 = started.parse().map_err(|_| sign_in("login: no sign-in is waiting"))?;
    if now.saturating_sub(started) > SCHEME_WAIT_MS {
        return Err(sign_in("login: the sign-in took too long; connect again"));
    }
    Ok((state.into(), verifier.into()))
}

/// Milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// A random alphanumeric string, for PKCE verifiers and sign-in states.
pub(crate) fn random_string(len: usize) -> String {
    use rand::{distr::Alphanumeric, Rng};
    rand::rng().sample_iter(&Alphanumeric).take(len).map(char::from).collect()
}

/// The S256 challenge for a verifier.
fn challenge(verifier: &str) -> String {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// The loopback sockets a sign-in listens on: IPv6 and IPv4, since `localhost`
/// may resolve to either, and never any other interface (RFC 8252 §8.3).
struct Loopback(Vec<TcpListener>);

/// Listens on both loopback addresses where the system has them. The port is
/// fixed per store: it is part of the registered redirect.
fn bind(port: u16) -> Result<Loopback, StoreError> {
    let failed = |message: String| StoreError::new(Kind::Http { status: 0 }, message);
    let mut listeners = Vec::new();
    let mut failure = None;
    for address in [format!("[::1]:{port}"), format!("127.0.0.1:{port}")] {
        match TcpListener::bind(&address).and_then(|l| l.set_nonblocking(true).map(|_| l)) {
            Ok(listener) => listeners.push(listener),
            // Another program on the port would catch the browser's answer.
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Err(failed(format!("login: the redirect port is busy ({e})"))),
            // A system without IPv6 (or IPv4) loopback just has one address.
            Err(e) => failure = Some(e),
        }
    }
    match failure {
        Some(e) if listeners.is_empty() => Err(failed(format!("login: no loopback address to listen on ({e})"))),
        _ => Ok(Loopback(listeners)),
    }
}

/// Waits up to `LOGIN_TIMEOUT` for the browser to come back with `?code=` (or
/// a refusal). Requests that are not this sign-in's answer, such as a favicon
/// or a preconnect, are turned away and the wait goes on.
fn wait_for_code(listener: Loopback, state: &str, label: &str) -> Result<String, StoreError> {
    let start = Instant::now();
    loop {
        for socket in &listener.0 {
            if let Ok((stream, _)) = socket.accept() {
                let deadline = (Instant::now() + CONNECTION_TIME).min(start + LOGIN_TIMEOUT);
                if let Some(answer) = read_answer(stream, state, label, deadline) {
                    return answer;
                }
            }
        }
        if start.elapsed() > LOGIN_TIMEOUT {
            return Err(sign_in(format!("Timed out waiting for {label} in the browser.")));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The code in the address the browser came back to, if it belongs to this
/// sign-in (`state`).
pub(crate) fn code_in_answer(answer: &str, state: &str, label: &str) -> Result<String, StoreError> {
    let query: HashMap<_, _> = url::Url::parse(answer).map_err(|_| sign_in("login: the browser sent nothing usable"))?.query_pairs().into_owned().collect();
    if let Some(error) = query.get("error") {
        return Err(sign_in(format!("login: {label} said {error}")));
    }
    if query.get("state").map(String::as_str) != Some(state) {
        return Err(sign_in("login: the answer is not for this sign-in"));
    }
    query.get("code").cloned().ok_or_else(|| sign_in("login: the browser sent no code"))
}

/// Reads the first line of a request: at most `REQUEST_LINE_BYTES`, and all
/// of it by `deadline`, however slowly the bytes come; `None` otherwise. The
/// request is read in chunks, so the headers that came with the line are
/// taken too and the reply isn't cut off by unread bytes.
fn request_line(stream: &TcpStream, deadline: Instant) -> Option<String> {
    use std::io::Read;
    let mut read = Vec::new();
    let mut chunk = [0u8; 1024];
    while read.len() < REQUEST_LINE_BYTES && !read.contains(&b'\n') {
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        stream.set_read_timeout(Some(left)).ok()?;
        match (&*stream).read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => read.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    }
    let line = read.split(|b| *b == b'\n').next().unwrap_or_default();
    String::from_utf8(line[..line.len().min(REQUEST_LINE_BYTES)].to_vec()).ok()
}

/// Reads one request (at most 8 KiB of its first line, within 5 s) and,
/// when it carries this sign-in's `state`, the code or the refusal in it; the
/// tab is told how it went. Anything else gets a 404 and `None`.
fn read_answer(stream: TcpStream, state: &str, label: &str, deadline: Instant) -> Option<Result<String, StoreError>> {
    // The accepted socket may inherit the listener's non-blocking mode (it
    // does on Windows), and the request bytes may not have arrived yet.
    stream.set_nonblocking(false).ok()?;
    let first = request_line(&stream, deadline)?;
    let answer = first.split_whitespace().nth(1).map(|target| format!("http://localhost{target}"));
    let Some(answer) = answer.filter(|a| state_of(a).as_deref() == Some(state)) else {
        respond(&stream, "404 Not Found", "Not found.");
        return None;
    };
    let result = code_in_answer(&answer, state, label);
    let text = if result.is_ok() { "Signed in — go back to the app to finish." } else { "The sign-in did not go through — you can close this tab." };
    respond(&stream, "200 OK", text);
    Some(result)
}

/// The `state` an answer address carries, if any.
fn state_of(answer: &str) -> Option<String> {
    url::Url::parse(answer).ok()?.query_pairs().find(|(k, _)| k == "state").map(|(_, v)| v.into_owned())
}

/// Writes a tiny HTML page as the whole HTTP reply.
fn respond(mut stream: &TcpStream, status: &str, text: &str) {
    let body = format!("<html><body><p>{text}</p></body></html>");
    let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(redirect: Redirect) -> Provider {
        Provider {
            label: "Cloud",
            authorize_url: "https://login.example/authorize",
            token_url: "https://login.example/token",
            scope: Some("files offline"),
            extra: &[("access_type", "offline")],
            scope_on_token: true,
            client_id: "client".into(),
            client_secret: Some("shh".into()),
            redirect,
        }
    }

    #[test]
    fn pkce_challenge_matches_the_rfc_vector() {
        // RFC 7636, appendix B.
        assert_eq!(challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn the_authorize_address_asks_for_a_code_with_pkce() {
        let url = provider(Redirect::Loopback { port: 51943, path: "/cloud" }).auth_url("challenge", "state");
        assert!(url.starts_with("https://login.example/authorize?response_type=code&client_id=client"), "{url}");
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A51943%2Fcloud"));
        assert!(url.contains("code_challenge=challenge&code_challenge_method=S256&state=state"));
        assert!(url.contains("scope=files+offline") && url.contains("access_type=offline"));
    }

    #[test]
    fn token_requests_name_the_client_its_secret_and_the_scope() {
        let form = provider(Redirect::Scheme { uri: "app:/cb".into(), pending_key: "cloud-login".into() }).token_form(&[("grant_type", "refresh_token"), ("refresh_token", "r")]);
        assert_eq!(form, "client_id=client&grant_type=refresh_token&refresh_token=r&client_secret=shh&scope=files+offline");
    }

    #[test]
    fn answers_give_the_code_only_with_the_right_state() {
        let loopback = "http://localhost:51944/googledrive?code=abc&state=s1";
        assert_eq!(code_in_answer(loopback, "s1", "Google").unwrap(), "abc");
        let scheme = "com.example.app:/oauth2redirect?code=abc&state=s1";
        assert_eq!(code_in_answer(scheme, "s1", "Google").unwrap(), "abc");
        assert!(code_in_answer(&scheme.replace("state=s1", "state=forged"), "s1", "Google").is_err());
        assert!(code_in_answer("com.example.app:/oauth2redirect?error=access_denied&state=s1", "s1", "Google").is_err());
    }

    #[test]
    fn a_kept_scheme_sign_in_lasts_until_it_is_too_old() {
        assert_eq!(read_pending("st ver 1000", 61_000).unwrap(), ("st".to_string(), "ver".to_string()));
        assert!(read_pending("st ver 1000", 1_000 + SCHEME_WAIT_MS + 1).is_err());
        assert!(read_pending("garbage", 1_000).is_err());
    }

    #[test]
    fn listens_on_loopback_only() {
        let listener = bind(0).unwrap();
        assert!(!listener.0.is_empty());
        assert!(listener.0.iter().all(|l| l.local_addr().unwrap().ip().is_loopback()));
    }

    #[test]
    fn stray_requests_do_not_end_the_sign_in() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let port = socket.local_addr().unwrap().port();
        let browser = std::thread::spawn(move || {
            let get = |target: &str| {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
                write!(stream, "GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
                let mut reply = String::new();
                let _ = io::Read::read_to_string(&mut stream, &mut reply);
                reply
            };
            drop(TcpStream::connect(("127.0.0.1", port)).unwrap());
            assert!(get("/favicon.ico").starts_with("HTTP/1.1 404"));
            assert!(get("/cloud?code=evil&state=forged").starts_with("HTTP/1.1 404"));
            assert!(get("/cloud?code=abc&state=s1").starts_with("HTTP/1.1 200"));
        });
        assert_eq!(wait_for_code(Loopback(vec![socket]), "s1", "Cloud").unwrap(), "abc");
        browser.join().unwrap();
    }

    #[test]
    fn a_connection_that_drips_its_request_is_cut_off() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let drip = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            for _ in 0..40 {
                if stream.write_all(b"G").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let (stream, _) = socket.accept().unwrap();
        let started = Instant::now();
        assert!(read_answer(stream, "s1", "Cloud", Instant::now() + Duration::from_millis(200)).is_none());
        assert!(started.elapsed() < Duration::from_millis(600), "the deadline holds however slowly bytes come");
        drip.join().unwrap();
    }

    #[test]
    fn a_code_trade_waits_out_an_unreachable_network_only() {
        let minute = Duration::from_secs(60);
        let mut tries = 0;
        let traded = retry_offline(
            || {
                tries += 1;
                if tries < 3 { Err(StoreError::offline("no network")) } else { Ok("tokens") }
            },
            minute,
            Duration::ZERO,
        );
        assert_eq!((traded.unwrap(), tries), ("tokens", 3));
        let mut tries = 0;
        let refused = retry_offline::<()>(
            || {
                tries += 1;
                Err(sign_in("invalid_grant"))
            },
            minute,
            Duration::ZERO,
        );
        assert_eq!((refused.unwrap_err().kind, tries), (Kind::SignIn, 1));
    }

    #[test]
    fn an_access_token_is_kept_until_shortly_before_it_expires() {
        let cache = TokenCache::new();
        assert!(cache.fresh().is_none());
        cache.keep(&Secret::new("t"), 3600);
        assert_eq!(cache.fresh().unwrap().expose(), "t");
        cache.keep(&Secret::new("short"), 30);
        assert!(cache.fresh().is_none(), "under a minute left counts as expired");
        cache.keep(&Secret::new("t"), 3600);
        cache.clear();
        assert!(cache.fresh().is_none());
    }
}
