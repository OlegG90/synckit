//! Google Drive: the files of the app's hidden Drive folder (`appDataFolder`,
//! scope `drive.appdata`), through the Drive v3 API. Moved from Book Reader as
//! it was.

use crate::cloud::{self, Cloud, CloudSetup, Login};
use crate::error::StoreError;
use crate::http;
use crate::oauth::{self, Provider};
use crate::platform::Platform;
use crate::store::{self, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use std::sync::Arc;

const LABEL: &str = "Google Drive";
const FILES: &str = "https://www.googleapis.com/drive/v3/files";
const UPLOADS: &str = "https://www.googleapis.com/upload/drive/v3/files";

/// Google as an OAuth provider: the app's own hidden folder only, with a
/// refresh token and the consent screen that hands one out.
pub(crate) fn provider(setup: CloudSetup) -> Provider {
    Provider {
        label: LABEL,
        authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        scope: Some("https://www.googleapis.com/auth/drive.appdata"),
        extra: &[("access_type", "offline"), ("prompt", "consent")],
        scope_on_token: false,
        client_id: setup.client_id,
        client_secret: setup.client_secret,
        redirect: setup.redirect,
    }
}

/// The app's hidden Drive folder.
pub struct GoogleDrive {
    login: Login,
}

impl GoogleDrive {
    /// Google Drive with the app's client (a Desktop client with its secret,
    /// or an Android client without) and credential keys.
    pub fn new(platform: Arc<dyn Platform>, setup: CloudSetup) -> Self {
        GoogleDrive { login: Login::new(provider(setup.clone()), platform, setup) }
    }

    /// Sends a request with the login.
    fn send(&self, method: &str, url: &str, content_type: Option<&str>, body: &[u8]) -> Result<http::Reply, StoreError> {
        let bearer = self.login.bearer()?;
        let mut headers = vec![("Authorization", bearer.expose())];
        if let Some(content_type) = content_type {
            headers.push(("Content-Type", content_type));
        }
        self.login.settle(http::send(method, url, &headers, body))
    }

    /// A `GET` with the login.
    fn get_url(&self, url: &str) -> Result<http::Reply, StoreError> {
        self.send("GET", url, None, &[])
    }

    /// A file's id by its name, if there is one. Drive allows two files with
    /// one name (two devices creating it at once); every device then picks the
    /// oldest, so they all keep reading and writing the same one.
    fn find_file(&self, name: &str) -> Result<Option<String>, StoreError> {
        Ok(self.find_files(name, 1)?.into_iter().next())
    }

    /// The ids of the files with this name, oldest first, at most `limit`.
    fn find_files(&self, name: &str, limit: u32) -> Result<Vec<String>, StoreError> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("spaces", "appDataFolder")
            .append_pair("q", &name_query(name))
            .append_pair("orderBy", "createdTime")
            .append_pair("fields", "files(id)")
            .append_pair("pageSize", &limit.to_string())
            .finish();
        let reply = self.get_url(&format!("{FILES}?{query}"))?;
        if reply.status != 200 {
            return self.login.settle(Err(http::from_reply("Google Drive list", &reply)));
        }
        let list = cloud::json(&reply.body, "Google Drive list")?;
        Ok(list["files"].as_array().into_iter().flatten().filter_map(|file| file["id"].as_str()).map(str::to_string).collect())
    }
}

/// The Drive search for one file name; quotes and backslashes in names are
/// escaped, as the query language asks.
fn name_query(name: &str) -> String {
    let escaped = name.replace('\\', "\\\\").replace('\'', "\\'");
    format!("name = '{escaped}' and trashed = false")
}

/// The multipart body for creating or replacing a file: its metadata (the
/// app folder on create, nothing on update) and its content.
fn multipart_body(metadata: &serde_json::Value, data: &[u8], content_type: &str) -> (String, Vec<u8>) {
    let boundary = oauth::random_string(32);
    let mut body = Vec::with_capacity(data.len() + 256);
    body.extend_from_slice(format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}").as_bytes());
    body.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Type: {content_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/related; boundary={boundary}"), body)
}

impl Cloud for GoogleDrive {
    fn login(&self) -> &Login {
        &self.login
    }
}

impl Store for GoogleDrive {
    fn id(&self) -> &'static str {
        "gdrive"
    }

    fn label(&self) -> &'static str {
        LABEL
    }

    fn caps(&self) -> Caps {
        Caps { conditional: Conditional::None, quota: true, needs_network: true }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        cloud::root_only(dir, LABEL)?;
        let mut entries = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            query
                .append_pair("spaces", "appDataFolder")
                .append_pair("q", "trashed = false")
                .append_pair("fields", "nextPageToken,files(name,size)")
                .append_pair("pageSize", "1000");
            if let Some(token) = &page_token {
                query.append_pair("pageToken", token);
            }
            let reply = self.get_url(&format!("{FILES}?{}", query.finish()))?;
            if reply.status != 200 {
                return self.login.settle(Err(http::from_reply("Google Drive list", &reply)));
            }
            let page = cloud::json(&reply.body, "Google Drive list")?;
            for file in page["files"].as_array().into_iter().flatten() {
                if let Some(name) = file["name"].as_str() {
                    // Drive sends sizes as strings.
                    let size = file["size"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
                    entries.push(Entry { name: name.to_string(), revision: None, size });
                }
            }
            store::bounded(&entries, LABEL)?;
            match page["nextPageToken"].as_str() {
                Some(token) => page_token = Some(token.to_string()),
                None => return Ok(entries),
            }
        }
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        let Some(id) = self.find_file(path)? else {
            return Err(StoreError::not_found(format!("Google Drive has no {path}")));
        };
        let bearer = self.login.bearer()?;
        let reply = self.login.settle(http::send_file("GET", &format!("{FILES}/{id}?alt=media"), &[("Authorization", bearer.expose())], &[]))?;
        if reply.status != 200 {
            return self.login.settle(Err(http::from_reply("Google Drive download", &reply)));
        }
        let revision = Revision::of_content(&reply.body);
        Ok((reply.body, revision))
    }

    /// Creates the file in the app folder the first time, replaces it afterwards.
    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        cloud::unconditional(&when, LABEL)?;
        let file_id = self.find_file(path)?;
        let metadata = match file_id {
            Some(_) => serde_json::json!({}),
            None => serde_json::json!({ "name": path, "parents": ["appDataFolder"] }),
        };
        // JSON files say so; the rest is opaque.
        let content_type = if path.ends_with(".json") { "application/json" } else { "application/octet-stream" };
        let (content_type, body) = multipart_body(&metadata, data, content_type);
        let reply = match &file_id {
            Some(id) => self.send("PATCH", &format!("{UPLOADS}/{id}?uploadType=multipart"), Some(&content_type), &body),
            None => self.send("POST", &format!("{UPLOADS}?uploadType=multipart"), Some(&content_type), &body),
        }?;
        match reply.status {
            200 => Ok(Revision::of_content(data)),
            _ => self.login.settle(Err(http::from_reply("Google Drive upload", &reply))),
        }
    }

    /// Two files may share a name (see `find_file`): every one goes, each
    /// looked up once (a listing that lags must not loop).
    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        cloud::unconditional(&when, LABEL)?;
        for id in self.find_files(path, 10)? {
            let reply = self.send("DELETE", &format!("{FILES}/{id}"), None, &[])?;
            if !matches!(reply.status, 200 | 204 | 404) {
                return self.login.settle(Err(http::from_reply("Google Drive delete", &reply)));
            }
        }
        Ok(())
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        let reply = self.get_url("https://www.googleapis.com/drive/v3/about?fields=storageQuota")?;
        if reply.status != 200 {
            return self.login.settle(Err(http::from_reply("Google Drive space", &reply)));
        }
        let about = cloud::json(&reply.body, "Google Drive space")?;
        // Drive sends the numbers as strings; an account without a limit has none.
        let number = |key: &str| about["storageQuota"][key].as_str().and_then(|n| n.parse().ok());
        Ok(number("usage").zip(number("limit")).map(|(used, total)| Quota { used, total }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::tests::setup;

    #[test]
    fn the_authorize_address_asks_for_the_app_folder_and_offline_access() {
        let url = provider(setup("client")).auth_url("challenge", "state");
        assert!(url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
        assert!(url.contains("client_id=client"));
        assert!(url.contains("scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fdrive.appdata"));
        assert!(url.contains("access_type=offline") && url.contains("prompt=consent"));
    }

    #[test]
    fn names_with_quotes_stay_one_search_term() {
        assert_eq!(name_query("books-pc.json"), "name = 'books-pc.json' and trashed = false");
        assert_eq!(name_query("book-fp-O'Brien.epub"), r"name = 'book-fp-O\'Brien.epub' and trashed = false");
        assert_eq!(name_query(r"a\b"), r"name = 'a\\b' and trashed = false");
    }

    #[test]
    fn multipart_body_carries_metadata_and_content() {
        let metadata = serde_json::json!({ "name": "positions-pc.json", "parents": ["appDataFolder"] });
        let (content_type, body) = multipart_body(&metadata, br#"{"positions":{}}"#, "application/json");
        let boundary = content_type.strip_prefix("multipart/related; boundary=").unwrap();
        let text = String::from_utf8(body).unwrap();
        assert!(text.starts_with(&format!("--{boundary}\r\n")));
        assert!(text.contains(r#""name":"positions-pc.json""#) && text.contains(r#""parents":["appDataFolder"]"#));
        assert!(text.contains(r#""positions":{}"#));
        assert!(text.ends_with(&format!("\r\n--{boundary}--\r\n")));
        // A replace sends no metadata.
        let (_, body) = multipart_body(&serde_json::json!({}), b"x", "application/octet-stream");
        assert!(!String::from_utf8(body).unwrap().contains("appDataFolder"));
    }
}
