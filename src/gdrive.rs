//! Google Drive, through the Drive v3 API: the files of the app's hidden Drive
//! folder (`appDataFolder`, scope `drive.appdata`), as they were before
//! SyncKit, or of a visible folder of the app's own (scope `drive.file`), where
//! other programs the person opens the files with can read and write them too.

use crate::cloud::{self, Cloud, CloudSetup, Login};
use crate::error::StoreError;
use crate::http;
use crate::oauth::{self, Provider};
use crate::platform::Platform;
use crate::store::{self, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use std::sync::{Arc, Mutex};

const LABEL: &str = "Google Drive";
const API: &str = "https://www.googleapis.com";
/// The app's hidden folder, and nothing else.
const APP_DATA_SCOPE: &str = "https://www.googleapis.com/auth/drive.appdata";
/// Only the files and folders the app made.
const APP_FILES_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const FOLDER_TYPE: &str = "application/vnd.google-apps.folder";

/// Google as an OAuth provider: one scope, with a refresh token and the
/// consent screen that hands one out.
pub(crate) fn provider(setup: CloudSetup, scope: &'static str) -> Provider {
    Provider {
        label: LABEL,
        authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        scope: Some(scope),
        extra: &[("access_type", "offline"), ("prompt", "consent")],
        scope_on_token: false,
        client_id: setup.client_id,
        client_secret: setup.client_secret,
        redirect: setup.redirect,
    }
}

/// The app's files in Google Drive.
pub struct GoogleDrive {
    login: Login,
    space: Space,
    /// Where the Drive API answers (a local server in tests).
    api: String,
}

/// Where the files are kept.
enum Space {
    /// The app's hidden folder.
    AppData,
    /// A visible folder of the app's own, found by its name. `ids` keeps the
    /// folders with the name, oldest first, once found (in memory only).
    Folder { name: String, ids: Mutex<Vec<String>> },
}

impl GoogleDrive {
    /// The app's hidden Drive folder, with the app's client (a Desktop client
    /// with its secret, or an Android client without) and credential keys.
    pub fn new(platform: Arc<dyn Platform>, setup: CloudSetup) -> Self {
        Self::with(platform, setup, Space::AppData)
    }

    /// A visible folder of the app's own, named `folder`, reached with the
    /// `drive.file` scope. The login sees only what the app made, so the
    /// folder is found by its name anywhere in the Drive, also where the
    /// person moved it; it is made at the top of the Drive by the first write,
    /// never by a read. A login kept for the hidden folder does not reach it:
    /// the scope is part of the grant.
    pub fn in_folder(platform: Arc<dyn Platform>, setup: CloudSetup, folder: &str) -> Self {
        Self::with(platform, setup, Space::Folder { name: folder.to_string(), ids: Mutex::new(Vec::new()) })
    }

    fn with(platform: Arc<dyn Platform>, setup: CloudSetup, space: Space) -> Self {
        let scope = match space {
            Space::AppData => APP_DATA_SCOPE,
            Space::Folder { .. } => APP_FILES_SCOPE,
        };
        GoogleDrive { login: Login::new(provider(setup.clone(), scope), platform, setup), space, api: API.to_string() }
    }

    fn files_url(&self) -> String {
        format!("{}/drive/v3/files", self.api)
    }

    fn uploads_url(&self) -> String {
        format!("{}/upload/drive/v3/files", self.api)
    }

    /// A `GET` with the login.
    fn get_url(&self, url: &str) -> Result<http::Reply, StoreError> {
        self.login.send("GET", url, None, &[])
    }

    /// One page of a search for `q` in the store's space, oldest first.
    fn search(&self, q: &str, fields: &str, page_size: u32, page_token: Option<&str>) -> Result<serde_json::Value, StoreError> {
        let spaces = match self.space {
            Space::AppData => "appDataFolder",
            Space::Folder { .. } => "drive",
        };
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("spaces", spaces)
            .append_pair("q", q)
            .append_pair("orderBy", "createdTime")
            .append_pair("fields", fields)
            .append_pair("pageSize", &page_size.to_string());
        if let Some(token) = page_token {
            query.append_pair("pageToken", token);
        }
        let reply = self.get_url(&format!("{}?{}", self.files_url(), query.finish()))?;
        let reply = self.login.expect(reply, &[200], "Google Drive list")?;
        cloud::json(&reply.body, "Google Drive list")
    }

    /// The app's folders, oldest first, and whether they are the ones found
    /// before (else they were looked up now). None for the hidden folder.
    fn folders(&self) -> Result<(Vec<String>, bool), StoreError> {
        let Space::Folder { ids, .. } = &self.space else {
            return Ok((Vec::new(), false));
        };
        let kept = ids.lock().unwrap().clone();
        match kept.is_empty() {
            true => Ok((self.find_folders()?, false)),
            false => Ok((kept, true)),
        }
    }

    /// Looks the app's folders up and keeps them. There can be two: two
    /// devices that made the folder at once. Writes go to the oldest, and
    /// lookups cover them all, so a file written into another is still found.
    fn find_folders(&self) -> Result<Vec<String>, StoreError> {
        let Space::Folder { name, ids } = &self.space else {
            return Ok(Vec::new());
        };
        let q = format!("name = {} and mimeType = '{FOLDER_TYPE}' and trashed = false", quoted(name));
        let found = file_ids(&self.search(&q, "files(id)", 10, None)?);
        *ids.lock().unwrap() = found.clone();
        Ok(found)
    }

    /// `q` narrowed to the store's files: in the hidden folder, or in the
    /// app's folders and not a folder themselves; `None` when the app has no
    /// folder yet.
    fn within(&self, folders: &[String], q: &str) -> Option<String> {
        match self.space {
            Space::AppData => Some(q.to_string()),
            Space::Folder { .. } if folders.is_empty() => None,
            Space::Folder { .. } => {
                let parents: Vec<String> = folders.iter().map(|id| format!("{} in parents", quoted(id))).collect();
                Some(format!("{q} and mimeType != '{FOLDER_TYPE}' and ({})", parents.join(" or ")))
            }
        }
    }

    /// A file's id by its name, if there is one. Drive allows two files with
    /// one name (two devices creating it at once); every device then picks the
    /// oldest, so they all keep reading and writing the same one.
    fn find_file(&self, name: &str) -> Result<Option<String>, StoreError> {
        Ok(self.find_files(name, 1)?.into_iter().next())
    }

    /// The ids of the files with this name, oldest first, at most `limit`.
    fn find_files(&self, name: &str, limit: u32) -> Result<Vec<String>, StoreError> {
        let (folders, kept) = self.folders()?;
        let found = self.files_named(&folders, name, limit)?;
        if !found.is_empty() || !kept {
            return Ok(found);
        }
        // The folders found before may have changed since (one trashed,
        // another device's made), so a miss looks them up again.
        let fresh = self.find_folders()?;
        match fresh == folders {
            true => Ok(found),
            false => self.files_named(&fresh, name, limit),
        }
    }

    fn files_named(&self, folders: &[String], name: &str, limit: u32) -> Result<Vec<String>, StoreError> {
        match self.within(folders, &name_query(name)) {
            Some(q) => Ok(file_ids(&self.search(&q, "files(id)", limit, None)?)),
            None => Ok(Vec::new()),
        }
    }

    /// The folder a new file goes into: the hidden one, or the oldest of the
    /// app's folders, made at the top of the Drive when there is none.
    fn parent(&self) -> Result<String, StoreError> {
        let Space::Folder { name, ids } = &self.space else {
            return Ok("appDataFolder".to_string());
        };
        if let Some(oldest) = self.folders()?.0.into_iter().next() {
            return Ok(oldest);
        }
        let metadata = serde_json::json!({ "name": name, "mimeType": FOLDER_TYPE });
        let reply = self.login.send("POST", &format!("{}?fields=id", self.files_url()), Some("application/json"), metadata.to_string().as_bytes())?;
        let reply = self.login.expect(reply, &[200], "Google Drive folder")?;
        let made = cloud::json(&reply.body, "Google Drive folder")?["id"].as_str().map(str::to_string);
        let made = made.ok_or_else(|| StoreError::data("Google Drive made a folder without an id"))?;
        // Another device may have made one at the same moment: the oldest is
        // everyone's, and the one made here, still empty, goes. A search that
        // does not show the new folder yet keeps it.
        match self.find_folders()?.into_iter().next() {
            Some(oldest) if oldest != made => {
                let _ = self.login.send("DELETE", &format!("{}/{made}", self.files_url()), None, &[]);
                Ok(oldest)
            }
            Some(oldest) => Ok(oldest),
            None => {
                *ids.lock().unwrap() = vec![made.clone()];
                Ok(made)
            }
        }
    }
}

/// A string in the Drive query language: quotes and backslashes escaped.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The Drive search for one file name.
fn name_query(name: &str) -> String {
    format!("name = {} and trashed = false", quoted(name))
}

/// The ids in a search's answer.
fn file_ids(page: &serde_json::Value) -> Vec<String> {
    page["files"].as_array().into_iter().flatten().filter_map(|file| file["id"].as_str()).map(str::to_string).collect()
}

/// The multipart body for creating or replacing a file: its metadata (the
/// folder on create, nothing on update) and its content.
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

    /// The files of the hidden folder or of the app's folders, which are
    /// looked up again first.
    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        cloud::root_only(dir, LABEL)?;
        let folders = self.find_folders()?;
        let Some(q) = self.within(&folders, "trashed = false") else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let page = self.search(&q, "nextPageToken,files(name,size)", 1000, page_token.as_deref())?;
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
        let url = format!("{}/{id}?alt=media", self.files_url());
        let reply = self.login.settle(http::send_file("GET", &url, &[("Authorization", bearer.expose())], &[]))?;
        let reply = self.login.expect(reply, &[200], "Google Drive download")?;
        let revision = Revision::of_content(&reply.body);
        Ok((reply.body, revision))
    }

    /// Creates the file in the folder the first time, replaces it afterwards.
    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        cloud::unconditional(&when, LABEL)?;
        let file_id = self.find_file(path)?;
        let metadata = match file_id {
            Some(_) => serde_json::json!({}),
            None => serde_json::json!({ "name": path, "parents": [self.parent()?] }),
        };
        // JSON files say so; the rest is opaque.
        let content_type = if path.ends_with(".json") { "application/json" } else { "application/octet-stream" };
        let (content_type, body) = multipart_body(&metadata, data, content_type);
        let reply = match &file_id {
            Some(id) => self.login.send("PATCH", &format!("{}/{id}?uploadType=multipart", self.uploads_url()), Some(&content_type), &body),
            None => self.login.send("POST", &format!("{}?uploadType=multipart", self.uploads_url()), Some(&content_type), &body),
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
            let reply = self.login.send("DELETE", &format!("{}/{id}", self.files_url()), None, &[])?;
            if !matches!(reply.status, 200 | 204 | 404) {
                return self.login.settle(Err(http::from_reply("Google Drive delete", &reply)));
            }
        }
        Ok(())
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        let reply = self.get_url(&format!("{}/drive/v3/about?fields=storageQuota", self.api))?;
        let reply = self.login.expect(reply, &[200], "Google Drive space")?;
        let about = cloud::json(&reply.body, "Google Drive space")?;
        // Drive sends the numbers as strings; an account without a limit has none.
        let number = |key: &str| about["storageQuota"][key].as_str().and_then(|n| n.parse().ok());
        Ok(number("usage").zip(number("limit")).map(|(used, total)| Quota { used, total }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::tests::{setup, MemPlatform};
    use crate::error::Kind;
    use crate::http::tests::serve_requests;

    #[test]
    fn the_authorize_address_asks_for_the_app_folder_and_offline_access() {
        let url = provider(setup("client"), APP_DATA_SCOPE).auth_url("challenge", "state");
        assert!(url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
        assert!(url.contains("client_id=client"));
        assert!(url.contains("scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fdrive.appdata"));
        assert!(url.contains("access_type=offline") && url.contains("prompt=consent"));
    }

    #[test]
    fn a_folder_of_the_apps_own_asks_only_for_the_files_the_app_made() {
        let drive = GoogleDrive::in_folder(Arc::new(MemPlatform::default()), setup("client"), "Notes");
        let url = drive.login.begin().unwrap().url;
        assert!(url.contains("scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fdrive.file"), "{url}");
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

    /// One request as the fake Drive saw it: the method, the path, the decoded
    /// query and the body.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        q: String,
        body: String,
    }

    /// A Drive in the app's folder "Notes" whose API is a local server:
    /// `answer` gives each request's status and body, and every request is
    /// kept.
    fn fake_drive(answer: impl Fn(&Seen) -> (u16, String) + Send + 'static) -> (GoogleDrive, Arc<Mutex<Vec<Seen>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let kept = log.clone();
        let server = serve_requests(move |line, body| {
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let target = url::Url::parse(&format!("http://drive{}", parts.next().unwrap_or_default())).unwrap();
            let q = target.query_pairs().find(|(k, _)| k == "q").map(|(_, v)| v.into_owned()).unwrap_or_default();
            let seen = Seen { method, path: target.path().to_string(), q, body: String::from_utf8_lossy(body).into_owned() };
            let (status, reply) = answer(&seen);
            kept.lock().unwrap().push(seen);
            format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{reply}", reply.len())
        });
        let mut drive = GoogleDrive::in_folder(Arc::new(MemPlatform::default()), setup("client"), "Notes");
        drive.api = server;
        drive.login.assume("token");
        (drive, log)
    }

    fn is_folder_search(seen: &Seen) -> bool {
        seen.q.contains(FOLDER_TYPE) && seen.q.starts_with("name = 'Notes'")
    }

    fn files(ids: &[&str]) -> (u16, String) {
        let files: Vec<_> = ids.iter().map(|id| serde_json::json!({ "id": id, "name": "db.kdbx", "size": "3" })).collect();
        (200, serde_json::json!({ "files": files }).to_string())
    }

    #[test]
    fn without_its_folder_the_store_is_empty_and_a_read_makes_none() {
        let (drive, log) = fake_drive(|seen| match is_folder_search(seen) {
            true => files(&[]),
            false => (500, "unexpected".into()),
        });
        assert!(drive.list("").unwrap().is_empty());
        assert_eq!(drive.get("db.kdbx").unwrap_err().kind, Kind::NotFound);
        drive.delete("db.kdbx", Precondition::None).unwrap();
        let log = log.lock().unwrap();
        assert!(log.iter().all(|seen| seen.method == "GET" && is_folder_search(seen)), "{log:?}");
    }

    #[test]
    fn the_first_write_makes_the_folder_and_writes_into_the_oldest() {
        let made = Arc::new(Mutex::new(false));
        let (drive, log) = fake_drive(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            // Another device made its folder at the same moment, a little earlier.
            ("GET", _) if is_folder_search(seen) => match *made.lock().unwrap() {
                true => files(&["older", "mine"]),
                false => files(&[]),
            },
            ("POST", "/drive/v3/files") => {
                *made.lock().unwrap() = true;
                (200, r#"{"id":"mine"}"#.into())
            }
            ("POST", "/upload/drive/v3/files") => (200, r#"{"id":"file"}"#.into()),
            ("DELETE", "/drive/v3/files/mine") => (204, String::new()),
            _ => (500, "unexpected".into()),
        });
        drive.put("db.kdbx", b"abc", Precondition::None).unwrap();
        let log = log.lock().unwrap();
        assert!(log.iter().any(|seen| seen.method == "DELETE" && seen.path == "/drive/v3/files/mine"), "the empty folder made here goes");
        let folder = log.iter().find(|seen| seen.path == "/drive/v3/files" && seen.method == "POST").unwrap();
        assert!(folder.body.contains(r#""name":"Notes""#) && folder.body.contains(FOLDER_TYPE), "{}", folder.body);
        let upload = log.iter().find(|seen| seen.path == "/upload/drive/v3/files").unwrap();
        assert!(upload.body.contains(r#""parents":["older"]"#), "{}", upload.body);
    }

    #[test]
    fn lookups_cover_every_folder_and_a_miss_looks_the_folders_up_again() {
        let searches = Arc::new(Mutex::new(0));
        let (drive, log) = fake_drive(move |seen| match seen.method.as_str() {
            "GET" if is_folder_search(seen) => {
                let mut searches = searches.lock().unwrap();
                *searches += 1;
                // A second folder shows up after the first search.
                match *searches {
                    1 => files(&["a"]),
                    _ => files(&["a", "b"]),
                }
            }
            "GET" if seen.path.ends_with("/file") => (200, "abc".into()),
            "GET" if seen.q.contains("'b' in parents") => files(&["file"]),
            "GET" => files(&[]),
            _ => (500, "unexpected".into()),
        });
        // A listing looks the folders up and keeps them.
        assert!(drive.list("").unwrap().is_empty());
        let (bytes, _) = drive.get("db.kdbx").unwrap();
        assert_eq!(bytes, b"abc");
        let log = log.lock().unwrap();
        let listing = &log[1];
        assert_eq!(listing.q, format!("trashed = false and mimeType != '{FOLDER_TYPE}' and ('a' in parents)"));
        let found = log.iter().find(|seen| seen.q.contains("'b' in parents")).unwrap();
        assert!(found.q.ends_with("and ('a' in parents or 'b' in parents)"), "{}", found.q);
    }

    #[test]
    fn a_write_after_the_folder_was_trashed_goes_to_a_live_one() {
        let searches = Arc::new(Mutex::new(0));
        let (drive, log) = fake_drive(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", _) if is_folder_search(seen) => {
                let mut searches = searches.lock().unwrap();
                *searches += 1;
                // The person trashed "old" after it was found; another device made "new".
                match *searches {
                    1 => files(&["old"]),
                    _ => files(&["new"]),
                }
            }
            // Files in a trashed folder are trashed too: nothing is found in "old".
            ("GET", _) => files(&[]),
            ("POST", "/upload/drive/v3/files") => (200, r#"{"id":"file"}"#.into()),
            _ => (500, "unexpected".into()),
        });
        assert!(drive.list("").unwrap().is_empty());
        drive.put("db.kdbx", b"abc", Precondition::None).unwrap();
        let log = log.lock().unwrap();
        let upload = log.iter().find(|seen| seen.path == "/upload/drive/v3/files").unwrap();
        assert!(upload.body.contains(r#""parents":["new"]"#), "{}", upload.body);
        assert!(!log.iter().any(|seen| seen.method == "POST" && seen.path == "/drive/v3/files"), "no folder is made");
    }
}
