//! Dropbox: the files of the app's own Dropbox folder (an app with app-folder
//! access), through its HTTP API. Its revisions are Dropbox's `rev`, and its
//! writes keep their conditions themselves.

use crate::cloud::{self, Cloud, CloudSetup, Login};
use crate::error::StoreError;
use crate::http;
use crate::oauth::Provider;
use crate::platform::Platform;
use crate::store::{self, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::SystemTime;

const LABEL: &str = "Dropbox";
const API: &str = "https://api.dropboxapi.com/2";
const CONTENT: &str = "https://content.dropboxapi.com/2";

/// Dropbox as an OAuth provider: a public client (no secret) asking for a
/// refresh token.
pub(crate) fn provider(setup: CloudSetup) -> Provider {
    Provider {
        label: LABEL,
        authorize_url: "https://www.dropbox.com/oauth2/authorize",
        token_url: "https://api.dropboxapi.com/oauth2/token",
        scope: None,
        extra: &[("token_access_type", "offline")],
        scope_on_token: false,
        client_id: setup.client_id,
        client_secret: setup.client_secret,
        redirect: setup.redirect,
    }
}

/// The app's Dropbox folder.
pub struct Dropbox {
    login: Login,
    /// Where the API answers (a local server in tests).
    api: String,
    /// Where the calls that move a file's bytes answer.
    content: String,
}

impl Dropbox {
    /// Dropbox with the app's client (its app key) and credential keys.
    pub fn new(platform: Arc<dyn Platform>, setup: CloudSetup) -> Self {
        Dropbox { login: Login::new(provider(setup.clone()), platform, setup), api: API.to_string(), content: CONTENT.to_string() }
    }

    /// A JSON call to the API (`endpoint` like `files/delete_v2`).
    fn rpc(&self, endpoint: &str, body: Value) -> Result<http::Reply, StoreError> {
        let (url, body) = (format!("{}/{endpoint}", self.api), body.to_string());
        self.login.authorized(|bearer| http::send("POST", &url, &[("Authorization", bearer), ("Content-Type", "application/json")], body.as_bytes()))
    }

    /// A call that moves a file's bytes: its arguments go in the
    /// `Dropbox-API-Arg` header, the bytes of an upload in the body (`None`
    /// for a download, whose bytes are the answer).
    fn transfer(&self, endpoint: &str, arg: &Value, upload: Option<&[u8]>) -> Result<http::Reply, StoreError> {
        let (url, arg) = (format!("{}/{endpoint}", self.content), header_json(arg));
        self.login.authorized(|bearer| {
            let mut headers = vec![("Authorization", bearer), ("Dropbox-API-Arg", &arg)];
            if upload.is_some() {
                headers.push(("Content-Type", "application/octet-stream"));
            }
            http::send_file("POST", &url, &headers, upload.unwrap_or_default())
        })
    }

    /// A file's metadata; `None` when there is no such file (a folder by that
    /// name is none either).
    fn metadata(&self, path: &str) -> Result<Option<Value>, StoreError> {
        let reply = self.rpc("files/get_metadata", json!({ "path": path_of(path) }))?;
        match reply.status {
            200 => Ok(Some(cloud::json(&reply.body, "Dropbox file")?).filter(|metadata| metadata[".tag"] == "file")),
            _ if not_found(&reply) => Ok(None),
            _ => self.login.settle(Err(http::from_reply("Dropbox file", &reply))),
        }
    }
}

/// Whether an answer says there is no such file (or no app folder yet).
fn not_found(reply: &http::Reply) -> bool {
    reply.status == 409 && String::from_utf8_lossy(&reply.body).contains("not_found")
}

/// Whether an answer says a write met another file or version (`path/conflict/..`).
fn conflict(reply: &http::Reply) -> bool {
    reply.status == 409 && String::from_utf8_lossy(&reply.body).contains("conflict")
}

/// JSON for an HTTP header: Dropbox wants DEL and anything beyond ASCII
/// escaped, as a header carries ASCII only.
fn header_json(value: &Value) -> String {
    use std::fmt::Write;
    let mut header = String::new();
    for unit in value.to_string().encode_utf16() {
        match unit < 0x7f {
            true => header.push(char::from(unit as u8)),
            false => {
                let _ = write!(header, "\\u{unit:04x}");
            }
        }
    }
    header
}

/// The revision in a file's metadata: its `rev`.
fn rev_of(metadata: &Value) -> Result<Revision, StoreError> {
    cloud::revision_in(metadata, "rev", LABEL)
}

/// A file's path in the app folder.
fn path_of(name: &str) -> String {
    format!("/{}", name.trim_start_matches('/'))
}

impl Cloud for Dropbox {
    fn login(&self) -> &Login {
        &self.login
    }
}

impl Store for Dropbox {
    fn id(&self) -> &'static str {
        "dropbox"
    }

    fn label(&self) -> &'static str {
        LABEL
    }

    fn caps(&self) -> Caps {
        Caps { conditional: Conditional::Atomic, quota: true, needs_network: true }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        cloud::root_only(dir, LABEL)?;
        self.login.settle((|| {
            let mut entries = Vec::new();
            let mut endpoint = "files/list_folder";
            let mut body = json!({ "path": "" });
            loop {
                let reply = self.rpc(endpoint, body)?;
                // An app folder nothing was ever written to doesn't exist yet.
                if not_found(&reply) {
                    return Ok(entries);
                }
                if reply.status != 200 {
                    return Err(http::from_reply("Dropbox list", &reply));
                }
                let page = cloud::json(&reply.body, "Dropbox list")?;
                for entry in page["entries"].as_array().into_iter().flatten().filter(|e| e[".tag"] == "file") {
                    if let Some(name) = entry["name"].as_str() {
                        entries.push(Entry { name: name.to_string(), revision: None, size: entry["size"].as_u64().unwrap_or(0) });
                    }
                }
                store::bounded(&entries, LABEL)?;
                if page["has_more"] != true {
                    return Ok(entries);
                }
                // The rest of a long folder comes page by page.
                endpoint = "files/list_folder/continue";
                body = json!({ "cursor": page["cursor"] });
            }
        })())
    }

    /// The bytes and the revision they are: the answer names it.
    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        let reply = self.transfer("files/download", &json!({ "path": path_of(path) }), None)?;
        match reply.status {
            200 => {
                let metadata = reply.header("dropbox-api-result").and_then(|result| serde_json::from_str(result).ok()).unwrap_or(Value::Null);
                Ok((reply.body, rev_of(&metadata)?))
            }
            _ if not_found(&reply) => Err(StoreError::not_found(format!("Dropbox has no {path}"))),
            _ => self.login.settle(Err(http::from_reply("Dropbox download", &reply))),
        }
    }

    /// Dropbox keeps the condition itself: `IfMatch` replaces only that
    /// revision (`update`, strict conflicts), `IfAbsent` only adds.
    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        let (mode, strict) = match &when {
            Precondition::None => (json!("overwrite"), false),
            Precondition::IfAbsent => (json!("add"), false),
            Precondition::IfMatch(revision) => (json!({ ".tag": "update", "update": cloud::tag(revision, LABEL)? }), true),
        };
        let arg = json!({ "path": path_of(path), "mode": mode, "autorename": false, "mute": true, "strict_conflict": strict });
        let reply = self.transfer("files/upload", &arg, Some(data))?;
        match reply.status {
            200 => rev_of(&cloud::json(&reply.body, "Dropbox upload")?),
            // An update of a file that is gone lost to a delete.
            _ if conflict(&reply) || (strict && not_found(&reply)) => Err(cloud::changed(path, LABEL)),
            _ => self.login.settle(Err(http::from_reply("Dropbox upload", &reply))),
        }
    }

    /// `IfMatch` deletes only that revision (`parent_rev`).
    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        let mut arg = json!({ "path": path_of(path) });
        let tag = cloud::delete_tag(&when, LABEL)?;
        if let Some(tag) = tag {
            arg["parent_rev"] = json!(tag);
        }
        let reply = self.rpc("files/delete_v2", arg)?;
        match (reply.status, tag) {
            (200, _) => Ok(()),
            (_, None) if not_found(&reply) => Ok(()),
            // Refused under a condition: whatever Dropbox calls it, a file
            // gone or no longer at the revision is another device's write.
            (_, Some(_)) if not_found(&reply) => Err(cloud::changed(path, LABEL)),
            (409, Some(tag)) if !cloud::is_at(self.revision(path)?, tag) => Err(cloud::changed(path, LABEL)),
            _ => self.login.settle(Err(http::from_reply("Dropbox delete", &reply))),
        }
    }

    fn revision(&self, path: &str) -> Result<Option<Revision>, StoreError> {
        self.metadata(path)?.map(|metadata| rev_of(&metadata)).transpose()
    }

    /// When Dropbox got the file (`client_modified` is what the uploader says).
    fn modified(&self, path: &str) -> Result<Option<SystemTime>, StoreError> {
        Ok(self.metadata(path)?.and_then(|metadata| cloud::time_in(&metadata, "server_modified")))
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        let reply = self.rpc("users/get_space_usage", Value::Null)?;
        let reply = self.login.expect(reply, &[200], "Dropbox space")?;
        let usage = cloud::json(&reply.body, "Dropbox space")?;
        // A team account shares its space: its own `used` counts against the team's.
        let used = usage["allocation"]["used"].as_u64().or_else(|| usage["used"].as_u64());
        Ok(used.zip(usage["allocation"]["allocated"].as_u64()).map(|(used, total)| Quota { used, total }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::tests::setup;
    use crate::error::Kind;
    use crate::oauth::Redirect;

    #[test]
    fn the_authorize_address_asks_for_offline_access_at_the_registered_callback() {
        let mut setup = setup("key");
        setup.redirect = Redirect::Loopback { port: 51943, path: "/dropbox" };
        let url = provider(setup).auth_url("challenge", "state");
        assert!(url.starts_with("https://www.dropbox.com/oauth2/authorize?"));
        assert!(url.contains("client_id=key"));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A51943%2Fdropbox"));
        assert!(url.contains("token_access_type=offline"));
        assert!(!url.contains("scope="));
    }

    #[test]
    fn files_sit_in_the_app_folder() {
        assert_eq!(path_of("positions-pc.json"), "/positions-pc.json");
        assert_eq!(path_of("/books-pc.json"), "/books-pc.json");
    }

    #[test]
    fn a_missing_file_is_told_from_a_conflict() {
        let reply = |body: &str| http::Reply { status: 409, body: body.as_bytes().to_vec(), etag: None, retry_after: None, headers: Vec::new() };
        assert!(not_found(&reply(r#"{"error_summary": "path/not_found/.."}"#)));
        assert!(!not_found(&reply(r#"{"error_summary": "path/conflict/file/.."}"#)));
        assert!(conflict(&reply(r#"{"error_summary": "path/conflict/file/.."}"#)));
    }

    #[test]
    fn a_header_argument_is_ascii() {
        let arg = json!({ "path": "/Нотатки é.bin" });
        let header = header_json(&arg);
        assert!(header.is_ascii(), "{header}");
        assert_eq!(serde_json::from_str::<Value>(&header).unwrap(), arg);
    }

    /// One request as the fake Dropbox saw it: the endpoint and its arguments
    /// (the `Dropbox-API-Arg` header or the JSON body).
    #[derive(Debug, Clone)]
    struct Seen {
        endpoint: String,
        arg: Value,
    }

    /// A Dropbox whose API is a local server: `answer` gives each request's
    /// status, extra headers and body, and every request is kept.
    fn fake_dropbox(answer: impl Fn(&Seen) -> (u16, String, String) + Send + 'static) -> (Dropbox, Arc<std::sync::Mutex<Vec<Seen>>>) {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = log.clone();
        let server = crate::http::tests::serve_requests_with_headers(move |line, headers, body| {
            let endpoint = line.split_whitespace().nth(1).unwrap_or_default().trim_start_matches('/').to_string();
            let arg = headers.iter().find(|(name, _)| name == "dropbox-api-arg").map(|(_, value)| serde_json::from_str(value).unwrap());
            let arg = arg.unwrap_or_else(|| serde_json::from_slice(body).unwrap_or(Value::Null));
            let seen = Seen { endpoint, arg };
            let (status, extra, reply) = answer(&seen);
            kept.lock().unwrap().push(seen);
            crate::http::tests::respond(status, &extra, &reply)
        });
        let mut dropbox = Dropbox::new(Arc::new(crate::cloud::tests::MemPlatform::default()), setup("key"));
        (dropbox.api, dropbox.content) = (server.clone(), server);
        dropbox.login.assume("token");
        (dropbox, log)
    }

    #[test]
    fn a_download_is_the_revision_dropbox_names() {
        let (dropbox, _) = fake_dropbox(|_| (200, "Dropbox-API-Result: {\"rev\": \"a1\"}\r\n".into(), "abc".into()));
        let (bytes, revision) = dropbox.get("db.bin").unwrap();
        assert_eq!((bytes, revision), (b"abc".to_vec(), Revision::Strong("a1".into())));
    }

    #[test]
    fn writes_carry_their_condition_and_a_lost_one_is_changed() {
        let (dropbox, log) = fake_dropbox(|seen| match seen.arg["mode"][".tag"].as_str() {
            Some("update") => (409, String::new(), r#"{"error_summary": "path/conflict/file/.."}"#.into()),
            _ => (200, String::new(), r#"{"rev": "b2"}"#.into()),
        });
        assert_eq!(dropbox.put("db.bin", b"x", Precondition::IfAbsent).unwrap(), Revision::Strong("b2".into()));
        assert_eq!(dropbox.put("db.bin", b"x", Precondition::IfMatch(Revision::Strong("a1".into()))).unwrap_err().kind, Kind::Changed);
        assert_eq!(dropbox.put("db.bin", b"x", Precondition::None).unwrap(), Revision::Strong("b2".into()));
        let hash = Precondition::IfMatch(Revision::of_content(b"x"));
        assert_eq!(dropbox.put("db.bin", b"x", hash).unwrap_err().kind, Kind::Unsupported);
        let log = log.lock().unwrap();
        assert_eq!(log[0].arg["mode"], json!("add"));
        assert_eq!((log[1].arg["mode"]["update"].as_str(), log[1].arg["strict_conflict"].as_bool()), (Some("a1"), Some(true)));
        assert_eq!(log[2].arg["mode"], json!("overwrite"));
        assert_eq!(log.len(), 3, "a hash is refused before any request");
    }

    #[test]
    fn a_delete_under_a_condition_names_the_revision_and_a_moved_file_is_changed() {
        let (dropbox, log) = fake_dropbox(|seen| match seen.endpoint.as_str() {
            "files/delete_v2" => (409, String::new(), r#"{"error_summary": "path_write/.."}"#.into()),
            "files/get_metadata" => (200, String::new(), r#"{".tag": "file", "rev": "c3"}"#.into()),
            _ => (500, String::new(), "unexpected".into()),
        });
        let refused = dropbox.delete("db.bin", Precondition::IfMatch(Revision::Strong("a1".into())));
        assert_eq!(refused.unwrap_err().kind, Kind::Changed);
        assert_eq!(log.lock().unwrap()[0].arg["parent_rev"], json!("a1"));
        assert_eq!(dropbox.revision("db.bin").unwrap(), Some(Revision::Strong("c3".into())));
    }

    #[test]
    fn a_files_time_is_when_dropbox_got_it() {
        let (dropbox, log) = fake_dropbox(|seen| match seen.arg["path"].as_str() {
            Some("/db.bin") => (200, String::new(), r#"{".tag": "file", "rev": "c3", "client_modified": "2001-01-01T00:00:00Z", "server_modified": "2020-09-13T12:26:40Z"}"#.into()),
            Some("/garbled") => (200, String::new(), r#"{".tag": "file", "rev": "c3", "server_modified": "yesterday"}"#.into()),
            Some("/folder") => (200, String::new(), r#"{".tag": "folder"}"#.into()),
            _ => (409, String::new(), r#"{"error_summary": "path/not_found/.."}"#.into()),
        });
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        assert_eq!(dropbox.modified("db.bin"), Ok(Some(time)));
        for none in ["garbled", "folder", "missing"] {
            assert_eq!(dropbox.modified(none), Ok(None), "{none}");
        }
        assert!(log.lock().unwrap().iter().all(|seen| seen.endpoint == "files/get_metadata"), "the file is not read");
    }
}
