//! Google Drive, through the Drive v3 API: the files of the app's hidden Drive
//! folder (`appDataFolder`, scope `drive.appdata`), as they were before
//! SyncKit, or of a visible folder of the app's own (scope `drive.file`), where
//! other programs the person opens the files with can read and write them too.
//! Its revisions are Drive's `headRevisionId`s. Drive has no conditional
//! writes, so a condition is checked right before the write.

use crate::cloud::{self, Cloud, CloudSetup, Login};
use crate::error::{Kind, StoreError};
use crate::http;
use crate::oauth::{self, Provider};
use crate::platform::Platform;
use crate::store::{self, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const LABEL: &str = "Google Drive";
const API: &str = "https://www.googleapis.com";
/// The app's hidden folder, and nothing else.
const APP_DATA_SCOPE: &str = "https://www.googleapis.com/auth/drive.appdata";
/// Only the files and folders the app made.
const APP_FILES_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const FOLDER_TYPE: &str = "application/vnd.google-apps.folder";
/// The most files or folders of one name asked for in a page.
const NAME_PAGE: usize = 100;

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

impl Space {
    /// The scope the login asks for.
    fn scope(&self) -> &'static str {
        match self {
            Space::AppData => APP_DATA_SCOPE,
            Space::Folder { .. } => APP_FILES_SCOPE,
        }
    }

    /// Where Drive searches.
    fn spaces(&self) -> &'static str {
        match self {
            Space::AppData => "appDataFolder",
            Space::Folder { .. } => "drive",
        }
    }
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
        GoogleDrive { login: Login::new(provider(setup.clone(), space.scope()), platform, setup), space, api: API.to_string() }
    }

    fn files_url(&self) -> String {
        format!("{}/drive/v3/files", self.api)
    }

    fn file_url(&self, id: &str) -> String {
        format!("{}/{id}", self.files_url())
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
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("spaces", self.space.spaces())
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

    /// What a search for `q` finds, oldest first, up to `limit`: `fields` of
    /// each. Drive may fill a page only in part, or not at all, so the pages
    /// are followed.
    fn search_up_to(&self, q: &str, fields: &str, limit: usize) -> Result<Vec<serde_json::Value>, StoreError> {
        let fields = format!("nextPageToken,files({fields})");
        let mut found = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut page = self.search(q, &fields, limit.min(NAME_PAGE) as u32, page_token.as_deref())?;
            if let Some(files) = page["files"].as_array_mut() {
                found.append(files);
            }
            match page["nextPageToken"].as_str() {
                Some(token) if found.len() < limit => page_token = Some(token.to_string()),
                _ => return Ok(found),
            }
        }
    }

    /// The app's folders found before, oldest first; none for the hidden
    /// folder, or before they were found.
    fn kept(&self) -> Vec<String> {
        match &self.space {
            Space::AppData => Vec::new(),
            Space::Folder { ids, .. } => ids.lock().unwrap().clone(),
        }
    }

    /// Looks the app's folders up and keeps them. There can be two: two
    /// devices that made the folder at once. Writes go to the oldest, and
    /// lookups cover them all, so a file written into another is still found.
    fn find_folders(&self) -> Result<Vec<String>, StoreError> {
        let found = self.search_folders()?;
        self.keep(&found);
        Ok(found)
    }

    /// The app's folders as Drive's search shows them now, oldest first.
    fn search_folders(&self) -> Result<Vec<String>, StoreError> {
        let Space::Folder { name, .. } = &self.space else {
            return Ok(Vec::new());
        };
        let q = format!("name = {} and mimeType = '{FOLDER_TYPE}' and trashed = false", quoted(name));
        let found = self.search_up_to(&q, "id", 10)?;
        Ok(found.iter().filter_map(|folder| folder["id"].as_str()).map(str::to_string).collect())
    }

    /// Keeps the app's folders for the next lookups.
    fn keep(&self, folders: &[String]) {
        if let Space::Folder { ids, .. } = &self.space {
            *ids.lock().unwrap() = folders.to_vec();
        }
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

    /// A file by its name, if there is one. Drive allows two files with one
    /// name (two devices creating it at once); every device then picks the
    /// oldest, so they all keep reading and writing the same one.
    fn find_file(&self, name: &str) -> Result<Option<DriveFile>, StoreError> {
        let oldest = |folders: &[String]| Ok(self.files_named(folders, name, 1)?.into_iter().next());
        let kept = self.kept();
        if kept.is_empty() {
            return oldest(&self.find_folders()?);
        }
        if let Some(file) = oldest(&kept)? {
            return Ok(Some(file));
        }
        // The folders found before may have changed since (one trashed,
        // another device's made), so a miss looks them up again.
        let fresh = self.find_folders()?;
        match fresh == kept {
            true => Ok(None),
            false => oldest(&fresh),
        }
    }

    /// The files with this name, oldest first, up to `limit`. The folders are
    /// looked up again first: another file with the name may be in one that
    /// appeared since. The ones kept before stay, as a search that lags may
    /// not show them yet; in a trashed one nothing is found.
    fn find_files(&self, name: &str, limit: usize) -> Result<Vec<DriveFile>, StoreError> {
        let mut folders = self.search_folders()?;
        for kept in self.kept() {
            if !folders.contains(&kept) {
                folders.push(kept);
            }
        }
        self.keep(&folders);
        self.files_named(&folders, name, limit)
    }

    /// The files with this name in these folders, oldest first, up to `limit`.
    fn files_named(&self, folders: &[String], name: &str, limit: usize) -> Result<Vec<DriveFile>, StoreError> {
        let Some(q) = self.within(folders, &name_query(name)) else {
            return Ok(Vec::new());
        };
        Ok(self.search_up_to(&q, "id,headRevisionId,modifiedTime", limit)?.iter().filter_map(DriveFile::from_metadata).collect())
    }

    /// A file's revision now, by its id; `None` when it is gone or trashed.
    fn head(&self, id: &str) -> Result<Option<Revision>, StoreError> {
        let reply = self.get_url(&format!("{}?fields=headRevisionId,trashed", self.file_url(id)))?;
        if reply.status == 404 {
            return Ok(None);
        }
        let reply = self.login.expect(reply, &[200], "Google Drive file")?;
        let file = cloud::json(&reply.body, "Google Drive file")?;
        match file["trashed"] == true {
            true => Ok(None),
            false => revision_of(&file).map(Some),
        }
    }

    /// Whether the file is at the revision `tag` now, read by its id.
    fn at(&self, id: &str, tag: &str) -> Result<bool, StoreError> {
        Ok(cloud::is_at(self.head(id)?, tag))
    }

    /// A file's bytes, by its id, when it is at the revision `before` still
    /// after the download, which does not say which revision it sent; `None`
    /// when it moved.
    fn download(&self, id: &str, before: Revision) -> Result<Option<(Vec<u8>, Revision)>, StoreError> {
        let url = format!("{}?alt=media", self.file_url(id));
        let reply = self.login.authorized(|bearer| http::send_file("GET", &url, &[("Authorization", bearer)], &[]))?;
        let reply = self.login.expect(reply, &[200], "Google Drive download")?;
        Ok((self.head(id)?.as_ref() == Some(&before)).then_some((reply.body, before)))
    }

    /// Deletes a file by its id; one already gone is no failure.
    fn delete_id(&self, id: &str) -> Result<(), StoreError> {
        let reply = self.login.send("DELETE", &self.file_url(id), None, &[])?;
        match reply.status {
            200 | 204 | 404 => Ok(()),
            _ => self.login.settle(Err(http::from_reply("Google Drive delete", &reply))),
        }
    }

    /// The folder a new file goes into: the hidden one, or the oldest of the
    /// app's folders, made at the top of the Drive when there is none. Called
    /// right after a lookup by name, which looked the folders up as needed.
    fn parent(&self) -> Result<String, StoreError> {
        let Space::Folder { name, .. } = &self.space else {
            return Ok("appDataFolder".to_string());
        };
        if let Some(oldest) = self.kept().into_iter().next() {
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
                let _ = self.delete_id(&made);
                Ok(oldest)
            }
            Some(oldest) => Ok(oldest),
            None => {
                self.keep(std::slice::from_ref(&made));
                Ok(made)
            }
        }
    }
}

/// A file found by its name: its id, and its revision and the time it was last
/// modified, if Drive named them.
struct DriveFile {
    id: String,
    head: Option<Revision>,
    modified: Option<SystemTime>,
}

impl DriveFile {
    /// The file a search's answer describes; `None` without an id.
    fn from_metadata(file: &serde_json::Value) -> Option<DriveFile> {
        Some(DriveFile { id: file["id"].as_str()?.to_string(), head: revision_of(file).ok(), modified: cloud::time_in(file, "modifiedTime") })
    }
}

/// The revision in a file's metadata: its `headRevisionId`, which moves with
/// the content only (`version` moves with metadata and sharing too).
fn revision_of(file: &serde_json::Value) -> Result<Revision, StoreError> {
    cloud::revision_in(file, "headRevisionId", LABEL)
}

/// A string in the Drive query language: quotes and backslashes escaped.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The Drive search for one file name.
fn name_query(name: &str) -> String {
    format!("name = {} and trashed = false", quoted(name))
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
        Caps { conditional: Conditional::CheckThenWrite, quota: true, needs_network: true }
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

    /// The revision is read before the download (with the lookup by name) and
    /// after it, and the download made again if it moved.
    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        cloud::steady(path, LABEL, || {
            let Some(file) = self.find_file(path)? else {
                return Err(StoreError::not_found(format!("Google Drive has no {path}")));
            };
            let before = file.head.ok_or_else(|| StoreError::data("Google Drive named no revision of the file"))?;
            self.download(&file.id, before)
        })
    }

    /// Creates the file in the folder the first time, replaces it afterwards.
    /// Drive keeps no condition itself: `IfMatch` reads the revision of the
    /// file found by name, by its id, right before the write (a search may
    /// lag), so a write by another device in that moment is not caught
    /// (Drive keeps the revision it replaced in the file's history).
    /// `IfAbsent` creates, then looks again: an older file with the name won
    /// the race, and the one made here goes.
    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        let tag = match &when {
            Precondition::IfMatch(revision) => Some(cloud::tag(revision, LABEL)?),
            _ => None,
        };
        let file = self.find_file(path)?;
        let holds = match (&when, &file) {
            (Precondition::None, _) => true,
            (Precondition::IfAbsent, file) => file.is_none(),
            (Precondition::IfMatch(_), Some(file)) => tag.map_or(Ok(false), |tag| self.at(&file.id, tag))?,
            (Precondition::IfMatch(_), None) => false,
        };
        if !holds {
            return Err(cloud::changed(path, LABEL));
        }
        let metadata = match file {
            Some(_) => serde_json::json!({}),
            None => serde_json::json!({ "name": path, "parents": [self.parent()?] }),
        };
        // JSON files say so; the rest is opaque.
        let content_type = if path.ends_with(".json") { "application/json" } else { "application/octet-stream" };
        let (content_type, body) = multipart_body(&metadata, data, content_type);
        let reply = match &file {
            Some(file) => self.login.send("PATCH", &format!("{}/{}?uploadType=multipart&fields=id,headRevisionId", self.uploads_url(), file.id), Some(&content_type), &body),
            None => self.login.send("POST", &format!("{}?uploadType=multipart&fields=id,headRevisionId", self.uploads_url()), Some(&content_type), &body),
        }?;
        let reply = self.login.expect(reply, &[200], "Google Drive upload")?;
        let written = cloud::json(&reply.body, "Google Drive upload")?;
        let revision = revision_of(&written)?;
        if when == Precondition::IfAbsent {
            let made = written["id"].as_str().ok_or_else(|| StoreError::data("Google Drive named no id of the file it made"))?;
            if self.find_file(path)?.is_some_and(|oldest| oldest.id != made) {
                let _ = self.delete_id(made);
                return Err(cloud::changed(path, LABEL));
            }
        }
        Ok(revision)
    }

    /// Several files may share a name (see `find_file`). Without a condition
    /// every one goes, each looked up once (a listing that lags must not
    /// loop), the youngest first: cut short, the oldest is still the file.
    /// `IfMatch` checks the revision as `put` does, and names one version
    /// only, so with several files it deletes none: Drive's delete is for
    /// good, and the caller has not seen the others.
    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        let Some(tag) = cloud::delete_tag(&when, LABEL)? else {
            let files = self.find_files(path, store::MAX_LISTING)?;
            return files.iter().rev().try_for_each(|file| self.delete_id(&file.id));
        };
        match self.find_files(path, 2)?.as_slice() {
            [only] if self.at(&only.id, tag)? => self.delete_id(&only.id),
            _ => Err(cloud::changed(path, LABEL)),
        }
    }

    /// The revision the lookup by name names, without reading the file.
    fn revision(&self, path: &str) -> Result<Option<Revision>, StoreError> {
        Ok(self.find_file(path)?.and_then(|file| file.head))
    }

    /// The `modifiedTime` the lookup by name names: of the same file `get` reads.
    fn modified(&self, path: &str) -> Result<Option<SystemTime>, StoreError> {
        Ok(self.find_file(path)?.and_then(|file| file.modified))
    }

    fn several(&self, path: &str) -> Result<bool, StoreError> {
        Ok(self.find_files(path, 2)?.len() > 1)
    }

    /// Every file of the name, the oldest first; one deleted meanwhile is left out.
    fn copies(&self, path: &str) -> Result<Vec<Vec<u8>>, StoreError> {
        let mut copies = Vec::new();
        for file in self.find_files(path, store::MAX_LISTING)? {
            let read = cloud::steady(path, LABEL, || match self.head(&file.id)? {
                Some(before) => self.download(&file.id, before),
                None => Err(StoreError::not_found(format!("A file named {path} is gone from Google Drive"))),
            });
            match read {
                Ok((bytes, _)) => copies.push(bytes),
                Err(e) if e.kind == Kind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(copies)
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
    use crate::http::tests::serve_requests;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
    /// search, fields and page token, and the body.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        q: String,
        fields: String,
        page: String,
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
            let param = |name: &str| target.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned()).unwrap_or_default();
            let (q, fields, page) = (param("q"), param("fields"), param("pageToken"));
            let seen = Seen { method, path: target.path().to_string(), q, fields, page, body: String::from_utf8_lossy(body).into_owned() };
            let (status, reply) = answer(&seen);
            kept.lock().unwrap().push(seen);
            crate::http::tests::respond(status, "", &reply)
        });
        let mut drive = GoogleDrive::in_folder(Arc::new(MemPlatform::default()), setup("client"), "Notes");
        drive.api = server;
        drive.login.assume("token");
        (drive, log)
    }

    fn is_folder_search(seen: &Seen) -> bool {
        seen.q.contains(FOLDER_TYPE) && seen.q.starts_with("name = 'Notes'")
    }

    fn is_folder_create(seen: &Seen) -> bool {
        seen.method == "POST" && seen.path == "/drive/v3/files"
    }

    /// The answers to the folder searches: `first` once, `later` after that.
    fn folders_then(first: &'static [&'static str], later: &'static [&'static str]) -> impl Fn() -> (u16, String) {
        let searches = AtomicUsize::new(0);
        move || match searches.fetch_add(1, Ordering::SeqCst) {
            0 => files(first),
            _ => files(later),
        }
    }

    fn files(ids: &[&str]) -> (u16, String) {
        let files: Vec<_> = ids.iter().map(|id| serde_json::json!({ "id": id, "name": "db.kdbx", "size": "3", "headRevisionId": format!("r-{id}") })).collect();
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
        // Another device made its folder at the same moment, a little earlier.
        let folders = folders_then(&[], &["older", "mine"]);
        let (drive, log) = fake_drive(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", _) if is_folder_search(seen) => folders(),
            _ if is_folder_create(seen) => (200, r#"{"id":"mine"}"#.into()),
            ("POST", "/upload/drive/v3/files") => (200, r#"{"id":"file","headRevisionId":"r1"}"#.into()),
            ("DELETE", "/drive/v3/files/mine") => (204, String::new()),
            _ => (500, "unexpected".into()),
        });
        drive.put("db.kdbx", b"abc", Precondition::None).unwrap();
        let log = log.lock().unwrap();
        assert!(log.iter().any(|seen| seen.method == "DELETE" && seen.path == "/drive/v3/files/mine"), "the empty folder made here goes");
        let folder = log.iter().find(|seen| is_folder_create(seen)).unwrap();
        assert!(folder.body.contains(r#""name":"Notes""#) && folder.body.contains(FOLDER_TYPE), "{}", folder.body);
        let upload = log.iter().find(|seen| seen.path == "/upload/drive/v3/files").unwrap();
        assert!(upload.body.contains(r#""parents":["older"]"#), "{}", upload.body);
    }

    #[test]
    fn lookups_cover_every_folder_and_a_miss_looks_the_folders_up_again() {
        // A second folder shows up after the first search.
        let folders = folders_then(&["a"], &["a", "b"]);
        let (drive, log) = fake_drive(move |seen| match seen.method.as_str() {
            "GET" if is_folder_search(seen) => folders(),
            "GET" if seen.path.ends_with("/file") && seen.fields.contains("headRevisionId") => (200, r#"{"headRevisionId":"r-file"}"#.into()),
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
        // The person trashed "old" after it was found; another device made "new".
        let folders = folders_then(&["old"], &["new"]);
        let (drive, log) = fake_drive(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", _) if is_folder_search(seen) => folders(),
            // Files in a trashed folder are trashed too: nothing is found in "old".
            ("GET", _) => files(&[]),
            ("POST", "/upload/drive/v3/files") => (200, r#"{"id":"file","headRevisionId":"r1"}"#.into()),
            _ => (500, "unexpected".into()),
        });
        assert!(drive.list("").unwrap().is_empty());
        drive.put("db.kdbx", b"abc", Precondition::None).unwrap();
        let log = log.lock().unwrap();
        let upload = log.iter().find(|seen| seen.path == "/upload/drive/v3/files").unwrap();
        assert!(upload.body.contains(r#""parents":["new"]"#), "{}", upload.body);
        assert!(!log.iter().any(is_folder_create), "no folder is made");
    }

    /// A Drive whose one folder "n" holds files named by `found` (the answer
    /// to each search by name, in turn), and whose file "f" is at `heads`
    /// revisions in turn.
    fn drive_with(found: Vec<&'static [&'static str]>, heads: Vec<&'static str>) -> (GoogleDrive, Arc<Mutex<Vec<Seen>>>) {
        let (searches, looks) = (AtomicUsize::new(0), AtomicUsize::new(0));
        fake_drive(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", _) if is_folder_search(seen) => files(&["n"]),
            ("GET", "/drive/v3/files") => files(found[searches.fetch_add(1, Ordering::SeqCst).min(found.len() - 1)]),
            ("GET", "/drive/v3/files/f") if seen.fields.contains("headRevisionId") => {
                (200, format!(r#"{{"headRevisionId":"{}"}}"#, heads[looks.fetch_add(1, Ordering::SeqCst).min(heads.len() - 1)]))
            }
            ("GET", "/drive/v3/files/f") => (200, "abc".into()),
            ("PATCH" | "POST", path) if path.starts_with("/upload") => (200, r#"{"id":"mine","headRevisionId":"r9"}"#.into()),
            ("DELETE", _) => (204, String::new()),
            _ => (500, "unexpected".into()),
        })
    }

    #[test]
    fn a_download_is_the_revision_read_around_it() {
        // Another device writes while the first download runs.
        let (drive, _) = drive_with(vec![&["f"]], vec!["r-other", "r-f"]);
        let (bytes, revision) = drive.get("db.kdbx").unwrap();
        assert_eq!((bytes, revision), (b"abc".to_vec(), Revision::Strong("r-f".into())));
        assert_eq!(drive.revision("db.kdbx").unwrap(), Some(Revision::Strong("r-f".into())));
    }

    #[test]
    fn a_files_time_is_the_one_of_the_file_read() {
        let (drive, log) = fake_drive(|seen| match seen.q.contains("name = 'db.kdbx'") {
            _ if is_folder_search(seen) => files(&["n"]),
            true => (200, r#"{"files": [{"id": "older", "modifiedTime": "2020-09-13T12:26:40.123Z"}, {"id": "younger", "modifiedTime": "2021-01-01T00:00:00Z"}]}"#.into()),
            false if seen.q.contains("name = 'garbled'") => (200, r#"{"files": [{"id": "f", "modifiedTime": "yesterday"}]}"#.into()),
            false => files(&[]),
        });
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(1_600_000_000_123);
        assert_eq!(drive.modified("db.kdbx"), Ok(Some(time)));
        assert_eq!(drive.modified("garbled"), Ok(None));
        assert_eq!(drive.modified("missing"), Ok(None));
        assert!(log.lock().unwrap().iter().any(|seen| seen.fields.contains("modifiedTime")));
    }

    #[test]
    fn a_write_against_another_revision_is_changed_and_sends_nothing() {
        let (drive, log) = drive_with(vec![&["f"]], vec!["r-f"]);
        let stale = Precondition::IfMatch(Revision::Strong("r-old".into()));
        assert_eq!(drive.put("db.kdbx", b"x", stale.clone()).unwrap_err().kind, Kind::Changed);
        assert_eq!(drive.delete("db.kdbx", stale).unwrap_err().kind, Kind::Changed);
        assert_eq!(drive.put("db.kdbx", b"x", Precondition::IfAbsent).unwrap_err().kind, Kind::Changed);
        assert!(log.lock().unwrap().iter().all(|seen| seen.method == "GET"), "nothing is written");
        let current = Precondition::IfMatch(Revision::Strong("r-f".into()));
        assert_eq!(drive.put("db.kdbx", b"x", current).unwrap(), Revision::Strong("r9".into()));
        assert!(log.lock().unwrap().iter().any(|seen| seen.method == "PATCH" && seen.path == "/upload/drive/v3/files/f"));
    }

    /// The files deleted so far, in order.
    fn deleted(log: &Mutex<Vec<Seen>>) -> Vec<String> {
        let log = log.lock().unwrap();
        log.iter().filter(|seen| seen.method == "DELETE").map(|seen| seen.path.rsplit('/').next().unwrap().to_string()).collect()
    }

    #[test]
    fn a_delete_under_a_condition_deletes_none_of_several_files() {
        let current = || Precondition::IfMatch(Revision::Strong("r-f".into()));
        let (drive, log) = drive_with(vec![&["f", "younger"]], vec!["r-f"]);
        assert_eq!(drive.delete("db.kdbx", current()).unwrap_err().kind, Kind::Changed, "the oldest is at the revision, the other is unseen");
        assert!(deleted(&log).is_empty());
        let (drive, log) = drive_with(vec![&["f"]], vec!["r-f"]);
        drive.delete("db.kdbx", current()).unwrap();
        assert_eq!(deleted(&log), ["f"]);
        let (drive, _) = drive_with(vec![&[]], vec!["r-f"]);
        assert_eq!(drive.delete("db.kdbx", current()).unwrap_err().kind, Kind::Changed, "gone");
    }

    #[test]
    fn a_delete_without_a_condition_deletes_every_file_of_the_name() {
        let page = |ids: std::ops::Range<u32>, next: Option<&str>| {
            let files: Vec<_> = ids.map(|n| serde_json::json!({ "id": format!("f{n}") })).collect();
            (200, serde_json::json!({ "files": files, "nextPageToken": next }).to_string())
        };
        let (drive, log) = fake_drive(move |seen| match (seen.method.as_str(), seen.page.as_str()) {
            ("DELETE", _) => (204, String::new()),
            _ if is_folder_search(seen) => files(&["n"]),
            (_, "") => page(0..11, Some("p2")),
            // Drive may give an empty page before the last one.
            (_, "p2") => page(0..0, Some("p3")),
            _ => page(11..14, None),
        });
        drive.delete("db.kdbx", Precondition::None).unwrap();
        let youngest_first: Vec<String> = (0..14).rev().map(|n| format!("f{n}")).collect();
        assert_eq!(deleted(&log), youngest_first);
    }

    #[test]
    fn a_delete_sees_a_file_in_a_folder_that_appeared_since() {
        for when in [Precondition::None, Precondition::IfMatch(Revision::Strong("r-f".into()))] {
            let folders = folders_then(&["a"], &["a", "b"]);
            let (drive, log) = fake_drive(move |seen| match seen.method.as_str() {
                "DELETE" => (204, String::new()),
                _ if is_folder_search(seen) => folders(),
                _ if seen.q.contains("'b' in parents") => files(&["f", "in-b"]),
                _ => files(&["f"]),
            });
            drive.list("").unwrap();
            match when {
                Precondition::None => {
                    drive.delete("db.kdbx", when).unwrap();
                    assert_eq!(deleted(&log), ["in-b", "f"]);
                }
                _ => {
                    assert_eq!(drive.delete("db.kdbx", when).unwrap_err().kind, Kind::Changed);
                    assert!(deleted(&log).is_empty());
                }
            }
        }
    }

    #[test]
    fn a_folder_search_that_lags_hides_no_file_found_before() {
        // The folder made here is not in the search's answer for a while.
        let folders = folders_then(&["a"], &[]);
        let (drive, log) = fake_drive(move |seen| match seen.method.as_str() {
            "DELETE" => (204, String::new()),
            _ if is_folder_search(seen) => folders(),
            _ if seen.q.contains("'a' in parents") => files(&["f"]),
            _ => files(&[]),
        });
        drive.list("").unwrap();
        assert_eq!(drive.several("db.kdbx"), Ok(false));
        assert_eq!(drive.revision("db.kdbx"), Ok(Some(Revision::Strong("r-f".into()))), "the folder is still known");
        drive.delete("db.kdbx", Precondition::None).unwrap();
        assert_eq!(deleted(&log), ["f"]);
    }

    #[test]
    fn several_files_of_a_name_are_told_and_each_one_is_read() {
        // The other device made a folder of its own, with its file in it.
        let folders = folders_then(&["a"], &["a", "b"]);
        let (drive, log) = fake_drive(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            _ if is_folder_search(seen) => folders(),
            ("GET", "/drive/v3/files") if seen.q.contains("'b' in parents") => files(&["f", "gone", "younger"]),
            ("GET", "/drive/v3/files") => files(&["f"]),
            ("GET", "/drive/v3/files/gone") => (404, "{}".into()),
            ("GET", path) if seen.fields.contains("headRevisionId") => (200, format!(r#"{{"headRevisionId":"r-{path}"}}"#)),
            ("GET", "/drive/v3/files/f") => (200, "abc".into()),
            ("GET", "/drive/v3/files/younger") => (200, "xyz".into()),
            _ => (500, "unexpected".into()),
        });
        drive.list("").unwrap();
        assert_eq!(drive.several("db.kdbx"), Ok(true));
        assert_eq!(drive.copies("db.kdbx"), Ok(vec![b"abc".to_vec(), b"xyz".to_vec()]), "the oldest first");
        assert!(log.lock().unwrap().iter().all(|seen| seen.method == "GET"), "nothing is written");
        let (drive, _) = drive_with(vec![&["f"]], vec!["r-f"]);
        assert_eq!(drive.several("db.kdbx"), Ok(false));
        let (drive, _) = drive_with(vec![&[]], vec!["r-f"]);
        assert_eq!((drive.several("db.kdbx"), drive.copies("db.kdbx")), (Ok(false), Ok(Vec::new())));
    }

    #[test]
    fn a_create_that_lost_the_race_takes_its_file_back() {
        // No file at first; after the create, another device's older one shows.
        let (drive, log) = drive_with(vec![&[], &["older", "mine"]], vec!["r-f"]);
        assert_eq!(drive.put("db.kdbx", b"x", Precondition::IfAbsent).unwrap_err().kind, Kind::Changed);
        let log = log.lock().unwrap();
        assert!(log.iter().any(|seen| seen.method == "DELETE" && seen.path == "/drive/v3/files/mine"), "{log:?}");
        assert!(!log.iter().any(|seen| seen.method == "DELETE" && seen.path.ends_with("/older")));
    }
}
