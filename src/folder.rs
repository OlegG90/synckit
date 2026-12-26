//! A folder as a store (spec §4.2): a local path, or a UNC path that Windows
//! reaches over SMB. OpenDAL's `fs` lists, reads and deletes; a write is
//! SyncKit's own, through a temporary file and a rename, so a reader never
//! sees half a file. A folder has no tags: a file's revision is the hash of
//! its content.
//!
//! Windows refuses the rename while another program has the file open; that
//! is the file being busy, not a permission problem, and passes in moments.
//!
//! The folder may be one of the person's own, so the store leaves nothing of
//! its own in it: it never creates the folder (OpenDAL's own write would),
//! and every write removes the temporary folder it made. Only a write cut
//! short (the app ended, the share went away) leaves one behind.

use crate::dal;
use crate::error::{Kind, StoreError};
use crate::runtime::run;
use crate::store::{self, sha256_hex, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use opendal::{services, Operator};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// What the name of a write's temporary folder begins with, inside the folder.
/// Each write has its own: one that was shared could be tidied away by another
/// device between being made and being written into.
const TEMP_PREFIX: &str = ".synckit-tmp";
/// A replace refused because the file is in use is tried again this often…
const BUSY_STEP: Duration = Duration::from_millis(25);
/// …for this long, before it counts as `Busy`.
const BUSY_FOR: Duration = Duration::from_secs(1);
/// How many times a write tries to remove its temporary folder, `BUSY_STEP`
/// apart: a virus scanner may have the file in it open for a moment.
const TIDY_TRIES: u32 = 10;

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

    /// Refuses to work while the folder itself can't be reached (a share that
    /// is offline, a folder that was removed), so it is never mistaken for an
    /// empty one.
    fn reachable(&self) -> Result<(), StoreError> {
        if self.root.is_dir() {
            Ok(())
        } else {
            Err(StoreError::offline(format!("{} can't be reached", self.root.display())))
        }
    }

    /// OpenDAL's operator on the folder, once the folder can be reached.
    fn operator(&self) -> Result<Operator, StoreError> {
        self.reachable()?;
        if let Some(op) = self.operator.get() {
            return Ok(op.clone());
        }
        let built = Operator::new(services::Fs::default().root(&self.root.to_string_lossy())).map_err(Folder::error("open"))?;
        Ok(self.operator.get_or_init(|| dal::limited(built)).clone())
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

/// Writes a file whole under `root`: the bytes go to a new file in a
/// temporary folder of this write's own, which a rename then puts in place
/// (`place_new` when `absent`: only while there is no such file yet), and the
/// temporary folder is removed. The file's folders under the root are made
/// as needed; the root never is.
fn write(root: &Path, path: &str, data: &[u8], absent: bool) -> Result<(), StoreError> {
    let failed = |what: &'static str| move |e: io::Error| io_error(e, path, what);
    let relative = Path::new(path);
    if !relative.components().all(|c| matches!(c, Component::Normal(_))) || relative.file_name().is_none() {
        return Err(StoreError::unsupported(format!("{path} is not a file in the folder")));
    }
    let mut dir = root.to_path_buf();
    for part in relative.parent().into_iter().flat_map(Path::components) {
        dir.push(part);
        make_dir(&dir).map_err(failed("make a folder for"))?;
    }
    let target = root.join(relative);
    let there_already = || StoreError::new(Kind::Changed, format!("{path} is in the folder already"));
    if absent && target.exists() {
        return Err(there_already());
    }
    let temp_dir = root.join(format!("{TEMP_PREFIX}-{:016x}", rand::random::<u64>()));
    std::fs::create_dir(&temp_dir).map_err(failed("write"))?;
    let temp = temp_dir.join("file");
    let written = std::fs::File::create_new(&temp).and_then(|mut file| {
        file.write_all(data)?;
        file.sync_all()
    });
    let placed = written.map_err(failed("write")).and_then(|()| {
        let moved = match absent {
            true => place_new(&temp, &target),
            false => std::fs::rename(&temp, &target),
        };
        moved.map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => there_already(),
            _ => io_error(e, path, "put in place"),
        })
    });
    remove_temporary(&temp_dir);
    placed
}

/// Removes a write's temporary folder with what is left in it: a rename took
/// the file, a link or a failure left it.
fn remove_temporary(temp_dir: &Path) {
    for _ in 1..TIDY_TRIES {
        match std::fs::remove_dir_all(temp_dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => std::thread::sleep(BUSY_STEP),
            _ => return,
        }
    }
    let _ = std::fs::remove_dir_all(temp_dir);
}

/// Links the written `temp` in at `target` only while nothing is there
/// (`AlreadyExists` otherwise): a hard link refuses a name already taken in
/// one step, where a rename would replace it. The caller removes `temp`.
/// A filesystem without hard links gets a check right before the rename,
/// which a file another device makes in between still loses to; any other
/// failure is the write's.
fn place_new(temp: &Path, target: &Path) -> io::Result<()> {
    match std::fs::hard_link(temp, target) {
        // Windows' invalid function and not supported, Unix's EPERM and
        // EOPNOTSUPP: what a filesystem without hard links answers.
        Err(e) if e.kind() == io::ErrorKind::Unsupported || matches!(e.raw_os_error(), Some(1 | 50 | 95)) => match target.exists() {
            true => Err(io::ErrorKind::AlreadyExists.into()),
            false => std::fs::rename(temp, target),
        },
        linked => linked,
    }
}

/// Makes a folder whose parent is there; one that is there already is fine.
/// A missing parent is the root gone.
fn make_dir(dir: &Path) -> io::Result<()> {
    match std::fs::create_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        made => made,
    }
}

/// A failure of the disk as a store failure: a file another program has open
/// is busy; a folder that went missing is the folder out of reach.
fn io_error(e: io::Error, path: &str, what: &str) -> StoreError {
    let message = format!("The folder could not {what} {path}: {e}");
    let kind = match (e.kind(), e.raw_os_error()) {
        (io::ErrorKind::PermissionDenied, _) | (_, Some(32 | 33)) => Kind::Busy,
        (io::ErrorKind::NotFound, _) => Kind::Offline,
        _ => Kind::Http { status: 0 },
    };
    StoreError::new(kind, message)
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
        self.reachable()?;
        self.check(path, &when)?;
        let absent = when == Precondition::IfAbsent;
        let started = Instant::now();
        let bytes: Arc<[u8]> = data.into();
        loop {
            let (root, owned, bytes) = (self.root.clone(), path.to_string(), bytes.clone());
            // On SyncKit's runtime, so a share that stops answering fails the call in time.
            let written = run(async move {
                tokio::task::spawn_blocking(move || write(&root, &owned, &bytes, absent))
                    .await
                    .unwrap_or_else(|_| Err(StoreError::other("The folder write broke off.")))
            });
            match written {
                Err(e) if e.kind == Kind::Busy && started.elapsed() < BUSY_FOR => std::thread::sleep(BUSY_STEP),
                written => return written.map(|()| Revision::of_content(data)),
            }
        }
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

    /// The file system's modification time, from a stat.
    fn modified(&self, path: &str) -> Result<Option<SystemTime>, StoreError> {
        let op = self.operator()?;
        let path = path.to_string();
        match run(async move { op.stat(&path).await.map_err(Folder::error("stat")) }) {
            Ok(metadata) => Ok(metadata.last_modified().filter(|_| metadata.is_file()).map(SystemTime::from)),
            Err(e) if e.kind == Kind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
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
    fn a_files_time_is_the_file_systems() {
        let (dir, store) = folder();
        assert_eq!(store.modified("a.json"), Ok(None), "no such file");
        store.put("sub/a.json", b"a", Precondition::None).unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        std::fs::File::options().write(true).open(dir.path().join("sub/a.json")).unwrap().set_modified(time).unwrap();
        assert_eq!(store.modified("sub/a.json"), Ok(Some(time)));
        assert_eq!(store.modified("sub"), Ok(None), "a folder is no file");
        drop(dir);
        assert_eq!(store.modified("sub/a.json").unwrap_err().kind, Kind::Offline);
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
    fn a_new_file_never_replaces_one_made_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let (temp, target) = (dir.path().join("temp"), dir.path().join("db.kdbx"));
        std::fs::write(&temp, b"mine").unwrap();
        std::fs::write(&target, b"theirs").unwrap();
        assert_eq!(place_new(&temp, &target).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&target).unwrap(), b"theirs");
        std::fs::remove_file(&target).unwrap();
        place_new(&temp, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"mine");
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
    fn a_write_never_makes_the_folder_and_stays_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        // The folder went away after the store found it.
        assert_eq!(write(&gone, "sub/a.json", b"a", false).unwrap_err().kind, Kind::Offline);
        assert!(!gone.exists(), "neither the folder nor the file's folder is made");
        for outside in ["../a.json", "", "sub/../../a.json"] {
            assert_eq!(write(dir.path(), outside, b"a", false).unwrap_err().kind, Kind::Unsupported, "{outside:?}");
        }
    }

    /// The temporary folders in a folder.
    fn temporary(root: &Path) -> Vec<String> {
        let names = std::fs::read_dir(root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned());
        names.filter(|name| name.starts_with(TEMP_PREFIX)).collect()
    }

    #[test]
    fn leaves_no_temporary_folder_behind() {
        let (dir, store) = folder();
        assert!(store.list("").unwrap().is_empty());
        assert!(temporary(dir.path()).is_empty(), "a read leaves nothing");
        store.put("a.json", b"a", Precondition::None).unwrap();
        store.put("sub/b.json", b"b", Precondition::IfAbsent).unwrap();
        assert_eq!(write(dir.path(), "a.json", b"b", true).unwrap_err().kind, Kind::Changed);
        assert!(write(dir.path(), "sub", b"a folder is there", false).is_err());
        assert!(temporary(dir.path()).is_empty(), "a write removes its own, refused or not");
        let other = dir.path().join(format!("{TEMP_PREFIX}-other"));
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("file"), b"half").unwrap();
        store.put("a.json", b"a2", Precondition::None).unwrap();
        assert!(other.join("file").is_file(), "another device's write in progress is left alone");
        assert_eq!(store.get("a.json").unwrap().0, b"a2");
    }

    #[test]
    fn writes_of_several_devices_at_once_never_get_in_each_others_way() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|devices| {
            for device in 0..4u8 {
                let root = dir.path();
                devices.spawn(move || {
                    for n in 0..25u8 {
                        // Without the store's tries: only a scanner that has the file
                        // open, which refuses the rename, is waited for.
                        let file = format!("{device}-{n}.json");
                        while let Err(e) = write(root, &file, &[device, n], n % 2 == 0) {
                            assert!(e.kind == Kind::Busy && e.message.contains("put in place"), "{e:?}");
                            std::thread::sleep(BUSY_STEP);
                        }
                    }
                });
            }
        });
        assert!(temporary(dir.path()).is_empty());
        assert_eq!(Folder::new(dir.path()).unwrap().list("").unwrap().len(), 100);
    }

    /// Windows refuses to replace or remove a file opened without sharing that.
    #[test]
    #[cfg(windows)]
    fn a_file_another_program_has_open_is_waited_for() {
        use std::os::windows::fs::OpenOptionsExt;
        let hold = |path: &Path| {
            let held = std::fs::File::options().read(true).share_mode(3).open(path).unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(BUSY_STEP * 3);
                drop(held);
            })
        };
        let (dir, store) = folder();
        store.put("a.json", b"a", Precondition::None).unwrap();
        let program = hold(&dir.path().join("a.json"));
        store.put("a.json", b"b", Precondition::None).unwrap();
        assert_eq!(store.get("a.json").unwrap().0, b"b");
        program.join().unwrap();

        let left = dir.path().join(format!("{TEMP_PREFIX}-left"));
        std::fs::create_dir(&left).unwrap();
        std::fs::write(left.join("file"), b"half").unwrap();
        let scanner = hold(&left.join("file"));
        remove_temporary(&left);
        assert!(!left.exists(), "removed once the scanner is done");
        scanner.join().unwrap();
    }
}
