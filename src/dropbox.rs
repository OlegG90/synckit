//! Dropbox: the files of the app's own Dropbox folder (an app with app-folder
//! access), through its HTTP API. Moved from Book Reader as it was.

use crate::cloud::{self, Cloud, CloudSetup, Login};
use crate::error::StoreError;
use crate::http;
use crate::oauth::Provider;
use crate::platform::Platform;
use crate::store::{self, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use std::sync::Arc;

const LABEL: &str = "Dropbox";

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
}

impl Dropbox {
    /// Dropbox with the app's client (its app key) and credential keys.
    pub fn new(platform: Arc<dyn Platform>, setup: CloudSetup) -> Self {
        Dropbox { login: Login::new(provider(setup.clone()), platform, setup) }
    }

    /// Posts to the API with the login; a content call's arguments go in the
    /// `Dropbox-API-Arg` header, the others' in the JSON body.
    fn call(&self, url: &str, arg: Option<&serde_json::Value>, content_type: Option<&str>, body: &[u8]) -> Result<http::Reply, StoreError> {
        let bearer = self.login.bearer()?;
        let arg = arg.map(serde_json::Value::to_string);
        let mut headers = vec![("Authorization", bearer.expose())];
        if let Some(content_type) = content_type {
            headers.push(("Content-Type", content_type));
        }
        if let Some(arg) = &arg {
            headers.push(("Dropbox-API-Arg", arg));
        }
        http::send("POST", url, &headers, body)
    }

    /// A JSON call to the API.
    fn rpc(&self, url: &str, body: serde_json::Value) -> Result<http::Reply, StoreError> {
        self.call(url, None, Some("application/json"), body.to_string().as_bytes())
    }
}

/// Whether an answer says there is no such file (or no app folder yet).
fn not_found(reply: &http::Reply) -> bool {
    reply.status == 409 && String::from_utf8_lossy(&reply.body).contains("not_found")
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
        Caps { conditional: Conditional::None, quota: true, needs_network: true }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        cloud::root_only(dir, LABEL)?;
        self.login.settle((|| {
            let mut entries = Vec::new();
            let mut url = "https://api.dropboxapi.com/2/files/list_folder";
            let mut body = serde_json::json!({ "path": "" });
            loop {
                let reply = self.rpc(url, body)?;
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
                url = "https://api.dropboxapi.com/2/files/list_folder/continue";
                body = serde_json::json!({ "cursor": page["cursor"] });
            }
        })())
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        let arg = serde_json::json!({ "path": path_of(path) });
        let bearer = self.login.bearer()?;
        let headers = [("Authorization", bearer.expose()), ("Dropbox-API-Arg", &arg.to_string())];
        let reply = self.login.settle(http::send_file("POST", "https://content.dropboxapi.com/2/files/download", &headers, &[]))?;
        match reply.status {
            200 => {
                let revision = Revision::of_content(&reply.body);
                Ok((reply.body, revision))
            }
            _ if not_found(&reply) => Err(StoreError::not_found(format!("Dropbox has no {path}"))),
            _ => self.login.settle(Err(http::from_reply("Dropbox download", &reply))),
        }
    }

    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        cloud::unconditional(&when, LABEL)?;
        let arg = serde_json::json!({ "path": path_of(path), "mode": "overwrite", "autorename": false, "mute": true });
        let reply = self.login.settle(self.call("https://content.dropboxapi.com/2/files/upload", Some(&arg), Some("application/octet-stream"), data))?;
        match reply.status {
            200 => Ok(Revision::of_content(data)),
            _ => self.login.settle(Err(http::from_reply("Dropbox upload", &reply))),
        }
    }

    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        cloud::unconditional(&when, LABEL)?;
        let reply = self.login.settle(self.rpc("https://api.dropboxapi.com/2/files/delete_v2", serde_json::json!({ "path": path_of(path) })))?;
        match reply.status {
            200 => Ok(()),
            _ if not_found(&reply) => Ok(()),
            _ => self.login.settle(Err(http::from_reply("Dropbox delete", &reply))),
        }
    }

    /// The listing names no revision, so nothing is asked for.
    fn revision(&self, _path: &str) -> Result<Option<Revision>, StoreError> {
        Ok(None)
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        let reply = self.login.settle(self.call("https://api.dropboxapi.com/2/users/get_space_usage", None, Some("application/json"), b"null"))?;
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
        let reply = |body: &str| http::Reply { status: 409, body: body.as_bytes().to_vec(), etag: None, retry_after: None };
        assert!(not_found(&reply(r#"{"error_summary": "path/not_found/.."}"#)));
        assert!(!not_found(&reply(r#"{"error_summary": "path/conflict/file/.."}"#)));
    }
}
