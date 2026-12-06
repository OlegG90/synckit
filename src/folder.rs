//! A folder as a store (spec §4.2): a local path, or a UNC path that Windows
//! reaches over SMB. OpenDAL's `fs` writes through a temporary file and a
//! rename, so a reader never sees half a file. A folder has no tags: a file's
//! revision is the hash of its content.
//!
//! Windows refuses the rename while another program has the file open; that
//! is the file being busy, not a permission problem, and passes in moments.

use crate::dal;
use crate::error::{Kind, StoreError};
use crate::runtime::run;
use crate::store::{self, sha256_hex, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use opendal::{services, Operator};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where the temporary files of a replace wait, inside the folder.
const TEMP_DIR: &str = ".synckit-tmp";
/// A replace refused because the file is in use is tried again this often…
const BUSY_STEP: Duration = Duration::from_millis(25);
/// …for this long, before it counts as `Busy`.
const BUSY_FOR: Duration = Duration::from_secs(1);

/// A folder of files.
pub struct Folder {
    op: Operator,
    root: PathBuf,
}

impl Folder {
    /// Sets the store up on a folder that exists.
    pub fn new(root: &Path) -> Result<Folder, String> {
        if !root.is_absolute() {
            return Err("The sync folder must be a full path.".into());
        }
        let root_s = root.to_string_lossy().to_string();
        let temp = root.join(TEMP_DIR).to_string_lossy().to_string();
        let op = dal::limited(Operator::new(services::Fs::default().root(&root_s).atomic_write_dir(&temp)).map_err(|e| e.to_string())?);
        Ok(Folder { op, root: root.to_path_buf() })
    }

    /// An OpenDAL failure as a store failure: a refused permission is a file in use.
    fn error(what: &str) -> impl Fn(opendal::Error) -> StoreError + '_ {
        move |e| dal::error(e, "The folder", what, Kind::Busy)
    }

    /// Refuses to work while the folder itself can't be reached (a share that
    /// is offline), so it is never mistaken for an empty one.
    fn reachable(&self) -> Result<(), StoreError> {
        if self.root.is_dir() {
            Ok(())
        } else {
            Err(StoreError::offline(format!("{} can't be reached", self.root.display())))
        }
    }

    /// Checks a precondition against the file as it is now.
    fn check(&self, path: &str, when: &Precondition) -> Result<(), StoreError> {
        let changed = || StoreError::new(Kind::Changed, format!("{path} changed in the folder"));
        match when {
            Precondition::None | Precondition::IfAbsent => Ok(()),
            Precondition::IfMatch(Revision::Hash(hash)) => match self.get(path) {
                Ok((bytes, _)) if sha256_hex(&bytes) == *hash => Ok(()),
                Ok(_) => Err(changed()),
                Err(e) if e.kind == Kind::NotFound => Err(changed()),
                Err(e) => Err(e),
            },
            Precondition::IfMatch(_) => Err(StoreError::unsupported("A folder knows its files by their content, not by tags.")),
        }
    }
}

impl Store for Folder {
    fn id(&self) -> &'static str {
        "folder"
    }

    fn label(&self) -> &'static str {
        "The folder"
    }

    fn caps(&self) -> Caps {
        Caps { conditional: Conditional::ContentOnly, quota: false, needs_network: false }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        self.reachable()?;
        let op = self.op.clone();
        let dir = if dir.is_empty() { "/".to_string() } else { format!("{}/", dir.trim_end_matches('/')) };
        let listed = run(async move { op.list(&dir).await.map_err(Folder::error("list")) });
        let entries = match listed {
            Err(e) if e.kind == Kind::NotFound => return Ok(Vec::new()),
            listed => listed?,
        };
        let entries: Vec<Entry> =
            entries.into_iter().filter(|e| e.metadata().is_file()).map(|e| Entry { name: e.name().to_string(), revision: None, size: e.metadata().content_length() }).collect();
        store::bounded(&entries, "The sync folder")?;
        Ok(entries)
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        self.reachable()?;
        let op = self.op.clone();
        let path = path.to_string();
        let bytes = run(async move { Ok(op.read(&path).await.map_err(Folder::error("read"))?.to_vec()) })?;
        let revision = Revision::of_content(&bytes);
        Ok((bytes, revision))
    }

    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        self.reachable()?;
        self.check(path, &when)?;
        let absent = when == Precondition::IfAbsent;
        let started = Instant::now();
        let buffer = opendal::Buffer::from(data.to_vec());
        loop {
            let op = self.op.clone();
            let owned = path.to_string();
            let bytes = buffer.clone();
            let written = run(async move {
                let write = op.write_with(&owned, bytes);
                let write = if absent { write.if_not_exists(true) } else { write };
                write.await.map(|_| ()).map_err(Folder::error("write"))
            });
            match written {
                Err(e) if e.kind == Kind::Busy && started.elapsed() < BUSY_FOR => std::thread::sleep(BUSY_STEP),
                written => return written.map(|()| Revision::of_content(data)),
            }
        }
    }

    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        self.reachable()?;
        if when == Precondition::IfAbsent {
            return Err(StoreError::unsupported("A delete can't wait for a file to be absent."));
        }
        self.check(path, &when)?;
        let op = self.op.clone();
        let path = path.to_string();
        run(async move { op.delete(&path).await.map_err(Folder::error("delete")) })
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> (tempfile::TempDir, Folder) {
        let dir = tempfile::tempdir().unwrap();
        let store = Folder::new(dir.path()).unwrap();
        (dir, store)
    }

    #[test]
    fn writes_reads_lists_and_deletes() {
        let (dir, store) = folder();
        assert!(store.list("").unwrap().is_empty());
        let revision = store.put("positions-pc.json", b"{}", Precondition::None).unwrap();
        assert_eq!(revision, Revision::of_content(b"{}"));
        store.put("books/book-fp-A.epub", b"book", Precondition::None).unwrap();
        let names: Vec<String> = store.list("").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["positions-pc.json"], "files only: neither folders nor the temporary one");
        assert_eq!(store.list("books").unwrap()[0].size, 4);
        assert_eq!(store.get("positions-pc.json").unwrap(), (b"{}".to_vec(), revision));
        store.delete("positions-pc.json", Precondition::None).unwrap();
        assert_eq!(store.get("positions-pc.json").unwrap_err().kind, Kind::NotFound);
        store.delete("positions-pc.json", Precondition::None).unwrap();
        assert!(dir.path().join("books/book-fp-A.epub").is_file());
    }

    #[test]
    fn conditions_compare_the_content() {
        let (_dir, store) = folder();
        let first = store.put("db.kdbx", b"one", Precondition::IfAbsent).unwrap();
        assert_eq!(store.put("db.kdbx", b"again", Precondition::IfAbsent).unwrap_err().kind, Kind::Changed);
        let second = store.put("db.kdbx", b"two", Precondition::IfMatch(first.clone())).unwrap();
        assert_eq!(store.put("db.kdbx", b"three", Precondition::IfMatch(first.clone())).unwrap_err().kind, Kind::Changed, "another write came first");
        assert_eq!(store.delete("db.kdbx", Precondition::IfMatch(first)).unwrap_err().kind, Kind::Changed);
        store.delete("db.kdbx", Precondition::IfMatch(second)).unwrap();
        assert_eq!(store.put("x", b"x", Precondition::IfMatch(Revision::Strong("\"t\"".into()))).unwrap_err().kind, Kind::Unsupported);
    }

    #[test]
    fn a_folder_that_is_gone_is_offline_not_empty() {
        let (dir, store) = folder();
        drop(dir);
        assert_eq!(store.list("").unwrap_err().kind, Kind::Offline);
        assert_eq!(store.put("a", b"a", Precondition::None).unwrap_err().kind, Kind::Offline);
    }
}
