//! OneDrive: the files of the app's own OneDrive folder (`Apps/<app>`, scope
//! `Files.ReadWrite.AppFolder`), through Microsoft Graph, for personal
//! accounts. Moved from Book Reader as it was.

use crate::cloud::{self, Cloud, CloudSetup, Login};
use crate::error::StoreError;
use crate::http;
use crate::oauth::Provider;
use crate::platform::Platform;
use crate::store::{self, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use std::sync::Arc;

const LABEL: &str = "OneDrive";

/// The app folder in Microsoft Graph.
const APP_ROOT: &str = "https://graph.microsoft.com/v1.0/me/drive/special/approot";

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
}

impl OneDrive {
    /// OneDrive with the app's client (a public client registered in
    /// Microsoft Entra) and credential keys.
    pub fn new(platform: Arc<dyn Platform>, setup: CloudSetup) -> Self {
        OneDrive { login: Login::new(provider(setup.clone()), platform, setup) }
    }

}

/// A file's name in the app folder. OneDrive refuses some characters that file
/// names may have (`"*:<>?|`); they become `_`, the same way every time, so a
/// file is always found under the name it was written as.
fn drive_name(name: &str) -> String {
    name.chars().map(|c| if "\"*:<>?|".contains(c) { '_' } else { c }).collect()
}

/// The Graph address of a file in the app folder, plus `rest` (":/content"
/// for its bytes, "" for its metadata). The name is one path segment.
fn item_url(name: &str, rest: &str) -> String {
    let mut url = url::Url::parse(&format!("{APP_ROOT}:")).expect("the app folder address is valid");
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
        Caps { conditional: Conditional::None, quota: true, needs_network: true }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        cloud::root_only(dir, LABEL)?;
        let mut entries = Vec::new();
        let mut url = format!("{APP_ROOT}/children?$select=name,file,size&$top=1000");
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
                Some(next) if http::origin_of(next) == http::origin_of(APP_ROOT) => url = next.to_string(),
                Some(_) => return Err(StoreError::data("OneDrive sent the listing on to another server")),
                None => return Ok(entries),
            }
        }
    }

    /// The bytes live on another server: the file's metadata names a
    /// short-lived address that needs no token.
    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        let reply = self.login.send("GET", &item_url(path, ""), None, &[])?;
        if reply.status == 404 {
            return Err(StoreError::not_found(format!("OneDrive has no {path}")));
        }
        let reply = self.login.expect(reply, &[200], "OneDrive download")?;
        let item = cloud::json(&reply.body, "OneDrive file")?;
        let address = item["@microsoft.graph.downloadUrl"].as_str().ok_or_else(|| StoreError::data("OneDrive gave no download address"))?;
        let reply = http::send_file("GET", address, &[], &[])?;
        if reply.status != 200 {
            return Err(http::from_reply("OneDrive download", &reply));
        }
        let revision = Revision::of_content(&reply.body);
        Ok((reply.body, revision))
    }

    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        cloud::unconditional(&when, LABEL)?;
        let url = item_url(path, ":/content?@microsoft.graph.conflictBehavior=replace");
        let reply = self.login.send("PUT", &url, Some("application/octet-stream"), data)?;
        match reply.status {
            200 | 201 => Ok(Revision::of_content(data)),
            _ => self.login.settle(Err(http::from_reply("OneDrive upload", &reply))),
        }
    }

    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        cloud::unconditional(&when, LABEL)?;
        let reply = self.login.send("DELETE", &item_url(path, ""), None, &[])?;
        match reply.status {
            200 | 204 | 404 => Ok(()),
            _ => self.login.settle(Err(http::from_reply("OneDrive delete", &reply))),
        }
    }

    /// The listing names no revision, so nothing is asked for.
    fn revision(&self, _path: &str) -> Result<Option<Revision>, StoreError> {
        Ok(None)
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        let reply = self.login.send("GET", "https://graph.microsoft.com/v1.0/me/drive?$select=quota", None, &[])?;
        let reply = self.login.expect(reply, &[200], "OneDrive space")?;
        let drive = cloud::json(&reply.body, "OneDrive space")?;
        Ok(drive["quota"]["used"].as_u64().zip(drive["quota"]["total"].as_u64()).map(|(used, total)| Quota { used, total }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::tests::setup;

    #[test]
    fn the_authorize_address_asks_personal_accounts_for_the_app_folder() {
        let url = provider(setup("client")).auth_url("challenge", "state");
        assert!(url.starts_with("https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize?"));
        assert!(url.contains("scope=Files.ReadWrite.AppFolder+offline_access"));
    }

    #[test]
    fn file_addresses_are_one_safe_segment_in_the_app_folder() {
        let root = "https://graph.microsoft.com/v1.0/me/drive/special/approot:";
        assert_eq!(item_url("positions-pc.json", ":/content"), format!("{root}/positions-pc.json:/content"));
        assert_eq!(item_url("book-fp-A b#1%.epub", ""), format!("{root}/book-fp-A%20b%231%25.epub"));
        // Characters OneDrive refuses map the same way every time.
        assert_eq!(item_url("book-fp-Why? \"Now\": a|b.fb2", ""), format!("{root}/book-fp-Why_%20_Now__%20a_b.fb2"));
    }
}
