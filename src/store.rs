//! The store interface (spec §4.1): what every store can do, whatever it is
//! underneath. Paths are relative to the store's root, with `/` between parts.

use crate::error::{Kind, StoreError};
use std::time::SystemTime;

/// What a store says identifies a version of a file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Revision {
    /// A tag the store compares strongly: an ETag, Dropbox's `rev`, Drive's
    /// `headRevisionId`, OneDrive's `eTag`.
    Strong(String),
    /// An ETag marked `W/`: never written against as it is (spec §4.2).
    Weak(String),
    /// The SHA-256 of the content, hex: a folder has no tags.
    Hash(String),
}

impl Revision {
    /// The revision an ETag header names: weak when it starts with `W/`.
    pub fn from_etag(etag: &str) -> Revision {
        match etag.strip_prefix("W/") {
            Some(weak) => Revision::Weak(weak.to_string()),
            None => Revision::Strong(etag.to_string()),
        }
    }

    /// The revision of these bytes by their content.
    pub fn of_content(bytes: &[u8]) -> Revision {
        Revision::Hash(sha256_hex(bytes))
    }
}

/// The SHA-256 of bytes, as lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// When a write or a delete may go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Precondition {
    /// Always.
    None,
    /// Only while the file is still at this revision; else `Changed`.
    IfMatch(Revision),
    /// Only when there is no such file yet; else `Changed`.
    IfAbsent,
}

/// How a store enforces `IfMatch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conditional {
    /// The store refuses a write whose condition fails.
    Atomic,
    /// SyncKit reads the revision right before the write.
    CheckThenWrite,
    /// SyncKit compares the content's hash before the replace.
    ContentOnly,
    /// The store writes without conditions: `IfMatch` and `IfAbsent` are
    /// `Unsupported`, so it serves only per-device files (classes B, C, D).
    /// None of SyncKit's stores is like this; an app's own may be.
    None,
}

/// What a store can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub conditional: Conditional,
    /// Whether the store says how much space is used and left. For the app's
    /// screens, like `needs_network`: SyncKit reads only `conditional`.
    pub quota: bool,
    /// Whether the store needs the network (a local folder does not).
    pub needs_network: bool,
}

/// One file in a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The file's name inside the listed folder.
    pub name: String,
    /// Its revision, when the listing says (a folder's does not: that would
    /// mean reading every file).
    pub revision: Option<Revision>,
    pub size: u64,
}

/// How much of a store is used, and how much there is (bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quota {
    pub used: u64,
    pub total: u64,
}

/// A place files are kept: a WebDAV server, a folder, a cloud.
pub trait Store: Send + Sync {
    /// The store's id: "webdav", "folder", "dropbox", "gdrive", "onedrive".
    fn id(&self) -> &'static str;
    /// The store's name in messages ("WebDAV", "the folder").
    fn label(&self) -> &'static str;
    /// What the store can do.
    fn caps(&self) -> Caps;
    /// The files in a folder (`""` is the root); a folder that does not exist
    /// yet lists nothing.
    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError>;
    /// A file's bytes and revision; `NotFound` when there is no such file.
    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError>;
    /// Writes a file when `when` holds, making the folders it needs; returns
    /// the new revision.
    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError>;
    /// Deletes a file when `when` holds; a file that is not there is no failure
    /// unless `when` names a revision.
    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError>;
    /// How much space is used and how much there is, if the store says.
    fn quota(&self) -> Result<Option<Quota>, StoreError>;
    /// The revision of the file at `path` as the store names it now, without
    /// reading the file; `None` when the store cannot say, or there is no such
    /// file. By default the store cannot say, and the file is read.
    fn revision(&self, path: &str) -> Result<Option<Revision>, StoreError> {
        let _ = path;
        Ok(None)
    }
    /// When the file at `path` was last modified, as the store says; `None`
    /// when the store cannot say, or there is no such file. For showing to
    /// people only: stores' clocks differ, some let a client set the time, and
    /// a later time does not mean newer content. Nothing is ever decided by it.
    fn modified(&self, path: &str) -> Result<Option<SystemTime>, StoreError> {
        let _ = path;
        Ok(None)
    }
    /// Whether more than one file answers to `path`, as Google Drive allows;
    /// class A does not sync such a file (spec §6.1). By default a name is one
    /// file.
    fn several(&self, path: &str) -> Result<bool, StoreError> {
        let _ = path;
        Ok(false)
    }
    /// The bytes of every file that answers to `path`, the one `get` reads
    /// first; none when there is no such file. For an app to bring together
    /// what `several` found; spec §4.2 gives the steps that lose nothing, as
    /// the delete that follows is for good. By default a name is one file, the
    /// one `get` reads.
    fn copies(&self, path: &str) -> Result<Vec<Vec<u8>>, StoreError> {
        match self.get(path) {
            Ok((bytes, _)) => Ok(vec![bytes]),
            Err(e) if e.kind == Kind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }
}

/// The time this many seconds after 1970 began (before it, when negative);
/// `None` when the system's clock does not reach that far.
#[cfg(feature = "http")]
pub(crate) fn time_at(seconds: i64) -> Option<SystemTime> {
    let away = std::time::Duration::from_secs(seconds.unsigned_abs());
    match seconds < 0 {
        true => SystemTime::UNIX_EPOCH.checked_sub(away),
        false => SystemTime::UNIX_EPOCH.checked_add(away),
    }
}

/// The largest file read (spec §8), with room to spare for a big file with
/// pictures in it.
#[cfg(any(feature = "dropbox", feature = "gdrive", feature = "onedrive", feature = "document"))]
pub(crate) const MAX_FILE_BYTES: u64 = 300 * 1024 * 1024;

/// The most files a listing may hold (spec §8): a longer one is not an app's
/// folder, and reading on would only fill the memory.
pub const MAX_LISTING: usize = 100_000;

/// Fails a listing grown past `MAX_LISTING`, so paging stops there.
#[cfg(any(feature = "dal", feature = "http"))]
pub(crate) fn bounded(entries: &[Entry], label: &str) -> Result<(), StoreError> {
    if entries.len() > MAX_LISTING {
        return Err(StoreError::data(format!("{label} lists more than {MAX_LISTING} files: it is not an app's folder")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_etags_are_told_apart() {
        assert_eq!(Revision::from_etag("W/\"abc\""), Revision::Weak("\"abc\"".into()));
        assert_eq!(Revision::from_etag("\"abc\""), Revision::Strong("\"abc\"".into()));
    }

    #[test]
    fn content_revisions_are_sha256() {
        // The SHA-256 of "abc" (FIPS 180-2).
        assert_eq!(Revision::of_content(b"abc"), Revision::Hash("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()));
    }
}
