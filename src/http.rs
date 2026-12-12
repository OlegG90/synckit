//! SyncKit's own HTTP requests: the requests OpenDAL does not send (WebDAV's
//! conditional `PUT`, its quota), the clouds' APIs and their sign-in. Failures come
//! back sorted into the store error kinds, with a sentence for the person.

use crate::error::{Kind, StoreError};
#[cfg(feature = "webdav")]
use crate::secret::Secret;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use ureq::config::RedirectAuthHeaders;
use ureq::tls::TlsConfig;
use ureq::Agent;

/// The largest answer of an API (a listing page, a token) read (spec §8).
const API_LIMIT: u64 = crate::classes::MAX_RECORDS_BYTES;
/// How many times a request that stays on its server is sent on there.
const MAX_HOPS: usize = 5;
const TIMEOUT: Duration = Duration::from_secs(60);
/// How long to wait for a server to pick up: one that is off says nothing at all.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a request with `Expect: 100-continue` holds its body back for the
/// server's go-ahead: one that knows no `Expect` gives none.
const GO_AHEAD_TIMEOUT: Duration = Duration::from_secs(1);

/// What a request brought back.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
    /// The `ETag` header, if the answer has one.
    #[cfg_attr(not(feature = "webdav"), allow(dead_code))]
    pub etag: Option<String>,
    /// The `Retry-After` header in seconds, if the answer says.
    pub retry_after: Option<u64>,
    /// Every header, its name in lowercase.
    pub headers: Vec<(String, String)>,
}

impl Reply {
    /// A header's value, by its lowercase name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// rustls on ring, for every HTTP client SyncKit makes.
// ring's provider is deprecated for lacking post-quantum key exchange;
// SyncKit stays on it, as aws-lc-rs would add a C build with cmake.
#[allow(deprecated)]
pub fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// One client for SyncKit, so connections to a server are reused. Its TLS is
/// rustls on ring, whatever provider the process has.
fn agent() -> &'static Agent {
    static AGENT: OnceLock<Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        Agent::config_builder()
            // Every status is an answer to sort, not an error.
            .http_status_as_error(false)
            // PROPFIND and MKCOL are WebDAV's own methods.
            .allow_non_standard_methods(true)
            .timeout_global(Some(TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_await_100(Some(GO_AHEAD_TIMEOUT))
            .user_agent(concat!("SyncKit/", env!("CARGO_PKG_VERSION")))
            .redirect_auth_headers(RedirectAuthHeaders::SameHost)
            .tls_config(TlsConfig::builder().unversioned_rustls_crypto_provider(Arc::new(ring_provider())).build())
            .build()
            .into()
    })
}

/// Sends a request to an API with headers and a body, and reads the answer,
/// at most `API_LIMIT` of it.
pub fn send(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Reply, StoreError> {
    exchange(method, url, headers, body, API_LIMIT)
}

/// The same for a file's bytes, at most `MAX_FILE_BYTES` of them.
#[cfg(any(feature = "dropbox", feature = "gdrive", feature = "onedrive"))]
pub fn send_file(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Reply, StoreError> {
    exchange(method, url, headers, body, crate::store::MAX_FILE_BYTES)
}

/// Sends a request and reads at most `limit` of the answer. A request that
/// carries a login, or is more than a `GET`, follows its server on only to the
/// same origin (scheme, host and port), checked before it is sent again, so a
/// redirect never takes the login or what is sent to another server or to plain
/// http; a `GET` without a login (a cloud's short-lived download address) may
/// follow anywhere.
/// A redirect that asks for a `GET` in place of another request is a failure:
/// the answer to that `GET` would say nothing of whether the request was done.
fn exchange(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8], limit: u64) -> Result<Reply, StoreError> {
    let carries_login = headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("authorization"));
    let same_origin_only = carries_login || method != "GET";
    let mut url = url.to_string();
    for _ in 0..=MAX_HOPS {
        let mut request = ureq::http::Request::builder().method(method).uri(url.as_str());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(body).map_err(|e| StoreError::unsupported(format!("{method} {}: {e}", host_of(&url))))?;
        let failed = |e: ureq::Error| failure(&e, &url);
        let mut response = if same_origin_only {
            agent().run(agent().configure_request(request).max_redirects(0).max_redirects_will_error(false).build()).map_err(failed)?
        } else {
            agent().run(request).map_err(failed)?
        };
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let status = response.status().as_u16();
        if same_origin_only && (300..400).contains(&status) {
            if let Some(next) = header("location").and_then(|to| url::Url::parse(&url).ok()?.join(&to).ok()) {
                if origin_of(next.as_str()) != origin_of(&url) {
                    return Err(StoreError::other(format!("{} sent the request on to another server, {}", host_of(&url), origin_of(next.as_str()))));
                }
                // Only 307 and 308 repeat the request as it is.
                if method != "GET" && !matches!(status, 307 | 308) {
                    let message = format!("{} answered the {method} with a redirect ({status}), so it does not count as done: the address may have changed", host_of(&url));
                    return Err(StoreError::new(Kind::Http { status }, message));
                }
                url = next.to_string();
                continue;
            }
        }
        let headers = response.headers().iter().filter_map(|(n, v)| Some((n.as_str().to_string(), v.to_str().ok()?.to_string()))).collect();
        let body = response.body_mut().with_config().limit(limit).read_to_vec().map_err(failed)?;
        let mut reply = Reply { status, body, etag: None, retry_after: None, headers };
        reply.etag = reply.header("etag").map(str::to_string);
        reply.retry_after = reply.header("retry-after").and_then(|v| v.trim().parse().ok());
        return Ok(reply);
    }
    Err(StoreError::other(format!("{} keeps sending the request on", host_of(&url))))
}

/// The failure an answer that is not a success means: "<what> failed
/// (status): <what the server said>", sorted by status.
pub fn from_reply(what: &str, reply: &Reply) -> StoreError {
    let said = String::from_utf8_lossy(&reply.body);
    let kind = match reply.status {
        // Dropbox answers a full account with 409, Drive with 403.
        409 | 403 if said.contains("insufficient_space") || said.contains("storageQuotaExceeded") => Kind::Full,
        // Drive says it is rate limited with a 403.
        403 if said.contains("ateLimitExceeded") => Kind::RateLimited { after: reply.retry_after.map(Duration::from_secs) },
        // A token without the scopes needed: signing in again asks for them.
        403 if said.contains("insufficientScopes") || said.contains("ACCESS_TOKEN_SCOPE_INSUFFICIENT") || said.contains("missing_scope") => Kind::SignIn,
        401 => Kind::SignIn,
        403 => Kind::Forbidden,
        404 => Kind::NotFound,
        412 => Kind::Changed,
        // WebDAV's Locked: another client holds the file.
        423 => Kind::Busy,
        429 => Kind::RateLimited { after: reply.retry_after.map(Duration::from_secs) },
        // WebDAV's Insufficient Storage.
        507 => Kind::Full,
        status => Kind::Http { status },
    };
    failed(kind, what, reply.status, &said)
}

/// An answer that is not a success as a failure of `kind`: "<what> failed
/// (status): <what the server said>".
pub(crate) fn failed(kind: Kind, what: &str, status: u16, said: &str) -> StoreError {
    StoreError::new(kind, format!("{what} failed ({status}): {}{}", kind.preface(), said.trim()))
}

/// Why a request got no answer, sorted and said in plain words.
fn failure(error: &ureq::Error, url: &str) -> StoreError {
    use std::io::ErrorKind;
    let host = host_of(url);
    let certificate = || StoreError::new(Kind::Certificate, format!("The secure connection to {host} failed: its certificate is not trusted"));
    let offline = |message: String| StoreError::offline(message);
    match error {
        ureq::Error::Timeout(ureq::Timeout::Connect) | ureq::Error::ConnectionFailed => offline(format!("{host} doesn't answer")),
        ureq::Error::Timeout(_) => offline(format!("{host} took too long to answer")),
        ureq::Error::HostNotFound => offline(format!("{host} wasn't found: check the address and the network connection")),
        ureq::Error::TooManyRedirects => StoreError::other(format!("{host} keeps sending the request on")),
        ureq::Error::BodyExceedsLimit(_) => StoreError::data(format!("{host} sent more than SyncKit takes")),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => certificate(),
        ureq::Error::Io(e) => match e.kind() {
            ErrorKind::ConnectionRefused => offline(format!("Nothing answers at this address on {host}: the server may be off, or its port another")),
            ErrorKind::InvalidData => certificate(),
            _ if matches!(e.raw_os_error(), Some(11001..=11004)) || e.to_string().contains("lookup address") => {
                offline(format!("{host} wasn't found: check the address and the network connection"))
            }
            _ => offline(format!("{host} can't be reached ({e})")),
        },
        other => offline(format!("{host} can't be reached ({other})")),
    }
}

/// Scheme, host and port of a URL ("" if it isn't one).
pub(crate) fn origin_of(url: &str) -> String {
    url::Url::parse(url).map(|u| u.origin().ascii_serialization()).unwrap_or_default()
}

/// The host of a URL, for messages.
pub fn host_of(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| url.to_string())
}

/// A Basic `Authorization` header for a login, wiped when dropped like the
/// password it carries.
#[cfg(feature = "webdav")]
pub fn basic(user: &str, password: &str) -> Secret {
    use base64::Engine;
    let pair = zeroize::Zeroizing::new(format!("{user}:{password}"));
    Secret::new(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(pair.as_bytes())))
}

/// Whether plain `http://` may go to this host (spec §4.5): a private
/// address, a single-label name, `.local` / `.lan`, or Tailscale. Basic auth
/// over http sends the password in the clear, so anything else needs https.
#[cfg(feature = "webdav")]
pub fn plain_http_allowed(host: &str) -> bool {
    use std::net::IpAddr;
    let host = host.trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            ip.is_private() || ip.is_loopback() || ip.is_link_local() || (a == 100 && (64..128).contains(&b))
        }
        Ok(IpAddr::V6(ip)) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00 || (ip.segments()[0] & 0xffc0) == 0xfe80,
        Err(_) => !host.contains('.') || host.ends_with(".local") || host.ends_with(".lan") || host.ends_with(".ts.net"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn reply(status: u16) -> Reply {
        Reply { status, body: b"nope".to_vec(), etag: None, retry_after: Some(120), headers: Vec::new() }
    }

    #[test]
    fn answers_are_sorted_by_status() {
        assert_eq!(from_reply("PUT", &reply(401)).kind, Kind::SignIn);
        let forbidden = from_reply("WebDAV upload", &reply(403));
        assert_eq!(forbidden.kind, Kind::Forbidden);
        assert_eq!(forbidden.message, "WebDAV upload failed (403): the login is accepted, but it may not do this here. nope");
        let said = |body: &str| from_reply("PUT", &Reply { body: body.into(), retry_after: None, ..reply(403) }).kind;
        assert_eq!(said(r#"{"error":{"errors":[{"reason":"insufficientScopes"}]}}"#), Kind::SignIn, "a token without the scopes");
        assert_eq!(said(r#"{"error":{"details":[{"reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}]}}"#), Kind::SignIn);
        assert_eq!(said(r#"{"error_summary":"missing_scope/"}"#), Kind::SignIn);
        assert_eq!(said(r#"{"error":{"errors":[{"reason":"storageQuotaExceeded"}]}}"#), Kind::Full);
        assert_eq!(said(r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#), Kind::RateLimited { after: None });
        assert_eq!(from_reply("PUT", &reply(412)).kind, Kind::Changed);
        assert_eq!(from_reply("PUT", &reply(423)).kind, Kind::Busy);
        assert_eq!(from_reply("PUT", &reply(429)).kind, Kind::RateLimited { after: Some(Duration::from_secs(120)) });
        assert_eq!(from_reply("PUT", &reply(507)).kind, Kind::Full);
        let e = from_reply("WebDAV upload", &reply(500));
        assert_eq!(e.kind, Kind::Http { status: 500 });
        assert_eq!(e.message, "WebDAV upload failed (500): nope");
    }

    #[test]
    #[cfg(feature = "webdav")]
    fn plain_http_only_stays_at_home() {
        for host in ["192.168.1.10", "10.0.0.2", "172.16.5.1", "127.0.0.1", "100.101.102.103", "nas", "nas.local", "nas.lan", "nas.tail1234.ts.net", "[fd00::1]", "[::1]"] {
            assert!(plain_http_allowed(host), "{host}");
        }
        for host in ["example.com", "8.8.8.8", "100.200.1.1", "nas.example.org", "[2001:db8::1]"] {
            assert!(!plain_http_allowed(host), "{host}");
        }
    }

    /// An answer with `status`, further header lines (each ending in
    /// `\r\n`) and `body`.
    #[cfg(any(feature = "dropbox", feature = "gdrive", feature = "onedrive"))]
    pub(crate) fn respond(status: u16, extra: &str, body: &str) -> String {
        format!("HTTP/1.1 {status} X\r\n{extra}Content-Length: {}\r\n\r\n{body}", body.len())
    }

    /// A server on a free local port that gives each request, read whole,
    /// the answer `answer` makes from its first line.
    pub(crate) fn serve(answer: impl Fn(&str) -> String + Send + 'static) -> String {
        serve_requests(move |line, _| answer(line))
    }

    /// The same, with the answer made from the first line and the body.
    pub(crate) fn serve_requests(answer: impl Fn(&str, &[u8]) -> String + Send + 'static) -> String {
        serve_requests_with_headers(move |line, _, body| answer(line, body))
    }

    /// The same, with the headers too, their names in lowercase.
    pub(crate) fn serve_requests_with_headers(answer: impl Fn(&str, &[(String, String)], &[u8]) -> String + Send + 'static) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                // The body is read too: closing on an unread body resets the connection.
                let mut headers = Vec::new();
                let mut header = String::new();
                while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                    if let Some((name, value)) = header.split_once(':') {
                        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
                    }
                    header.clear();
                }
                let length = headers.iter().find(|(name, _)| name == "content-length").and_then(|(_, value)| value.parse().ok()).unwrap_or(0);
                if headers.iter().any(|(name, _)| name == "expect") {
                    let _ = (&stream).write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                // One answer a connection, and the client is told: it would
                // send its next request into the closed one otherwise.
                let answer = answer(&line, &headers, &body).replacen("\r\n", "\r\nConnection: close\r\n", 1);
                let _ = (&stream).write_all(answer.as_bytes());
            }
        });
        address
    }

    #[test]
    fn a_login_follows_its_server_only_to_the_same_origin() {
        let elsewhere = serve(|_| "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nno".into());
        let server = serve(move |line| {
            if line.contains("/moved") {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".into()
            } else if line.contains("/away") {
                format!("HTTP/1.1 302 Found\r\nLocation: {elsewhere}/x\r\nContent-Length: 0\r\n\r\n")
            } else {
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: /moved\r\nContent-Length: 0\r\n\r\n".into()
            }
        });
        let login = [("Authorization", "Bearer t")];
        assert_eq!(send("GET", &format!("{server}/file"), &login, &[]).unwrap().body, b"ok");
        let refused = send("GET", &format!("{server}/away"), &login, &[]).unwrap_err();
        assert!(refused.message.contains("another server"), "{}", refused.message);
    }

    #[test]
    fn only_a_get_follows_a_redirect_that_is_not_a_repeat() {
        let server = serve(|line| match line.contains("/moved") {
            true => "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".into(),
            false => "HTTP/1.1 302 Found\r\nLocation: /moved\r\nContent-Length: 0\r\n\r\n".into(),
        });
        for headers in [&[][..], &[("Authorization", "Bearer t")]] {
            assert_eq!(send("GET", &server, headers, &[]).unwrap().body, b"ok");
            assert_eq!(send("POST", &server, headers, b"form").unwrap_err().kind, Kind::Http { status: 302 });
        }
    }

    #[test]
    fn an_api_answer_is_bounded() {
        let big = API_LIMIT as usize + 1;
        let server = serve(move |_| format!("HTTP/1.1 200 OK\r\nContent-Length: {big}\r\n\r\n{}", " ".repeat(big)));
        assert_eq!(send("GET", &server, &[], &[]).unwrap_err().kind, Kind::Data);
    }

    #[test]
    fn a_closed_port_is_offline() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let e = send("GET", &format!("http://{closed}/"), &[], &[]).unwrap_err();
        assert_eq!(e.kind, Kind::Offline);
        assert!(e.message.starts_with("Nothing answers"), "{}", e.message);
    }
}
