//! OneDrive: the files of the app's own OneDrive folder (`Apps/<app>`, scope
//! `Files.ReadWrite.AppFolder`), through Microsoft Graph, for personal
//! accounts. Its revisions are the items' `eTag`s, and Graph keeps a write's
//! condition itself (`If-Match`).

use crate::cloud::{self, Cloud, CloudSetup, Login};
use crate::error::StoreError;
use crate::http;
use crate::oauth::Provider;
use crate::platform::Platform;
use crate::store::{self, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use serde_json::Value;
use std::sync::Arc;
use std::time::SystemTime;

const LABEL: &str = "OneDrive";

/// Microsoft Graph.
const GRAPH: &str = "https://graph.microsoft.com/v1.0";

/// The Microsoft identity platform for personal accounts. Every token request
/// names the scope, and every refresh hands out a new refresh token.
pub(crate) fn provider(setup: CloudSetup) -> Provider {
    Provider {
        label: LABEL,
        authorize_url: "https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize",
        token_url: "https://login.microsoftonline.com/consumers/oauth2/v2.0/token",
        scope: Some("Files.ReadWrite.AppFolder offline_access"),
        extra: &[],
        scope_on_token: true,
        client_id: setup.client_id,
        client_secret: setup.client_secret,
        redirect: setup.redirect,
    }
}

/// The app's OneDrive folder.
pub struct OneDrive {
    login: Login,
    /// Where Graph answers (a local server in tests).
    graph: String,
}

impl OneDrive {
    /// OneDrive with the app's client (a public client registered in
    /// Microsoft Entra) and credential keys.
    pub fn new(platform: Arc<dyn Platform>, setup: CloudSetup) -> Self {
        OneDrive { login: Login::new(provider(setup.clone()), platform, setup), graph: GRAPH.to_string() }
    }

    /// The app folder in Graph.
    fn app_root(&self) -> String {
        format!("{}/me/drive/special/approot", self.graph)
    }

    /// A file's metadata (only the fields `select` names, all if it is
    /// empty); `None` when there is no such file (a folder by that name is
    /// none either).
    fn item(&self, path: &str, select: &str) -> Result<Option<Value>, StoreError> {
        let reply = self.login.send("GET", &item_url(&self.app_root(), path, select), None, &[])?;
        if reply.status == 404 {
            return Ok(None);
        }
        let reply = self.login.expect(reply, &[200], "OneDrive file")?;
        let item = cloud::json(&reply.body, "OneDrive file")?;
        Ok(item.get("file").is_some().then_some(item))
    }

    /// The address of a file's bytes by its id, so a write reaches that
    /// file or none (a write by name would make a deleted file again).
    fn content_by_id(&self, item: &Value) -> Result<String, StoreError> {
        let id = item["id"].as_str().ok_or_else(|| StoreError::data("OneDrive named no id of the file"))?;
        let mut url = url::Url::parse(&format!("{}/me/drive/items", self.graph)).map_err(|e| StoreError::unsupported(e.to_string()))?;
        url.path_segments_mut().map_err(|_| StoreError::unsupported("Graph's address has no path"))?.push(id).push("content");
        Ok(url.to_string())
    }

    /// Whether the bytes may be fetched from `address`: over https, as Graph
    /// gives it (or from Graph's own address).
    fn safe_download(&self, address: &str) -> bool {
        address.starts_with("https://") || http::origin_of(address) == http::origin_of(&self.graph)
    }
}

/// The fields a file's revision needs.
const REVISION_FIELDS: &str = "?$select=id,eTag,file";

/// The revision in an item's metadata: its `eTag`.
fn etag_of(item: &Value) -> Result<Revision, StoreError> {
    cloud::revision_in(item, "eTag", LABEL)
}

/// A file's name in the app folder. OneDrive refuses some characters that file
/// names may have (`"*:<>?|`); they become `_`, the same way every time, so a
/// file is always found under the name it was written as.
fn drive_name(name: &str) -> String {
    name.chars().map(|c| if "\"*:<>?|".contains(c) { '_' } else { c }).collect()
}

/// The Graph address of a file in the app folder (`root`), plus `rest`
/// (":/content" for its bytes, "" for its metadata). The name is one path
/// segment.
fn item_url(root: &str, name: &str, rest: &str) -> String {
    let mut url = url::Url::parse(&format!("{root}:")).expect("the app folder address is valid");
    url.path_segments_mut().expect("an https address has a path").push(&drive_name(name));
    format!("{url}{rest}")
}

impl Cloud for OneDrive {
    fn login(&self) -> &Login {
        &self.login
    }
}

impl Store for OneDrive {
    fn id(&self) -> &'static str {
        "onedrive"
    }

    fn label(&self) -> &'static str {
        LABEL
    }

    fn caps(&self) -> Caps {
        Caps { conditional: Conditional::Atomic, quota: true, needs_network: true }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        cloud::root_only(dir, LABEL)?;
        let mut entries = Vec::new();
        let mut url = format!("{}/children?$select=name,file,size&$top=1000", self.app_root());
        loop {
            let reply = self.login.send("GET", &url, None, &[])?;
            // An app folder nothing was ever written to may not exist yet.
            if reply.status == 404 {
                return Ok(entries);
            }
            let reply = self.login.expect(reply, &[200], "OneDrive list")?;
            let page = cloud::json(&reply.body, "OneDrive list")?;
            for item in page["value"].as_array().into_iter().flatten().filter(|item| item.get("file").is_some()) {
                if let Some(name) = item["name"].as_str() {
                    entries.push(Entry { name: name.to_string(), revision: None, size: item["size"].as_u64().unwrap_or(0) });
                }
            }
            store::bounded(&entries, LABEL)?;
            // The rest of a long folder comes page by page, from Graph only:
            // the address comes from the answer, and the login goes with it.
            match page["@odata.nextLink"].as_str() {
                Some(next) if http::origin_of(next) == http::origin_of(&self.graph) => url = next.to_string(),
                Some(_) => return Err(StoreError::data("OneDrive sent the listing on to another server")),
                None => return Ok(entries),
            }
        }
    }

    /// The bytes live on another server: the file's metadata names a
    /// short-lived address that needs no token. The download does not say
    /// which revision it sent, so the revision is read before and after it,
    /// and the download made again if it moved.
    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        cloud::steady(path, LABEL, || {
            let Some(item) = self.item(path, "")? else {
                return Err(StoreError::not_found(format!("OneDrive has no {path}")));
            };
            let before = etag_of(&item)?;
            let address = item["@microsoft.graph.downloadUrl"].as_str().ok_or_else(|| StoreError::data("OneDrive gave no download address"))?;
            if !self.safe_download(address) {
                return Err(StoreError::data("OneDrive gave a download address that is not https"));
            }
            let reply = http::send_file("GET", address, &[], &[])?;
            if reply.status != 200 {
                return Err(http::from_reply("OneDrive download", &reply));
            }
            Ok((self.revision(path)?.as_ref() == Some(&before)).then_some((reply.body, before)))
        })
    }

    /// Graph keeps the condition itself: `IfMatch` goes as `If-Match` to the
    /// file found by name, by its id; `IfAbsent` as a create that fails on a
    /// file already there.
    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        let by_name = |behavior: &str| item_url(&self.app_root(), path, &format!(":/content?@microsoft.graph.conflictBehavior={behavior}"));
        let (url, tag) = match &when {
            Precondition::None => (by_name("replace"), None),
            Precondition::IfAbsent => (by_name("fail"), None),
            Precondition::IfMatch(revision) => {
                let tag = cloud::tag(revision, LABEL)?;
                let Some(item) = self.item(path, REVISION_FIELDS)? else {
                    return Err(cloud::changed(path, LABEL));
                };
                (self.content_by_id(&item)?, Some(tag))
            }
        };
        let mut headers = vec![("Content-Type", "application/octet-stream")];
        headers.extend(tag.map(|tag| ("If-Match", tag)));
        let reply = self.login.send_with("PUT", &url, &headers, data)?;
        match reply.status {
            200 | 201 => etag_of(&cloud::json(&reply.body, "OneDrive upload")?),
            409 if when == Precondition::IfAbsent => Err(cloud::changed(path, LABEL)),
            // A file gone since it was found lost to a delete; a 412 is a
            // newer revision.
            404 | 412 if tag.is_some() => Err(cloud::changed(path, LABEL)),
            _ => self.login.settle(Err(http::from_reply("OneDrive upload", &reply))),
        }
    }

    /// `IfMatch` deletes only that revision (`If-Match`).
    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        let tag = cloud::delete_tag(&when, LABEL)?;
        let if_match = tag.map(|tag| ("If-Match", tag));
        let reply = self.login.send_with("DELETE", &item_url(&self.app_root(), path, ""), if_match.as_slice(), &[])?;
        match reply.status {
            200 | 204 => Ok(()),
            404 if tag.is_none() => Ok(()),
            404 | 412 => Err(cloud::changed(path, LABEL)),
            _ => self.login.settle(Err(http::from_reply("OneDrive delete", &reply))),
        }
    }

    /// The item's `eTag`. It moves on metadata changes too; a write refused
    /// for that only costs class A a read, as it decides by content (`cTag`,
    /// which moves with the content only, is not taken by `If-Match`).
    fn revision(&self, path: &str) -> Result<Option<Revision>, StoreError> {
        self.item(path, REVISION_FIELDS)?.map(|item| etag_of(&item)).transpose()
    }

    /// The item's own `lastModifiedDateTime` (the one in `fileSystemInfo` is
    /// what a client says).
    fn modified(&self, path: &str) -> Result<Option<SystemTime>, StoreError> {
        let item = self.item(path, "?$select=id,lastModifiedDateTime,file")?;
        Ok(item.and_then(|item| cloud::time_in(&item, "lastModifiedDateTime")))
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        let reply = self.login.send("GET", &format!("{}/me/drive?$select=quota", self.graph), None, &[])?;
        let reply = self.login.expect(reply, &[200], "OneDrive space")?;
        let drive = cloud::json(&reply.body, "OneDrive space")?;
        Ok(drive["quota"]["used"].as_u64().zip(drive["quota"]["total"].as_u64()).map(|(used, total)| Quota { used, total }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::tests::setup;
    use crate::error::Kind;

    #[test]
    fn the_authorize_address_asks_personal_accounts_for_the_app_folder() {
        let url = provider(setup("client")).auth_url("challenge", "state");
        assert!(url.starts_with("https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize?"));
        assert!(url.contains("scope=Files.ReadWrite.AppFolder+offline_access"));
    }

    #[test]
    fn file_addresses_are_one_safe_segment_in_the_app_folder() {
        let app = "https://graph.microsoft.com/v1.0/me/drive/special/approot";
        let root = format!("{app}:");
        assert_eq!(item_url(app, "positions-pc.json", ":/content"), format!("{root}/positions-pc.json:/content"));
        assert_eq!(item_url(app, "book-fp-A b#1%.epub", ""), format!("{root}/book-fp-A%20b%231%25.epub"));
        // Characters OneDrive refuses map the same way every time.
        assert_eq!(item_url(app, "book-fp-Why? \"Now\": a|b.fb2", ""), format!("{root}/book-fp-Why_%20_Now__%20a_b.fb2"));
    }

    /// One request as the fake Graph saw it: the method, the address and the
    /// `If-Match` header.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        target: String,
        if_match: Option<String>,
    }

    /// A OneDrive whose Graph is a local server: `answer` gives each
    /// request's status and body (`{server}` in it becomes the server's own
    /// address), and every request is kept.
    fn fake_onedrive(answer: impl Fn(&Seen) -> (u16, String) + Send + 'static) -> (OneDrive, Arc<std::sync::Mutex<Vec<Seen>>>) {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = log.clone();
        let address = Arc::new(std::sync::OnceLock::<String>::new());
        let own = address.clone();
        let server = crate::http::tests::serve_requests_with_headers(move |line, headers, _| {
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let target = parts.next().unwrap_or_default().to_string();
            let if_match = headers.iter().find(|(name, _)| name == "if-match").map(|(_, value)| value.clone());
            let seen = Seen { method, target, if_match };
            let (status, reply) = answer(&seen);
            let reply = reply.replace("{server}", own.get().unwrap());
            kept.lock().unwrap().push(seen);
            crate::http::tests::respond(status, "", &reply)
        });
        address.set(server.clone()).unwrap();
        let mut onedrive = OneDrive::new(Arc::new(crate::cloud::tests::MemPlatform::default()), setup("client"));
        onedrive.graph = server;
        onedrive.login.assume("token");
        (onedrive, log)
    }

    #[test]
    fn a_download_is_the_revision_read_around_it() {
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let (onedrive, _) = fake_onedrive(move |seen| match seen.target.as_str() {
            "/bytes" => (200, "abc".into()),
            _ => {
                // Another device writes between the first look and the download.
                let etag = match reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => "e1",
                    _ => "e2",
                };
                (200, format!(r#"{{"file": {{}}, "eTag": "{etag}", "@microsoft.graph.downloadUrl": "{{server}}/bytes"}}"#))
            }
        });
        let (bytes, revision) = onedrive.get("db.bin").unwrap();
        assert_eq!((bytes, revision), (b"abc".to_vec(), Revision::Strong("e2".into())));
    }

    #[test]
    fn writes_carry_their_condition_and_a_lost_one_is_changed() {
        let (onedrive, log) = fake_onedrive(|seen| match (seen.target.contains("Behavior=fail"), seen.if_match.as_deref()) {
            (true, _) => (409, r#"{"error": {"code": "nameAlreadyExists"}}"#.into()),
            (_, Some("e1")) => (412, r#"{"error": {"code": "preconditionFailed"}}"#.into()),
            _ => (200, r#"{"id": "i1", "file": {}, "eTag": "e9"}"#.into()),
        });
        assert_eq!(onedrive.put("db.bin", b"x", Precondition::IfAbsent).unwrap_err().kind, Kind::Changed);
        assert_eq!(onedrive.put("db.bin", b"x", Precondition::IfMatch(Revision::Strong("e1".into()))).unwrap_err().kind, Kind::Changed);
        assert_eq!(onedrive.put("db.bin", b"x", Precondition::IfMatch(Revision::Strong("e8".into()))).unwrap(), Revision::Strong("e9".into()));
        assert_eq!(onedrive.delete("db.bin", Precondition::IfMatch(Revision::Strong("e1".into()))).unwrap_err().kind, Kind::Changed);
        assert_eq!(onedrive.put("db.bin", b"x", Precondition::IfMatch(Revision::of_content(b"x"))).unwrap_err().kind, Kind::Unsupported);
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 6, "a hash is refused before any request");
        // A write under `If-Match` goes to the file found, by its id.
        assert_eq!((log[4].if_match.as_deref(), log[4].target.as_str()), (Some("e8"), "/me/drive/items/i1/content"));
        assert_eq!(log[5].method, "DELETE");
    }

    #[test]
    fn a_files_time_is_onedrives_own() {
        let (onedrive, _) = fake_onedrive(|seen| match seen.target.split(['/', '?']).find(|part| part.ends_with(".bin")) {
            Some("db.bin") => (200, r#"{"file": {}, "fileSystemInfo": {"lastModifiedDateTime": "2001-01-01T00:00:00Z"}, "lastModifiedDateTime": "2020-09-13T12:26:40.5Z"}"#.into()),
            Some("garbled.bin") => (200, r#"{"file": {}, "lastModifiedDateTime": "yesterday"}"#.into()),
            Some("folder.bin") => (200, r#"{"folder": {}, "lastModifiedDateTime": "2020-09-13T12:26:40Z"}"#.into()),
            _ => (404, "{}".into()),
        });
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(1_600_000_000_500);
        assert_eq!(onedrive.modified("db.bin"), Ok(Some(time)));
        for none in ["garbled.bin", "folder.bin", "missing.bin"] {
            assert_eq!(onedrive.modified(none), Ok(None), "{none}");
        }
    }

    #[test]
    fn a_download_address_must_be_https() {
        let (onedrive, _) = fake_onedrive(|_| (200, r#"{"file": {}, "eTag": "e1", "@microsoft.graph.downloadUrl": "http://elsewhere.example/bytes"}"#.into()));
        assert_eq!(onedrive.get("db.bin").unwrap_err().kind, Kind::Data);
    }
}
