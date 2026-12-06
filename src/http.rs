//! SyncKit's own HTTP requests: the requests OpenDAL does not send (WebDAV's
//! conditional `PUT`, its quota), the clouds' APIs and their sign-in. Failures come
//! back sorted into the store error kinds, with a sentence for the person.

use crate::error::{Kind, StoreError};
use std::sync::OnceLock;
use std::time::Duration;
use ureq::config::RedirectAuthHeaders;
use ureq::{Agent, ResponseExt};

/// The largest answer read: a big illustrated book, with room to spare.
const MAX_BODY: u64 = 300 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(60);
/// How long to wait for a server to pick up: one that is off says nothing at all.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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
}

/// One client for SyncKit, so connections to a server are reused.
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
            .user_agent(concat!("SyncKit/", env!("CARGO_PKG_VERSION")))
            .redirect_auth_headers(RedirectAuthHeaders::SameHost)
            .build()
            .into()
    })
}

/// Sends a request with headers and a body, and reads the answer. A request
/// that carries a login is refused when a redirect leads it off the server,
/// so the login never leaves it; one without (a cloud's short-lived download
/// address) may follow.
pub fn send(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Reply, StoreError> {
    let mut request = ureq::http::Request::builder().method(method).uri(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(body.to_vec()).map_err(|e| StoreError::unsupported(format!("{method} {}: {e}", host_of(url))))?;
    let failed = |e: ureq::Error| failure(&e, url);
    let mut response = agent().run(request).map_err(failed)?;
    let carries_login = headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("authorization"));
    if carries_login && origin_of(&response.get_uri().to_string()) != origin_of(url) {
        return Err(StoreError::new(Kind::Http { status: 0 }, format!("{} sent the request on to another server", host_of(url))));
    }
    let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let etag = header("etag");
    let retry_after = header("retry-after").and_then(|v| v.trim().parse().ok());
    let status = response.status().as_u16();
    let body = response.body_mut().with_config().limit(MAX_BODY).read_to_vec().map_err(failed)?;
    Ok(Reply { status, body, etag, retry_after })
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
        401 | 403 => Kind::SignIn,
        404 => Kind::NotFound,
        412 => Kind::Changed,
        // WebDAV's Locked: another client holds the file.
        423 => Kind::Busy,
        429 => Kind::RateLimited { after: reply.retry_after.map(Duration::from_secs) },
        // WebDAV's Insufficient Storage.
        507 => Kind::Full,
        status => Kind::Http { status },
    };
    StoreError::new(kind, format!("{what} failed ({}): {}", reply.status, said.trim()))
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
        ureq::Error::TooManyRedirects => StoreError::new(Kind::Http { status: 0 }, format!("{host} keeps sending the request on")),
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
fn origin_of(url: &str) -> String {
    url::Url::parse(url).map(|u| u.origin().ascii_serialization()).unwrap_or_default()
}

/// The host of a URL, for messages.
pub fn host_of(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| url.to_string())
}

/// A Basic `Authorization` header for a login.
#[cfg(feature = "webdav")]
pub fn basic(user: &str, password: &str) -> String {
    use base64::Engine;
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}")))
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
mod tests {
    use super::*;

    fn reply(status: u16) -> Reply {
        Reply { status, body: b"nope".to_vec(), etag: None, retry_after: Some(120) }
    }

    #[test]
    fn answers_are_sorted_by_status() {
        assert_eq!(from_reply("PUT", &reply(401)).kind, Kind::SignIn);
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

    #[test]
    fn a_closed_port_is_offline() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let e = send("GET", &format!("http://{closed}/"), &[], &[]).unwrap_err();
        assert_eq!(e.kind, Kind::Offline);
        assert!(e.message.starts_with("Nothing answers"), "{}", e.message);
    }
}
