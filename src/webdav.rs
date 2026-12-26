//! A WebDAV server as a store (spec §4.2, §4.5): OpenDAL reads and lists;
//! SyncKit sends the `PUT` and the `DELETE` itself, as OpenDAL's webdav service
//! can take a redirected delete for one done, and SyncKit follows a redirect
//! only where the write is repeated whole (spec §8).
//!
//! Apache hands out a weak ETag for a file under a second old, and `If-Match`
//! compares strongly, so a weak tag is never written against as it is: the
//! file is asked again until its tag is strong.

use crate::dal;
use crate::error::{Kind, StoreError};
use crate::http;
use crate::runtime::run;
use crate::secret::Secret;
use crate::store::{self, sha256_hex, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use opendal::raw::{normalize_root, percent_decode_path, percent_encode_path, Timestamp};
use opendal::{services, Operator};
use std::time::{Duration, SystemTime};

/// How long a weak tag is given to settle before it is asked again.
const SETTLE: Duration = Duration::from_millis(1500);
/// How many times a weak tag is asked again before the write waits for later.
const SETTLE_TRIES: u32 = 3;

/// What a WebDAV store is set up with.
#[derive(Debug, Clone)]
pub struct WebDavConfig {
    /// The folder on the server, as a URL: `http://nas:5000/Sync/App`.
    pub address: String,
    pub user: String,
    pub password: Secret,
}

/// A folder on a WebDAV server.
pub struct WebDav {
    op: Operator,
    /// The folder's URL, ending in `/`.
    base: String,
    /// The `Authorization` header, if there is a login.
    auth: Option<Secret>,
}

impl WebDav {
    /// Sets the store up. Plain `http://` is taken only to a host at home
    /// (spec §4.5); nothing is asked of the server yet.
    pub fn new(config: &WebDavConfig) -> Result<WebDav, String> {
        let url = url::Url::parse(config.address.trim()).map_err(|_| "The WebDAV address is not a URL.".to_string())?;
        let host = url.host_str().ok_or("The WebDAV address has no server.")?;
        match url.scheme() {
            "https" => {}
            "http" if http::plain_http_allowed(host) => {}
            "http" => return Err(format!("{host} is not on the home network or Tailscale: use https, so the password never travels in the clear.")),
            _ => return Err("The WebDAV address must start with http:// or https://.".into()),
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err("The WebDAV address can't carry a query.".into());
        }
        // A login in the address would end up in messages; it has its own fields.
        if !url.username().is_empty() || url.password().is_some() {
            return Err("The WebDAV address can't carry a user name or password: give them in their own fields.".into());
        }
        // OpenDAL takes the folder's path unescaped and escapes it itself. SyncKit's
        // own requests escape the same path the same way, so both reach one folder.
        let root = normalize_root(&percent_decode_path(url.path()));
        let endpoint = url[..url::Position::BeforePath].to_string();
        let mut builder = services::Webdav::default().endpoint(&endpoint).root(&root);
        let auth = if config.user.is_empty() {
            None
        } else {
            builder = builder.username(&config.user).password(config.password.expose());
            Some(http::basic(&config.user, config.password.expose()))
        };
        let op = dal::limited(Operator::new(builder).map_err(|e| e.to_string())?);
        Ok(WebDav { op, base: format!("{endpoint}{}", percent_encode_path(&root)), auth })
    }

    /// The URL of a file under the folder, escaped as OpenDAL does it.
    fn url_of(&self, path: &str) -> String {
        format!("{}{}", self.base, percent_encode_path(path))
    }

    /// A request of SyncKit's own, with the login.
    fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<http::Reply, StoreError> {
        let mut all: Vec<(&str, &str)> = headers.to_vec();
        if let Some(auth) = &self.auth {
            all.push(("Authorization", auth.expose()));
        }
        http::send(method, &self.url_of(path), &all, body)
    }

    /// An OpenDAL failure as a store failure: a 403 is a login that may not
    /// do this, a 401 a login turned down.
    fn error(what: &str) -> impl Fn(opendal::Error) -> StoreError + '_ {
        move |e| {
            // OpenDAL gives a 401 the same kind as a 403; its status is only in
            // the response it keeps in the error's context.
            let turned_down = e.to_string().contains("status: 401");
            let failed = dal::error(e, "WebDAV", what, Kind::Forbidden);
            match turned_down {
                true => StoreError { kind: Kind::SignIn, ..failed },
                false => failed,
            }
        }
    }

    /// The file's current ETag, if the server gives one.
    fn etag(&self, path: &str) -> Result<Option<String>, StoreError> {
        let op = self.op.clone();
        let path = path.to_string();
        run(async move { Ok(op.stat(&path).await.map_err(WebDav::error("stat"))?.etag().map(str::to_string)) })
    }

    /// The strong tag a revision stands for right now, to write against; `Changed`
    /// when the file moved on from it, `Busy` when its tag never settled.
    fn strong_tag(&self, path: &str, revision: &Revision) -> Result<String, StoreError> {
        let changed = || StoreError::new(Kind::Changed, format!("{path} changed on the WebDAV server"));
        match revision {
            Revision::Strong(tag) => Ok(tag.clone()),
            // The content is the revision: the file's tag stands for it while the bytes match.
            Revision::Hash(hash) => {
                let (bytes, current) = self.get(path).map_err(|e| if e.kind == Kind::NotFound { changed() } else { e })?;
                if sha256_hex(&bytes) != *hash {
                    return Err(changed());
                }
                match current {
                    Revision::Strong(tag) => Ok(tag),
                    Revision::Weak(tag) => self.strong_tag(path, &Revision::Weak(tag)),
                    Revision::Hash(_) => Err(StoreError::unsupported("The WebDAV server gives no ETags, so a write can't be conditional.")),
                }
            }
            // The same tag without `W/` once the file has settled, unless it changed meanwhile.
            Revision::Weak(weak) => {
                for _ in 0..SETTLE_TRIES {
                    match self.etag(path)?.as_deref().map(Revision::from_etag) {
                        Some(Revision::Strong(tag)) if tag == *weak => return Ok(tag),
                        Some(Revision::Weak(tag)) if tag == *weak => std::thread::sleep(SETTLE),
                        _ => return Err(changed()),
                    }
                }
                Err(StoreError::new(Kind::Busy, format!("{path} has not settled on the WebDAV server yet")))
            }
        }
    }

    /// The condition header a precondition needs.
    fn condition(&self, path: &str, when: &Precondition) -> Result<Option<(&'static str, String)>, StoreError> {
        Ok(match when {
            Precondition::None => None,
            Precondition::IfAbsent => Some(("If-None-Match", "*".to_string())),
            Precondition::IfMatch(revision) => Some(("If-Match", self.strong_tag(path, revision)?)),
        })
    }

    /// A `PROPFIND` of SyncKit's own, depth 0, for these properties.
    fn propfind(&self, path: &str, props: &str) -> Result<http::Reply, StoreError> {
        let body = format!(r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop>{props}</D:prop></D:propfind>"#);
        self.send("PROPFIND", path, &[("Depth", "0"), ("Content-Type", "application/xml")], body.as_bytes())
    }

    /// Makes the folders a file needs, the root among them.
    fn make_parents(&self, path: &str) -> Result<(), StoreError> {
        let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let op = self.op.clone();
        let dir = format!("{parent}/").trim_start_matches('/').to_string();
        let dir = if dir.is_empty() { "/".to_string() } else { dir };
        run(async move { op.create_dir(&dir).await.map_err(WebDav::error("create folder")) })
    }

    /// One `PUT`: the revision it made, or the answer that refused it. The file
    /// waits for the server's go-ahead: one that refuses by the headers may
    /// close without reading it, and sending into that loses the answer. The
    /// connection is closed after it, as ureq takes a refusal given instead of
    /// the go-ahead only then.
    fn put_once(&self, path: &str, data: &[u8], condition: &Option<(&'static str, String)>) -> Result<Result<Revision, http::Reply>, StoreError> {
        let mut headers = vec![("Content-Type", "application/octet-stream")];
        if let Some((name, value)) = condition {
            headers.push((name, value.as_str()));
        }
        let plain = headers.len();
        // An empty file has nothing to hold back.
        if !data.is_empty() {
            headers.extend([("Expect", "100-continue"), ("Connection", "close")]);
        }
        let mut reply = self.send("PUT", path, &headers, data)?;
        // Expectation Failed: a server that takes no `Expect` gets the file without.
        if reply.status == 417 {
            headers.truncate(plain);
            reply = self.send("PUT", path, &headers, data)?;
        }
        if !(200..300).contains(&reply.status) {
            return Ok(Err(reply));
        }
        let etag = match reply.etag {
            Some(etag) => Some(etag),
            None => self.etag(path)?,
        };
        Ok(Ok(etag.map_or_else(|| Revision::Hash(sha256_hex(data)), |etag| Revision::from_etag(&etag))))
    }
}

impl Store for WebDav {
    fn id(&self) -> &'static str {
        "webdav"
    }

    fn label(&self) -> &'static str {
        "WebDAV"
    }

    fn caps(&self) -> Caps {
        Caps { conditional: Conditional::Atomic, quota: true, needs_network: true }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        let op = self.op.clone();
        let dir = if dir.is_empty() { "/".to_string() } else { format!("{}/", dir.trim_end_matches('/')) };
        let listed = run(async move { op.list(&dir).await.map_err(WebDav::error("list")) });
        let entries = match listed {
            Err(e) if e.kind == Kind::NotFound => return Ok(Vec::new()),
            listed => listed?,
        };
        let entries: Vec<Entry> = entries
            .into_iter()
            .filter(|e| e.metadata().is_file())
            .map(|e| Entry {
                name: e.name().to_string(),
                revision: e.metadata().etag().map(Revision::from_etag),
                size: e.metadata().content_length(),
            })
            .collect();
        store::bounded(&entries, "WebDAV")?;
        Ok(entries)
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        let etag = self.etag(path)?;
        let op = self.op.clone();
        let owned = path.to_string();
        // Read against a strong tag, so the bytes are the revision named.
        let strong = etag.as_deref().map(Revision::from_etag).and_then(|r| match r {
            Revision::Strong(tag) => Some(tag),
            _ => None,
        });
        let match_tag = strong.clone();
        let bytes = run(async move {
            let read = match &match_tag {
                Some(tag) => op.read_with(&owned).if_match(tag).await,
                None => op.read(&owned).await,
            };
            Ok(read.map_err(WebDav::error("download"))?.to_vec())
        })?;
        let revision = match etag {
            Some(etag) => Revision::from_etag(&etag),
            None => Revision::Hash(sha256_hex(&bytes)),
        };
        Ok((bytes, revision))
    }

    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        let condition = self.condition(path, &when)?;
        let refused = match self.put_once(path, data, &condition)? {
            Ok(revision) => return Ok(revision),
            Err(reply) => reply,
        };
        // A folder that isn't there yet: 409 from most servers, 404 from some,
        // and from some a 412 to a create, as if the file were there.
        let missing_folder = match refused.status {
            404 | 409 => true,
            412 => when == Precondition::IfAbsent && self.etag(path).is_err_and(|e| e.kind == Kind::NotFound),
            _ => false,
        };
        if missing_folder {
            self.make_parents(path)?;
            return self.put_once(path, data, &condition)?.map_err(|reply| http::from_reply("WebDAV upload", &reply));
        }
        Err(http::from_reply("WebDAV upload", &refused))
    }

    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        if when == Precondition::IfAbsent {
            return Err(StoreError::unsupported("A delete can't wait for a file to be absent."));
        }
        let condition = self.condition(path, &when)?;
        let headers: Vec<(&str, &str)> = condition.iter().map(|(name, value)| (*name, value.as_str())).collect();
        let reply = self.send("DELETE", path, &headers, &[])?;
        match reply.status {
            // Gone already.
            404 if when == Precondition::None => Ok(()),
            // Multi-Status (207) names what could not be deleted.
            200..=206 | 208..=299 => Ok(()),
            _ => Err(http::from_reply("WebDAV delete", &reply)),
        }
    }

    /// The file's ETag, from a stat.
    fn revision(&self, path: &str) -> Result<Option<Revision>, StoreError> {
        match self.etag(path) {
            Ok(etag) => Ok(etag.map(|etag| Revision::from_etag(&etag))),
            Err(e) if e.kind == Kind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        let reply = self.propfind("", "<D:quota-used-bytes/><D:quota-available-bytes/>")?;
        if reply.status != 207 {
            return Err(http::from_reply("WebDAV quota", &reply));
        }
        let xml = String::from_utf8_lossy(&reply.body);
        Ok(match (number_in(&xml, "quota-used-bytes"), number_in(&xml, "quota-available-bytes")) {
            (Some(used), Some(available)) => Some(Quota { used, total: used.saturating_add(available) }),
            _ => None,
        })
    }

    /// The file's `getlastmodified`. SyncKit asks for it itself: OpenDAL's
    /// stat fails on a time it cannot parse.
    fn modified(&self, path: &str) -> Result<Option<SystemTime>, StoreError> {
        let reply = self.propfind(path, "<D:getlastmodified/><D:resourcetype/>")?;
        match reply.status {
            207 => {}
            404 => return Ok(None),
            _ => return Err(http::from_reply("WebDAV stat", &reply)),
        }
        let xml = String::from_utf8_lossy(&reply.body);
        // A folder by that name is no file.
        if inside(&xml, "resourcetype").is_some_and(|kind| kind.contains("collection")) {
            return Ok(None);
        }
        let time = inside(&xml, "getlastmodified").and_then(|time| Timestamp::parse_rfc2822(time).ok());
        // OpenDAL's own conversion panics on a time the system cannot hold.
        Ok(time.and_then(|time| store::time_at(time.into_inner().as_second())))
    }
}

/// What the first `<…:name>` element of a PROPFIND answer holds, whatever its
/// namespace prefix and attributes; `None` when there is none, or it is
/// written as empty (`<…:name/>`).
fn inside<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    // The name whole, after `<` or a prefix's `:`, not a part of a longer one.
    let whole = |at: usize| xml[..at].ends_with(['<', ':']) && xml[at + name.len()..].starts_with(|c: char| c == '>' || c.is_ascii_whitespace());
    let start = xml.match_indices(name).map(|(at, _)| at).find(|&at| whole(at))? + name.len();
    let (attributes, rest) = xml[start..].split_once('>')?;
    match attributes.ends_with('/') {
        true => None,
        false => Some(rest[..rest.find("</")?].trim()),
    }
}

/// The number inside the first `<…:name>` element of a PROPFIND answer.
fn number_in(xml: &str, name: &str) -> Option<u64> {
    inside(xml, name)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A WebDAV server on a free local port, serving a temporary folder, for
    /// as long as the returned folder lives.
    pub(crate) fn serve() -> (tempfile::TempDir, String) {
        use dav_server::{fakels::FakeLs, localfs::LocalFs, DavHandler};
        let dir = tempfile::tempdir().unwrap();
        let dav = DavHandler::builder().filesystem(LocalFs::new(dir.path(), false, false, false)).locksystem(FakeLs::new()).build_handler();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/sync", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let Ok((stream, _)) = listener.accept().await else { continue };
                    let dav = dav.clone();
                    tokio::spawn(async move {
                        let io = hyper_util::rt::TokioIo::new(stream);
                        let service = hyper::service::service_fn(move |request| {
                            let dav = dav.clone();
                            async move { Ok::<_, std::convert::Infallible>(dav.handle(request).await) }
                        });
                        let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, service).await;
                    });
                }
            });
        });
        (dir, address)
    }

    fn store(address: &str) -> WebDav {
        store_as(address, "")
    }

    /// A store with a login, or without one if `user` is empty.
    fn store_as(address: &str, user: &str) -> WebDav {
        WebDav::new(&WebDavConfig { address: address.into(), user: user.into(), password: Secret::new("pw") }).unwrap()
    }

    #[test]
    fn writes_reads_lists_and_deletes() {
        let (dir, address) = serve();
        let store = store(&address);
        assert!(store.list("").unwrap().is_empty(), "a folder not made yet lists nothing");
        let first = store.put("positions-pc.json", b"{}", Precondition::None).unwrap();
        assert!(dir.path().join("sync/positions-pc.json").is_file(), "the folder was made");
        store.put("Author Name/book-fp-A b.epub", b"book", Precondition::None).unwrap();
        let listed = store.list("").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].name.as_str(), listed[0].size), ("positions-pc.json", 2));
        assert_eq!(store.list("Author Name").unwrap()[0].name, "book-fp-A b.epub");
        let (bytes, revision) = store.get("positions-pc.json").unwrap();
        assert_eq!((bytes, revision.clone()), (b"{}".to_vec(), first));
        assert_eq!(store.get("missing.json").unwrap_err().kind, Kind::NotFound);
        store.delete("positions-pc.json", Precondition::None).unwrap();
        assert_eq!(store.get("positions-pc.json").unwrap_err().kind, Kind::NotFound);
    }

    #[test]
    fn a_folder_whose_name_is_escaped_in_a_url_is_one_folder() {
        let folders = [
            ("My Sync", "My Sync"),
            ("My%20Sync", "My Sync"),
            ("Синхро", "Синхро"),
            ("a+b@c & 5%25", "a+b@c & 5%"),
            ("5%", "5%"),
            ("a//b", "a/b"),
            ("a%2Fb", "a/b"),
            // Not UTF-8 once unescaped: taken as it is typed.
            ("a%FF", "a%FF"),
        ];
        let file = "Книга ~(1)+5%.json";
        for (typed, name) in folders {
            for there in [true, false] {
                let case = format!("{typed}, there: {there}");
                let (dir, address) = serve();
                let folder = dir.path().join("sync").join(name);
                if there {
                    std::fs::create_dir_all(&folder).unwrap();
                }
                let store = store(&format!("{address}/{typed}"));
                let written = store.put(file, b"{}", Precondition::IfAbsent).unwrap();
                assert!(folder.join(file).is_file(), "{case}");
                assert_eq!(store.list("").unwrap()[0].name, file, "{case}");
                assert_eq!(store.get(file), Ok((b"{}".to_vec(), written.clone())), "{case}");
                store.delete(file, Precondition::IfMatch(written)).unwrap();
                assert_eq!(std::fs::read_dir(dir.path().join("sync")).unwrap().count(), 1, "{case}: no second folder");
            }
        }
    }

    #[test]
    fn a_files_revision_is_read_without_the_file() {
        let (_dir, address) = serve();
        let store = store(&address);
        assert_eq!(store.revision("db.kdbx"), Ok(None), "no such file");
        store.put("db.kdbx", b"one", Precondition::None).unwrap();
        let (_, read) = store.get("db.kdbx").unwrap();
        assert_eq!(store.revision("db.kdbx"), Ok(Some(read)));
    }

    #[test]
    fn a_files_time_is_the_servers() {
        let (dir, address) = serve();
        let store = store(&address);
        assert_eq!(store.modified("Книга 1.json"), Ok(None), "no such file");
        store.put("Книга 1.json", b"{}", Precondition::None).unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        std::fs::File::options().write(true).open(dir.path().join("sync/Книга 1.json")).unwrap().set_modified(time).unwrap();
        assert_eq!(store.modified("Книга 1.json"), Ok(Some(time)));
        std::fs::create_dir(dir.path().join("sync/sub")).unwrap();
        assert_eq!(store.modified("sub"), Ok(None), "a folder is no file");
    }

    #[test]
    fn a_time_the_server_leaves_out_or_garbles_is_none() {
        let answering = |props: &'static str| {
            let xml = format!(r#"<d:multistatus xmlns:d="DAV:"><d:response><d:propstat><d:prop><d:resourcetype/>{props}</d:prop></d:propstat></d:response></d:multistatus>"#);
            store(&crate::http::tests::serve(move |_| crate::http::tests::respond(207, "", &xml))).modified("a.json")
        };
        for props in ["", "<d:getlastmodified/>", "<d:getlastmodified></d:getlastmodified>", "<d:getlastmodified>yesterday</d:getlastmodified>"] {
            assert_eq!(answering(props), Ok(None), "{props}");
        }
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        assert_eq!(answering(r#"<d:getlastmodified b:dt="dateTime.rfc1123">Sun, 13 Sep 2020 12:26:40 GMT</d:getlastmodified>"#), Ok(Some(time)));
        // A default date, before the system's clock begins on Windows: no panic.
        let ancient = answering("<d:getlastmodified>Mon, 01 Jan 0001 00:00:00 GMT</d:getlastmodified>").unwrap();
        assert!(ancient.is_none_or(|time| time < SystemTime::UNIX_EPOCH));
        assert_eq!(store(&refusing(401)).modified("a.json").unwrap_err().kind, Kind::SignIn);
    }

    #[test]
    fn conditional_writes_are_the_servers() {
        let (_dir, address) = serve();
        let store = store(&address);
        let first = store.put("db.kdbx", b"one", Precondition::IfAbsent).unwrap();
        assert_eq!(store.put("db.kdbx", b"again", Precondition::IfAbsent).unwrap_err().kind, Kind::Changed);
        // Each write a different size: on Windows the test server's tag is the
        // size and the time written, and two writes can land in one tick.
        let second = store.put("db.kdbx", b"second", Precondition::IfMatch(first.clone())).unwrap();
        assert_ne!(first, second);
        assert_eq!(store.put("db.kdbx", b"three", Precondition::IfMatch(first.clone())).unwrap_err().kind, Kind::Changed);
        let by_content = store.put("db.kdbx", b"three", Precondition::IfMatch(Revision::of_content(b"second"))).unwrap();
        assert_eq!(store.delete("db.kdbx", Precondition::IfMatch(second)).unwrap_err().kind, Kind::Changed);
        store.delete("db.kdbx", Precondition::IfMatch(by_content)).unwrap();
    }

    #[test]
    fn a_server_that_is_off_is_offline() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let store = store(&format!("http://{closed}/sync"));
        assert_eq!(store.list("").unwrap_err().kind, Kind::Offline);
        assert_eq!(store.put("a", b"a", Precondition::None).unwrap_err().kind, Kind::Offline);
    }

    /// A server on a free local port that answers every request with `status`.
    fn refusing(status: u16) -> String {
        let server = crate::http::tests::serve(move |_| format!("HTTP/1.1 {status} No\r\nContent-Length: 2\r\n\r\nno"));
        format!("{server}/sync")
    }

    #[test]
    fn a_wrong_login_asks_to_sign_in_and_a_refused_permission_does_not() {
        let turned_down = store(&refusing(401));
        assert_eq!(turned_down.list("").unwrap_err().kind, Kind::SignIn);
        assert_eq!(turned_down.get("a.json").unwrap_err().kind, Kind::SignIn);
        assert_eq!(turned_down.put("a.json", b"a", Precondition::None).unwrap_err().kind, Kind::SignIn);
        let forbidden = store(&refusing(403));
        assert_eq!(forbidden.list("").unwrap_err().kind, Kind::Forbidden);
        assert_eq!(forbidden.get("a.json").unwrap_err().kind, Kind::Forbidden);
        let put = forbidden.put("a.json", b"a", Precondition::None).unwrap_err();
        assert_eq!(put.kind, Kind::Forbidden);
        assert!(put.message.contains("may not do this here"), "{}", put.message);
        assert_eq!(forbidden.delete("a.json", Precondition::None).unwrap_err().kind, Kind::Forbidden);
    }

    /// A server on a free local port that answers a `PUT` with `status` from
    /// its headers alone (and a `Location`, for a redirect), and closes only if
    /// it was asked to.
    fn refusing_unread(status: u16) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/sync", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            for stream in listener.incoming().flatten() {
                let headers: Vec<String> = BufReader::new(&stream).lines().map_while(Result::ok).take_while(|line| !line.is_empty()).collect();
                let _ = write!(&stream, "HTTP/1.1 {status} No\r\nLocation: /moved\r\nContent-Length: 0\r\n\r\n");
                if !headers.iter().any(|line| line.eq_ignore_ascii_case("connection: close")) {
                    kept.push(stream);
                }
            }
        });
        address
    }

    #[test]
    fn a_refusal_that_leaves_the_file_unread_is_still_heard() {
        // Larger than the sockets' buffers: the file can't all be on its way
        // before the server closes.
        let file = vec![0; 16 << 20];
        let changed = store(&refusing_unread(412)).put("db.kdbx", &file, Precondition::IfMatch(Revision::Strong("\"1\"".into())));
        assert_eq!(changed.unwrap_err().kind, Kind::Changed);
        let turned_down = store(&refusing_unread(401)).put("db.kdbx", &file, Precondition::None);
        assert_eq!(turned_down.unwrap_err().kind, Kind::SignIn);
        let sent_on = store(&refusing_unread(302)).put("db.kdbx", &file, Precondition::None);
        assert_eq!(sent_on.unwrap_err().kind, Kind::Http { status: 302 });
    }

    /// A server on a free local port that answers everything under `/sync` with
    /// `status` and `location`, and any other address with a success; a file
    /// sent there has to be whole.
    fn redirecting(status: u16, location: &str) -> String {
        let location = location.to_string();
        let server = crate::http::tests::serve_requests(move |line, body| {
            if line.contains(" /sync") {
                format!("HTTP/1.1 {status} X\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n")
            } else if line.starts_with("PUT") && body != b"file" {
                "HTTP/1.1 400 No\r\nContent-Length: 0\r\n\r\n".into()
            } else {
                "HTTP/1.1 200 OK\r\nETag: \"2\"\r\nContent-Length: 0\r\n\r\n".into()
            }
        });
        format!("{server}/sync")
    }

    #[test]
    fn a_redirected_write_is_never_taken_as_done() {
        let tag = || Precondition::IfMatch(Revision::Strong("\"1\"".into()));
        let elsewhere = crate::http::tests::serve(|_| "HTTP/1.1 200 OK\r\nETag: \"2\"\r\nContent-Length: 0\r\n\r\n".into());
        for user in ["", "me"] {
            for status in [301, 302, 303] {
                let store = store_as(&redirecting(status, "/moved"), user);
                let put = store.put("a.json", b"file", Precondition::None).unwrap_err();
                assert_eq!(put.kind, Kind::Http { status }, "{user:?}");
                assert!(put.message.contains("redirect"), "{}", put.message);
                assert_eq!(store.put("a.json", b"", tag()).unwrap_err().kind, Kind::Http { status }, "{user:?}");
                assert_eq!(store.delete("a.json", tag()).unwrap_err().kind, Kind::Http { status }, "{user:?}");
            }
            for status in [301, 302, 303, 307, 308] {
                let store = store_as(&redirecting(status, &elsewhere), user);
                for refused in [store.put("a.json", b"file", Precondition::None).map(drop), store.delete("a.json", tag())] {
                    let message = refused.unwrap_err().message;
                    assert!(message.ends_with(&format!("another server, {elsewhere}")), "{status} {user:?}: {message}");
                }
            }
        }
    }

    #[test]
    fn a_delete_redirected_to_nothing_is_never_taken_as_done() {
        for user in ["", "me"] {
            for status in [301, 302, 303] {
                let server = crate::http::tests::serve(move |line| match line.contains(" /sync") {
                    true => format!("HTTP/1.1 {status} X\r\nLocation: /gone\r\nContent-Length: 0\r\n\r\n"),
                    false => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into(),
                });
                let deleted = store_as(&format!("{server}/sync"), user).delete("a.json", Precondition::None);
                assert_eq!(deleted.map_err(|e| e.kind), Err(Kind::Http { status }), "{user:?}");
            }
        }
    }

    #[test]
    fn a_delete_is_done_when_the_file_is_gone() {
        for status in [200, 204, 404] {
            assert_eq!(store(&refusing(status)).delete("a.json", Precondition::None), Ok(()), "{status}");
        }
        for (status, kind) in [(207, Kind::Http { status: 207 }), (401, Kind::SignIn), (403, Kind::Forbidden), (423, Kind::Busy)] {
            let store = store(&refusing(status));
            assert_eq!(store.delete("a.json", Precondition::None).unwrap_err().kind, kind);
            let when = Precondition::IfMatch(Revision::Strong("\"1\"".into()));
            assert_eq!(store.delete("a.json", when).unwrap_err().kind, kind);
        }
    }

    #[test]
    fn a_write_is_repeated_where_its_server_asks_for_that() {
        for user in ["", "me"] {
            for status in [307, 308] {
                let store = store_as(&redirecting(status, "/moved"), user);
                let written = Revision::Strong("\"2\"".into());
                assert_eq!(store.put("a.json", b"file", Precondition::None), Ok(written.clone()), "{status} {user:?}");
                assert_eq!(store.delete("a.json", Precondition::IfMatch(written)), Ok(()), "{status} {user:?}");
            }
        }
    }

    #[test]
    fn a_server_that_takes_no_expectation_gets_the_file_without() {
        let server = crate::http::tests::serve_requests_with_headers(|_, headers, body| {
            let status = if headers.iter().any(|(name, _)| name == "expect") { 417 } else if body == b"a" { 201 } else { 400 };
            format!("HTTP/1.1 {status} X\r\nETag: \"1\"\r\nContent-Length: 0\r\n\r\n")
        });
        assert_eq!(store(&format!("{server}/sync")).put("a.json", b"a", Precondition::None), Ok(Revision::Strong("\"1\"".into())));
    }

    #[test]
    fn a_server_that_ignores_the_expectation_gets_the_file_after_a_wait() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/sync", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            let mut file = [0; 4];
            reader.read_exact(&mut file).unwrap();
            write!(&stream, "HTTP/1.1 201 Created\r\nETag: \"1\"\r\nContent-Length: 0\r\n\r\n").unwrap();
            file
        });
        assert_eq!(store(&address).put("a.json", b"file", Precondition::None), Ok(Revision::Strong("\"1\"".into())));
        assert_eq!(&server.join().unwrap(), b"file");
    }

    /// Removes the check's folder from the server, also when the check fails.
    struct Cleanup(WebDav, String);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            match self.0.delete(&self.1, Precondition::None) {
                Ok(()) => println!("removed {}", self.1),
                Err(e) => println!("{} is left on the server: {e:?}", self.1),
            }
        }
    }

    /// Writes as an app does, with the refusals a server gives to them, in a
    /// `synckit-spike-<millis>` folder it makes under `address` and removes.
    fn check_writes(address: &str, user: &str, password: &str) {
        let open = |address: &str, password: &str| WebDav::new(&WebDavConfig { address: address.into(), user: user.into(), password: Secret::new(password) }).unwrap();
        let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
        let name = format!("synckit-spike-{millis}");
        let folder = format!("{}/{name}", address.trim_end_matches('/'));
        let store = open(&folder, password);
        let _cleanup = Cleanup(open(address, password), format!("{name}/"));
        let timed = |what: &str, put: &dyn Fn() -> Result<Revision, StoreError>| {
            let start = std::time::Instant::now();
            let done = put();
            println!("{what}: {:?} in {} ms", done.as_ref().map_err(|e| e.kind), start.elapsed().as_millis());
            done
        };
        let file = vec![7; 16 << 20];
        let longer = vec![8; file.len() + 1];

        let refused = store.put_once("large/db.bin", &file, &None).unwrap().unwrap_err();
        println!("a large file into a missing folder is answered {}", refused.status);
        timed("a small file, its folder made", &|| store.put("a.json", b"{}", Precondition::None)).unwrap();
        timed("a small file again", &|| store.put("a.json", b"{ }", Precondition::None)).unwrap();
        let first = timed("a large file, its folder made", &|| store.put("large/db.bin", &file, Precondition::IfAbsent)).unwrap();
        assert!(store.get("large/db.bin").unwrap().0 == file, "the file is whole");
        let there = timed("a large file over one that is there", &|| store.put("large/db.bin", &longer, Precondition::IfAbsent));
        assert_eq!(there.unwrap_err().kind, Kind::Changed);
        timed("a large file against its revision", &|| store.put("large/db.bin", &longer, Precondition::IfMatch(first.clone()))).unwrap();
        let stale = timed("a large file against an old revision", &|| store.put("large/db.bin", &file, Precondition::IfMatch(first.clone())));
        assert_eq!(stale.unwrap_err().kind, Kind::Changed);
        assert!(store.get("large/db.bin").unwrap().0 == longer, "a refused write leaves the file");
        // One wrong login only: a server may block an address after a few.
        if !user.is_empty() {
            let wrong = open(&folder, "synckit-wrong-password");
            let turned_down = timed("a large file with a wrong password", &|| wrong.put("large/db.bin", &file, Precondition::None));
            assert_eq!(turned_down.unwrap_err().kind, Kind::SignIn);
        }
    }

    #[test]
    fn writes_and_their_refusals_on_a_local_server() {
        let (dir, address) = serve();
        std::fs::create_dir(dir.path().join("sync")).unwrap();
        check_writes(&address, "", "");
        assert_eq!(std::fs::read_dir(dir.path().join("sync")).unwrap().count(), 0, "its folder is removed");
    }

    /// The same on a real server: a folder that is there in `SYNCKIT_DAV_URL`,
    /// the login in `SYNCKIT_DAV_USER` and `SYNCKIT_DAV_PASS`. Skipped without.
    #[test]
    fn writes_and_their_refusals_on_a_real_server() {
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        let address = var("SYNCKIT_DAV_URL");
        if address.is_empty() {
            return println!("skipped: SYNCKIT_DAV_URL is not set");
        }
        check_writes(&address, &var("SYNCKIT_DAV_USER"), &var("SYNCKIT_DAV_PASS"));
    }

    #[test]
    fn plain_http_is_refused_away_from_home() {
        let config = |address: &str| WebDavConfig { address: address.into(), user: "me".into(), password: Secret::new("pw") };
        assert!(WebDav::new(&config("http://nas.example.org/dav")).is_err());
        assert!(WebDav::new(&config("https://nas.example.org/dav")).is_ok());
        assert!(WebDav::new(&config("http://nas:5000/dav")).is_ok());
        assert!(WebDav::new(&config("ftp://nas/dav")).is_err());
    }

    #[test]
    fn quotas_are_read_whatever_the_prefix() {
        let xml = r#"<d:multistatus xmlns:d="DAV:"><d:response><d:propstat><d:prop><d:quota-used-bytes>100</d:quota-used-bytes><d:quota-available-bytes> 900 </d:quota-available-bytes></d:prop></d:propstat></d:response></d:multistatus>"#;
        assert_eq!((number_in(xml, "quota-used-bytes"), number_in(xml, "quota-available-bytes")), (Some(100), Some(900)));
        assert_eq!(number_in("<multistatus/>", "quota-used-bytes"), None);
        assert_eq!(number_in("<x-quota-used-bytes>7</x-quota-used-bytes><quota-used-bytes>8</quota-used-bytes>", "quota-used-bytes"), Some(8));
    }
}
