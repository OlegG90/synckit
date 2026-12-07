//! A folder as a store (spec §4.2): a local path, or a UNC path that Windows
//! reaches over SMB. OpenDAL's `fs` writes through a temporary file and a
//! rename, so a reader never sees half a file. A folder has no tags: a file's
//! revision is the hash of its content.
//!
//! Windows refuses the rename while another program has the file open; that
//! is the file being busy, not a permission problem, and passes in moments.
//!
//! The folder may be one of the person's own, so the store leaves nothing of
//! its own in it: it never creates the folder, and it removes its temporary
//! folder again once that is empty.

use crate::dal;
use crate::error::{Kind, StoreError};
use crate::runtime::run;
use crate::store::{self, sha256_hex, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use opendal::{services, Operator};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Where the temporary files of a replace wait, inside the folder.
const TEMP_DIR: &str = ".synckit-tmp";
/// A replace refused because the file is in use is tried again this often…
const BUSY_STEP: Duration = Duration::from_millis(25);
/// …for this long, before it counts as `Busy`.
const BUSY_FOR: Duration = Duration::from_secs(1);

/// A folder of files.
pub struct Folder {
    root: PathBuf,
    /// Made on the first call that finds the folder: OpenDAL creates a
    /// missing root when it builds, and a folder that is gone must stay gone.
    operator: OnceLock<Operator>,
}

impl Folder {
    /// Sets the store up on a folder. Nothing on the disk is touched: a folder
    /// that does not exist makes every call fail as `Offline`.
    pub fn new(root: &Path) -> Result<Folder, String> {
        if !root.is_absolute() {
            return Err("The sync folder must be a full path.".into());
        }
        Ok(Folder { root: root.to_path_buf(), operator: OnceLock::new() })
    }

    /// An OpenDAL failure as a store failure: a refused permission is a file in use.
    fn error(what: &str) -> impl Fn(opendal::Error) -> StoreError + '_ {
        move |e| dal::error(e, "The folder", what, Kind::Busy)
    }

    /// The operator on the folder, once the folder can be reached. Refuses to
    /// work while it can't (a share that is offline, a folder that was
    /// removed), so it is never mistaken for an empty one. The first call
    /// builds the operator, which makes the temporary folder, and removes
    /// that folder again.
    fn operator(&self) -> Result<Operator, StoreError> {
        if !self.root.is_dir() {
            return Err(StoreError::offline(format!("{} can't be reached", self.root.display())));
        }
        if let Some(op) = self.operator.get() {
            return Ok(op.clone());
        }
        let root = self.root.to_string_lossy();
        let temp = self.temp_dir();
        let built = Operator::new(services::Fs::default().root(&root).atomic_write_dir(&temp.to_string_lossy())).map_err(|e| self.tidied(Folder::error("open")(e)))?;
        self.tidy();
        Ok(self.operator.get_or_init(|| dal::limited(built)).clone())
    }

    /// Where the temporary files of a replace wait.
    fn temp_dir(&self) -> PathBuf {
        self.root.join(TEMP_DIR)
    }

    /// Removes the temporary folder if it is empty. Another device's write
    /// may be using it, or it may be gone: either way it is left as it is.
    fn tidy(&self) {
        let _ = std::fs::remove_dir(self.temp_dir());
    }

    /// A failure while the temporary folder is gone as `Busy`: another
    /// device's tidying removed it in the middle of a write, which a moment
    /// later makes it again.
    fn tidied(&self, e: StoreError) -> StoreError {
        match e.kind {
            Kind::NotFound | Kind::Http { .. } if self.root.is_dir() && !self.temp_dir().is_dir() => StoreError::new(Kind::Busy, e.message),
            _ => e,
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
        let op = self.operator()?;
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
        let op = self.operator()?;
        let path = path.to_string();
        let bytes = run(async move { Ok(op.read(&path).await.map_err(Folder::error("read"))?.to_vec()) })?;
        let revision = Revision::of_content(&bytes);
        Ok((bytes, revision))
    }

    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        self.check(path, &when)?;
        let absent = when == Precondition::IfAbsent;
        let started = Instant::now();
        let buffer = opendal::Buffer::from(data.to_vec());
        let written = loop {
            let bytes = buffer.clone();
            let written = self.operator().and_then(|op| {
                let owned = path.to_string();
                run(async move {
                    let write = op.write_with(&owned, bytes);
                    let write = if absent { write.if_not_exists(true) } else { write };
                    write.await.map(|_| ()).map_err(Folder::error("write"))
                })
                .map_err(|e| self.tidied(e))
            });
            match written {
                Err(e) if e.kind == Kind::Busy && started.elapsed() < BUSY_FOR => std::thread::sleep(BUSY_STEP),
                written => break written,
            }
        };
        self.tidy();
        written.map(|()| Revision::of_content(data))
    }

    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        if when == Precondition::IfAbsent {
            return Err(StoreError::unsupported("A delete can't wait for a file to be absent."));
        }
        self.check(path, &when)?;
        let op = self.operator()?;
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

    #[test]
    fn a_missing_folder_is_offline_and_never_made() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        let store = Folder::new(&gone).unwrap();
        assert_eq!(store.list("").unwrap_err().kind, Kind::Offline);
        assert_eq!(store.get("x").unwrap_err().kind, Kind::Offline);
        assert_eq!(store.put("x", b"x", Precondition::None).unwrap_err().kind, Kind::Offline);
        assert_eq!(store.delete("x", Precondition::None).unwrap_err().kind, Kind::Offline);
        assert!(!gone.exists(), "the folder is not created");
        std::fs::create_dir(&gone).unwrap();
        store.put("x", b"x", Precondition::None).unwrap();
        assert_eq!(store.get("x").unwrap().0, b"x", "the folder is used once it is there");
    }

    #[test]
    fn leaves_no_temporary_folder_behind() {
        let (dir, store) = folder();
        let temp = dir.path().join(TEMP_DIR);
        assert!(store.list("").unwrap().is_empty());
        assert!(!temp.exists(), "a read leaves nothing");
        store.put("a.json", b"a", Precondition::None).unwrap();
        store.put("sub/b.json", b"b", Precondition::IfAbsent).unwrap();
        assert!(!temp.exists(), "a write removes it once it is empty");
        std::fs::create_dir(&temp).unwrap();
        std::fs::write(temp.join("a.json.other-device"), b"half").unwrap();
        store.put("a.json", b"a2", Precondition::None).unwrap();
        assert!(temp.join("a.json.other-device").is_file(), "another device's write in progress is left alone");
        assert_eq!(store.get("a.json").unwrap().0, b"a2");
    }

    #[test]
    fn a_write_whose_temporary_folder_is_removed_meanwhile_is_tried_again() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let (dir, store) = folder();
        store.put("a.json", b"a", Precondition::None).unwrap();
        let temp = dir.path().join(TEMP_DIR);
        // Other devices tidy the temporary folder again and again while this one writes.
        let stop = Arc::new(AtomicBool::new(false));
        let tidier = {
            let (stop, temp) = (stop.clone(), temp.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = std::fs::remove_dir(&temp);
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        for n in 0..100u8 {
            store.put("a.json", &[n], Precondition::None).unwrap();
            assert_eq!(store.get("a.json").unwrap().0, [n]);
        }
        stop.store(true, Ordering::Relaxed);
        tidier.join().unwrap();
    }
}
