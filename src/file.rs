//! Class A (spec §6.1): one file kept equal with the store that holds it,
//! merged by the app when both sides changed. SyncKit remembers, per store,
//! the content hash of the remote file at the last sync and the app's mark of
//! the local file then; a pass reads the remote file and decides from those
//! whether to do nothing, upload, download or merge. A dataset of this class
//! syncs with one store.
//!
//! The remote file is told apart by its content, not by its tag: a weak tag
//! (Apache's for a file under a second old) can name two versions. Only when
//! the store names the version last synced by a strong tag, and the local
//! file did not change, is the file not read at all; the same goes for a
//! refused file the store names by the strong tag it was read under. An
//! upload is conditional on the revision the pass read, so another device's
//! write in between is never overwritten. Where the store holds several files
//! of the name, a pass that read one goes no further: the others may hold what
//! no device has seen.

use crate::error::{Kind, StoreError};
use crate::store::{sha256_hex, Conditional, Precondition, Revision, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How many times a pass starts again from its decision when another device
/// or the person wrote in between, before it gives up as `Changed` until the
/// next pass.
const MAX_TURNS: usize = 5;

/// What SyncKit remembers of a file and one store (kept in `synckit.json`
/// by the engine).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileState {
    /// The SHA-256 of the remote file at the last sync, hex; `None` until the
    /// file is linked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// The app's mark of the local file at the last sync; `None` when the
    /// local file holds what the store lacks (a merge not uploaded yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<String>,
    /// The SHA-256 of a remote file the app's `verify` refused: it is not
    /// taken, and never written over, until it changes or the person asks
    /// for it to be checked again (`sync_now`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// Why `verify` refused it, in the app's words: every pass that meets the
    /// refusal fails with it. `None` in a state file from before reasons were
    /// kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The store's strong tag of the remote file as last read: at the last
    /// sync, or the refused file's while a refusal stands. A pass that finds
    /// it unchanged reads nothing. A weak tag can name two versions, so it is
    /// never kept. It lives in memory only: the first pass after a start
    /// reads the file.
    #[serde(skip)]
    pub revision: Option<Revision>,
}

impl FileState {
    /// Both sides equal: the remote file with this hash and revision, the
    /// local one with this mark.
    fn synced(hash: String, mark: String, revision: Revision) -> FileState {
        FileState { hash: Some(hash), mark: Some(mark), refused: None, reason: None, revision: trusted(revision) }
    }

    /// The failure of a pass that meets the refusal.
    fn refusal(&self) -> StoreError {
        StoreError::data(self.reason.as_deref().unwrap_or("The file in the store was refused before and has not changed since."))
    }
}

/// A revision a pass may trust to skip a read: a strong tag. A weak one can
/// name two versions, and a store that names files by their hash answers no
/// revision without reading them.
fn trusted(revision: Revision) -> Option<Revision> {
    match revision {
        Revision::Strong(_) => Some(revision),
        _ => None,
    }
}

/// The local file as the app reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Local {
    /// The file's bytes.
    pub bytes: Vec<u8>,
    /// The app's mark of this version (a hash, a modification time, a
    /// counter): anything `local_changed_since` can compare against.
    pub mark: String,
}

/// What the app's `verify` says of a remote file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The file may replace the local one, or be merged into it.
    Accept,
    /// The file is not this dataset's, or cannot be read: it is not taken
    /// until it changes or the person asks for it to be checked again.
    Refuse(String),
    /// The app cannot check the file now (its data is locked): the pass
    /// stops as `Deferred`, nothing is recorded against the file, and it runs
    /// again when the app calls `changed` or `sync_now`.
    Defer,
}

/// What the app's merge gives.
#[derive(Debug, Clone, PartialEq)]
pub enum Merge {
    /// The merged file, and the app's report of what the merge did, handed
    /// back in `Synced::Merged`.
    Done(Vec<u8>, Value),
    /// The app cannot merge now (its data is locked): the pass stops, and
    /// runs again when the app calls `changed` or `sync_now`.
    Defer,
}

/// What the app does for a file of class A. A hook's `Err` is a sentence for
/// the person; the pass fails and is tried again later.
pub trait FileHooks {
    /// The local file now.
    fn read_local(&self) -> Result<Local, String>;
    /// Whether the local file changed since the version `mark` names.
    fn local_changed_since(&self, mark: &str) -> bool;
    /// Checks a remote file before it may replace the local one or be merged
    /// into it. A refusal's reason is kept in `synckit.json`, so it never
    /// carries a secret or the file's content.
    fn verify(&self, remote: &[u8]) -> Verdict;
    /// Merges the local and the remote file.
    fn merge(&self, local: &[u8], remote: &[u8]) -> Merge;
    /// Replaces the local file with these bytes (a verified download, or a
    /// merge) while it is still the version `mark` names, and gives the mark
    /// of the version it saved. `None`, saving nothing, when the person
    /// changed the file since: the pass decides again. The app may save other
    /// bytes than it was given (re-encoded, with changes it held in memory):
    /// the pass reads the local file back and uploads what is there.
    fn replace_local(&self, bytes: &[u8], mark: &str) -> Result<Option<String>, String>;
}

/// What a pass did.
#[derive(Debug, Clone, PartialEq)]
pub enum Synced {
    /// Both sides were as at the last sync.
    Nothing,
    /// The local file went to the store.
    Uploaded,
    /// The remote file replaced the local one.
    Downloaded,
    /// Both sides changed: the app merged them, and the merge was saved and
    /// uploaded. The app's report of the merge.
    Merged(Value),
    /// The app could not check or merge the remote file now.
    Deferred,
    /// The file is not linked yet and the store holds a different one: which
    /// to keep is the person's question, answered with `link_file`.
    Differs,
    /// The file was linked, and the store no longer has it: whether to put it
    /// back is the person's question, answered with `link_file`.
    Missing,
}

/// The person's answer when the local and the remote file differ at linking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    /// Merge them with the app's merge.
    Merge,
    /// Replace the local file with the remote one.
    UseRemote,
    /// Replace the remote file with the local one, even one `verify` refused.
    KeepLocal,
}

/// The remote file as a pass read it.
struct Remote {
    bytes: Vec<u8>,
    hash: String,
    /// What the store calls this version, to write against.
    revision: Revision,
}

/// Runs one pass for the file at `path` in `store` (spec §6.1), updating
/// `state` as it goes. Whatever it returns, the caller keeps `state` after
/// it: a pass that fails half way still moved it.
///
/// A file not linked yet is uploaded when the store has none, linked as it is
/// when both sides are equal, and otherwise left for the person (`Differs`).
/// A remote file `verify` refuses fails as `Data`, now and on every pass until
/// it changes or the person asks for it to be checked again; so does a file
/// the store holds several of, until one is left. A store without conditional
/// writes is `Unsupported`.
pub(crate) fn sync_file(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks) -> Result<Synced, StoreError> {
    conditional(store)?;
    for _ in 0..MAX_TURNS {
        match turn(store, path, state, hooks) {
            Err(e) if e.kind == Kind::Changed => continue,
            done => return done,
        }
    }
    Err(StoreError::new(Kind::Changed, format!("{path} kept changing in {}", store.label().to_lowercase())))
}

/// Links the file at `path` with the local one the way the person chose,
/// when `sync_file` found them different or the remote file missing. With no
/// remote file, the local one is uploaded whatever the choice, except
/// `UseRemote`, which fails as `NotFound`. A file written meanwhile, in the
/// store by another device or locally by the person, fails as `Changed`,
/// since the person chose without seeing it; several files of the name fail as
/// `Data`, whatever the choice, for the same reason.
pub(crate) fn link_file(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks, how: Link) -> Result<Synced, StoreError> {
    conditional(store)?;
    let Some(remote) = read_remote(store, path)? else {
        if how == Link::UseRemote {
            return Err(StoreError::not_found(format!("{path} is not in {}", store.label().to_lowercase())));
        }
        return upload(store, path, state, hooks, Precondition::IfAbsent);
    };
    // Keeping the local file writes over the remote one unchecked, as the person chose.
    if how != Link::KeepLocal && !check(state, hooks, &remote)? {
        return Ok(Synced::Deferred);
    }
    let linked = match how {
        Link::KeepLocal => return upload(store, path, state, hooks, Precondition::IfMatch(remote.revision)),
        Link::UseRemote => {
            let local = hooks.read_local().map_err(StoreError::other)?;
            download(store, path, state, hooks, remote, &local.mark)
        }
        Link::Merge => merge(store, path, state, hooks, remote),
    };
    // The upload of what was saved met another write after the file was linked
    // (`hash` set): the next turns are a pass's.
    let linked_by_now = state.hash.is_some();
    match linked {
        Err(e) if e.kind == Kind::Changed && linked_by_now => sync_file(store, path, state, hooks),
        linked => linked,
    }
}

/// Refuses a store that cannot write on a condition: class A never writes
/// over a version it has not seen.
fn conditional(store: &dyn Store) -> Result<(), StoreError> {
    if store.caps().conditional == Conditional::None {
        return Err(StoreError::unsupported(format!("{} can't hold a file that is merged: it has no conditional writes yet.", store.label())));
    }
    Ok(())
}

/// Whether a pass has nothing to do without reading the remote file: the
/// store names it by the strong tag of the last sync, and the local file did
/// not change either. A local change is uploaded only after a read: a strong
/// tag made of a time to the second and the size can miss another device's
/// write. A refused file the store names by the tag it was read under fails
/// with the refusal, whatever the local file did: it is never written over,
/// so a local change waits for it. A file not linked yet is always read: it
/// is the person's question (`Differs`), refused or not.
pub(crate) fn unchanged(store: &dyn Store, path: &str, state: &FileState, hooks: &dyn FileHooks) -> Result<bool, StoreError> {
    let (Some(_), Some(kept)) = (&state.hash, &state.revision) else {
        return Ok(false);
    };
    if state.refused.is_some() {
        return match store.revision(path)?.as_ref() == Some(kept) {
            true => Err(state.refusal()),
            false => Ok(false),
        };
    }
    let Some(mark) = &state.mark else {
        return Ok(false);
    };
    Ok(!hooks.local_changed_since(mark) && store.revision(path)?.as_ref() == Some(kept))
}

/// The remote file, or `None` when the store has no such file. One of several
/// files of the name is `Data`, before anything is decided from it: the store
/// reaches only one of them by name, and another may hold a newer version.
fn read_remote(store: &dyn Store, path: &str) -> Result<Option<Remote>, StoreError> {
    match store.get(path) {
        Ok(_) if store.several(path)? => Err(StoreError::data(format!("{} holds several files named {path}: nothing is synced until only one is left.", store.label()))),
        Ok((bytes, revision)) => Ok(Some(Remote { hash: sha256_hex(&bytes), bytes, revision })),
        Err(e) if e.kind == Kind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// One decision of a pass and what it leads to; `Changed` when another
/// device or the person wrote in between.
fn turn(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks) -> Result<Synced, StoreError> {
    let Some(remote) = read_remote(store, path)? else {
        return match state.hash {
            Some(_) => Ok(Synced::Missing),
            None => upload(store, path, state, hooks, Precondition::IfAbsent),
        };
    };
    let Some(last) = &state.hash else {
        let local = hooks.read_local().map_err(StoreError::other)?;
        if local.bytes != remote.bytes {
            return Ok(Synced::Differs);
        }
        *state = FileState::synced(remote.hash, local.mark, remote.revision);
        return Ok(Synced::Nothing);
    };
    let local_changed = state.mark.as_deref().is_none_or(|mark| hooks.local_changed_since(mark));
    if remote.hash == *last {
        if !local_changed {
            // A weak tag settles into a strong one, which the next pass may trust.
            state.revision = trusted(remote.revision);
            return Ok(Synced::Nothing);
        }
        return upload(store, path, state, hooks, Precondition::IfMatch(remote.revision));
    }
    if !check(state, hooks, &remote)? {
        return Ok(Synced::Deferred);
    }
    match state.mark.clone() {
        Some(mark) if !local_changed => download(store, path, state, hooks, remote, &mark),
        _ => merge(store, path, state, hooks, remote),
    }
}

/// Sends the local file to the store under `when`.
fn upload(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks, when: Precondition) -> Result<Synced, StoreError> {
    let local = hooks.read_local().map_err(StoreError::other)?;
    put(store, path, state, local, when)?;
    Ok(Synced::Uploaded)
}

/// Sends this version of the local file to the store under `when`.
fn put(store: &dyn Store, path: &str, state: &mut FileState, local: Local, when: Precondition) -> Result<(), StoreError> {
    let revision = store.put(path, &local.bytes, when)?;
    *state = FileState::synced(sha256_hex(&local.bytes), local.mark, revision);
    Ok(())
}

/// Whether the app's `verify` accepts a remote file now; `false` when it
/// cannot check it now, and `Data` when it refuses it, now or before.
fn check(state: &mut FileState, hooks: &dyn FileHooks, remote: &Remote) -> Result<bool, StoreError> {
    // The tag of this read names the refused bytes: while the store names
    // them so, a pass reads nothing.
    if state.refused.as_ref() == Some(&remote.hash) {
        state.revision = trusted(remote.revision.clone());
        return Err(state.refusal());
    }
    match hooks.verify(&remote.bytes) {
        Verdict::Accept => Ok(true),
        Verdict::Defer => Ok(false),
        Verdict::Refuse(why) => {
            (state.refused, state.reason, state.revision) = (Some(remote.hash.clone()), Some(why), trusted(remote.revision.clone()));
            Err(state.refusal())
        }
    }
}

/// Replaces the local file, still at `mark`, with a verified remote one. A
/// version the app saved otherwise goes up in the same pass.
fn download(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks, remote: Remote, mark: &str) -> Result<Synced, StoreError> {
    match replace_and_read_back(hooks, &remote.bytes, mark)? {
        Some(saved) if saved.bytes == remote.bytes => *state = FileState::synced(remote.hash, saved.mark, remote.revision),
        saved => upload_saved(store, path, state, saved, remote)?,
    }
    Ok(Synced::Downloaded)
}

/// Merges a verified remote file into the local one, saves the merge and
/// uploads what was saved against the revision it was merged with.
fn merge(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks, remote: Remote) -> Result<Synced, StoreError> {
    let local = hooks.read_local().map_err(StoreError::other)?;
    let (merged, report) = match hooks.merge(&local.bytes, &remote.bytes) {
        Merge::Done(merged, report) => (merged, report),
        Merge::Defer => return Ok(Synced::Deferred),
    };
    let saved = replace_and_read_back(hooks, &merged, &local.mark)?;
    upload_saved(store, path, state, saved, remote)?;
    Ok(Synced::Merged(report))
}

/// Records that the local file holds `remote` and more, and uploads the
/// version saved against the revision `remote` was read at. Without one (it
/// could not be read back), the next pass uploads the local file.
fn upload_saved(store: &dyn Store, path: &str, state: &mut FileState, saved: Option<Local>, remote: Remote) -> Result<(), StoreError> {
    // `Changed` on the upload leads to a merge.
    *state = FileState { hash: Some(remote.hash), ..FileState::default() };
    match saved {
        Some(saved) => put(store, path, state, saved, Precondition::IfMatch(remote.revision)),
        None => Ok(()),
    }
}

/// Has the app save `bytes` over the local file still at `mark`, and reads
/// back what is there then: an app may save other bytes than it was given,
/// and the person may have saved again since. `None` when the file could not
/// be read back; `Changed` when the person saved before the app could.
fn replace_and_read_back(hooks: &dyn FileHooks, bytes: &[u8], mark: &str) -> Result<Option<Local>, StoreError> {
    hooks.replace_local(bytes, mark).map_err(StoreError::other)?.ok_or_else(|| StoreError::new(Kind::Changed, "The local file changed meanwhile."))?;
    Ok(hooks.read_local().ok())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::fake::{FakeStore, Op};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const PATH: &str = "vault/db.kdbx";

    /// An app's file: lines that merge as a sorted union. A file starting
    /// with `bad` is not this dataset's.
    #[derive(Default)]
    pub(crate) struct App {
        bytes: RefCell<Vec<u8>>,
        saves: Cell<u32>,
        locked: Cell<bool>,
        /// The app cannot check a remote file now.
        cannot_check: Cell<bool>,
        merges: Cell<u32>,
        verified: Cell<u32>,
        /// Run once when the local file is next read: another device writing meanwhile.
        meanwhile: RefCell<Option<Box<dyn FnOnce()>>>,
        /// Saved by the person while the next remote file is verified or merged.
        saved_meanwhile: RefCell<Option<Vec<u8>>>,
        /// Saving what a pass hands over adds this line.
        rewrites: RefCell<Option<&'static str>>,
        /// Saved by the person right before the local file is next read.
        saved_before_read: RefCell<Option<Vec<u8>>>,
        /// The local file cannot be read.
        unreadable: Cell<bool>,
    }

    impl App {
        pub(crate) fn with(bytes: &[u8]) -> App {
            let app = App::default();
            app.bytes.replace(bytes.to_vec());
            app
        }

        /// The person saves the local file.
        pub(crate) fn save(&self, bytes: &[u8]) {
            self.bytes.replace(bytes.to_vec());
            self.saves.set(self.saves.get() + 1);
        }

        fn local(&self) -> Vec<u8> {
            self.bytes.borrow().clone()
        }

        fn person_saves_meanwhile(&self) {
            if let Some(bytes) = self.saved_meanwhile.borrow_mut().take() {
                self.save(&bytes);
            }
        }
    }

    impl FileHooks for App {
        fn read_local(&self) -> Result<Local, String> {
            if let Some(meanwhile) = self.meanwhile.borrow_mut().take() {
                meanwhile();
            }
            if let Some(bytes) = self.saved_before_read.borrow_mut().take() {
                self.save(&bytes);
            }
            if self.unreadable.get() {
                return Err("The file is in use.".into());
            }
            Ok(Local { bytes: self.local(), mark: self.saves.get().to_string() })
        }

        fn local_changed_since(&self, mark: &str) -> bool {
            self.saves.get().to_string() != mark
        }

        fn verify(&self, remote: &[u8]) -> Verdict {
            if self.cannot_check.get() {
                return Verdict::Defer;
            }
            self.verified.set(self.verified.get() + 1);
            self.person_saves_meanwhile();
            if remote.starts_with(b"bad") {
                Verdict::Refuse("Not a file of this app.".into())
            } else {
                Verdict::Accept
            }
        }

        fn merge(&self, local: &[u8], remote: &[u8]) -> Merge {
            if self.locked.get() {
                return Merge::Defer;
            }
            self.merges.set(self.merges.get() + 1);
            self.person_saves_meanwhile();
            let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
            let mut lines: Vec<String> = text(local).lines().chain(text(remote).lines()).map(String::from).collect();
            lines.sort();
            lines.dedup();
            Merge::Done(lines.join("\n").into_bytes(), serde_json::json!({ "lines": lines.len() }))
        }

        fn replace_local(&self, bytes: &[u8], mark: &str) -> Result<Option<String>, String> {
            if self.local_changed_since(mark) {
                return Ok(None);
            }
            match *self.rewrites.borrow() {
                Some(line) => self.save(&[bytes, b"\n", line.as_bytes()].concat()),
                None => self.save(bytes),
            }
            Ok(Some(self.saves.get().to_string()))
        }
    }

    /// A linked file: the store and the app both hold `bytes`.
    fn linked(bytes: &[u8]) -> (FakeStore, App, FileState) {
        let (store, app, mut state) = unlinked(bytes, None);
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded));
        (store, app, state)
    }

    /// A file not linked yet: the app holds `local`, the store `remote` if anything.
    fn unlinked(local: &[u8], remote: Option<&[u8]>) -> (FakeStore, App, FileState) {
        let store = FakeStore::new();
        if let Some(remote) = remote {
            store.plant(PATH, remote);
        }
        (store, App::with(local), FileState::default())
    }

    #[test]
    fn a_first_sync_uploads_and_then_nothing_is_owed() {
        let (store, app, mut state) = linked(b"a");
        assert_eq!(store.bytes(PATH).unwrap(), b"a");
        assert!(state.hash.is_some() && state.mark.is_some());
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing));
        assert_eq!(store.writes().len(), 1);
    }

    #[test]
    fn a_local_change_is_uploaded_without_the_merge() {
        let (store, app, mut state) = linked(b"a");
        app.locked.set(true);
        app.save(b"a\nb");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded), "a locked app still uploads");
        assert_eq!(store.bytes(PATH).unwrap(), b"a\nb");
        assert_eq!(app.merges.get(), 0);
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing));
    }

    #[test]
    fn a_remote_change_is_verified_and_downloaded() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"a\nc");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Downloaded));
        assert_eq!(app.local(), b"a\nc");
        assert_eq!(app.verified.get(), 1);
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing), "the download is not taken for a local change");
    }

    #[test]
    fn a_download_the_app_saves_otherwise_goes_up_in_the_same_pass() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"a\nc");
        app.rewrites.replace(Some("z"));
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Downloaded));
        assert_eq!(app.local(), b"a\nc\nz");
        assert_eq!(store.bytes(PATH).unwrap(), b"a\nc\nz", "what was saved went up");
        assert_eq!(unchanged(&store, PATH, &state, &app), Ok(true), "both sides recorded as equal: nothing to read");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing));
        assert_eq!(app.verified.get(), 1);
    }

    #[test]
    fn a_save_by_the_person_before_the_read_back_goes_up_with_it() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"a\nc");
        app.rewrites.replace(Some("z"));
        app.saved_before_read.replace(Some(b"a\nc\nx".to_vec()));
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Downloaded));
        assert_eq!(store.bytes(PATH).unwrap(), b"a\nc\nx", "what is on the disk went up");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing));
    }

    #[test]
    fn a_save_that_cannot_be_read_back_goes_up_on_the_next_pass() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"a\nc");
        app.rewrites.replace(Some("z"));
        app.unreadable.set(true);
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Downloaded));
        app.unreadable.set(false);
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded));
        assert_eq!(store.bytes(PATH).unwrap(), b"a\nc\nz");
    }

    #[test]
    fn using_the_remote_file_when_another_device_writes_before_the_saved_version_goes_up_merges() {
        let (store, app, mut state) = unlinked(b"x", Some(b"a\nc"));
        let store = Rc::new(store);
        app.rewrites.replace(Some("z"));
        let other = store.clone();
        app.meanwhile.replace(Some(Box::new(move || other.plant(PATH, b"a\nd"))));
        assert_eq!(link_file(&*store, PATH, &mut state, &app, Link::UseRemote), Ok(Synced::Merged(serde_json::json!({ "lines": 4 }))));
        assert_eq!(store.bytes(PATH).unwrap(), app.local(), "linked, and nothing of the other write lost");
    }

    #[test]
    fn a_merge_the_app_saves_otherwise_goes_up_as_saved() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"a\nc");
        app.save(b"a\nb");
        app.rewrites.replace(Some("z"));
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Merged(serde_json::json!({ "lines": 3 }))));
        assert_eq!(store.bytes(PATH).unwrap(), b"a\nb\nc\nz");
        assert_eq!(app.local(), store.bytes(PATH).unwrap());
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing));
    }

    #[test]
    fn another_devices_write_before_a_rewritten_download_goes_up_is_merged() {
        let (store, app, mut state) = linked(b"a");
        let store = Rc::new(store);
        store.plant(PATH, b"a\nc");
        app.rewrites.replace(Some("z"));
        let other = store.clone();
        // Read back after the save: the other device writes just then.
        app.meanwhile.replace(Some(Box::new(move || other.plant(PATH, b"a\nd"))));
        assert_eq!(sync_file(&*store, PATH, &mut state, &app), Ok(Synced::Merged(serde_json::json!({ "lines": 4 }))));
        assert_eq!(app.local(), b"a\nc\nd\nz\nz", "the saved download merged with the other write, saved again");
        assert_eq!(store.bytes(PATH).unwrap(), app.local(), "nothing of either is lost");
    }

    #[test]
    fn both_sides_changed_are_merged_saved_and_uploaded() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"a\nc");
        app.save(b"a\nb");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Merged(serde_json::json!({ "lines": 3 }))));
        assert_eq!(app.local(), b"a\nb\nc");
        assert_eq!(store.bytes(PATH).unwrap(), b"a\nb\nc");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing));
    }

    #[test]
    fn another_devices_write_between_decision_and_upload_is_merged_too() {
        let (store, app, mut state) = linked(b"a");
        let store = Rc::new(store);
        app.save(b"a\nb");
        let other = store.clone();
        app.meanwhile.replace(Some(Box::new(move || other.plant(PATH, b"a\nd"))));
        assert_eq!(sync_file(&*store, PATH, &mut state, &app), Ok(Synced::Merged(serde_json::json!({ "lines": 3 }))));
        assert_eq!(store.bytes(PATH).unwrap(), b"a\nb\nd", "nothing of the other device's write is lost");
        assert_eq!(app.local(), b"a\nb\nd");
    }

    #[test]
    fn a_refused_remote_file_is_never_taken_or_written_over_until_it_changes() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"bad file");
        assert_eq!(sync_file(&store, PATH, &mut state, &app).unwrap_err().kind, Kind::Data);
        assert!(state.refused.is_some());
        app.save(b"a\nb");
        assert_eq!(sync_file(&store, PATH, &mut state, &app).unwrap_err().kind, Kind::Data);
        assert_eq!(app.verified.get(), 1, "not checked again");
        assert_eq!(store.bytes(PATH).unwrap(), b"bad file", "never written over");
        assert_eq!(app.local(), b"a\nb");
        store.plant(PATH, b"a\nc");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Merged(serde_json::json!({ "lines": 3 }))));
        assert_eq!(state.refused, None);
    }

    #[test]
    fn an_app_that_cannot_check_a_remote_file_now_defers_without_refusing_it() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"a\nc");
        app.cannot_check.set(true);
        let before = state.clone();
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Deferred), "a download");
        app.save(b"a\nb");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Deferred), "a merge");
        assert_eq!(state, before, "nothing recorded against the file");
        assert_eq!(app.local(), b"a\nb");
        let (unlinked_store, unlinked_app, mut unlinked_state) = unlinked(b"a", Some(b"c"));
        unlinked_app.cannot_check.set(true);
        for how in [Link::UseRemote, Link::Merge] {
            assert_eq!(link_file(&unlinked_store, PATH, &mut unlinked_state, &unlinked_app, how), Ok(Synced::Deferred), "{how:?}");
        }
        assert_eq!(unlinked_app.local(), b"a");
        app.cannot_check.set(false);
        assert!(matches!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Merged(_))));
    }

    #[test]
    fn a_locked_app_defers_the_merge_and_loses_nothing() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"a\nc");
        app.save(b"a\nb");
        app.locked.set(true);
        let before = state.clone();
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Deferred));
        assert_eq!(state, before);
        assert_eq!((app.local(), store.bytes(PATH).unwrap()), (b"a\nb".to_vec(), b"a\nc".to_vec()));
        app.locked.set(false);
        assert!(matches!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Merged(_))));
    }

    #[test]
    fn an_upload_that_fails_after_a_merge_is_owed_still() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"a\nc");
        app.save(b"a\nb");
        store.fail(Op::Put, Kind::Offline);
        assert_eq!(sync_file(&store, PATH, &mut state, &app).unwrap_err().kind, Kind::Offline);
        assert_eq!(app.local(), b"a\nb\nc", "the merge is saved");
        assert_eq!(state.mark, None, "the local file holds what the store lacks");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded));
        assert_eq!(store.bytes(PATH).unwrap(), b"a\nb\nc");
        assert_eq!(app.merges.get(), 1);
    }

    #[test]
    fn linking_to_a_different_file_is_the_persons_choice() {
        for (how, local, remote) in [(Link::KeepLocal, "a", "a"), (Link::UseRemote, "c", "c"), (Link::Merge, "a\nc", "a\nc")] {
            let (store, app, mut state) = unlinked(b"a", Some(b"c"));
            assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Differs), "{how:?}");
            assert_eq!(state, FileState::default());
            link_file(&store, PATH, &mut state, &app, how).unwrap();
            assert_eq!((app.local(), store.bytes(PATH).unwrap()), (local.as_bytes().to_vec(), remote.as_bytes().to_vec()), "{how:?}");
            assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing), "{how:?}");
        }
    }

    #[test]
    fn equal_files_link_by_themselves() {
        let (store, app, mut state) = unlinked(b"a", Some(b"a"));
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing));
        assert!(state.hash.is_some());
        assert!(store.writes().is_empty());
    }

    #[test]
    fn keeping_the_local_file_never_overwrites_a_write_the_person_did_not_see() {
        let (store, app, mut state) = unlinked(b"a", Some(b"c"));
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Differs));
        let store = Rc::new(store);
        let other = store.clone();
        app.meanwhile.replace(Some(Box::new(move || other.plant(PATH, b"d"))));
        assert_eq!(link_file(&*store, PATH, &mut state, &app, Link::KeepLocal).unwrap_err().kind, Kind::Changed);
        assert_eq!(store.bytes(PATH).unwrap(), b"d");
    }

    #[test]
    fn a_remote_file_that_is_gone_is_the_persons_question() {
        let (store, app, mut state) = linked(b"a");
        store.delete(PATH, Precondition::None).unwrap();
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Missing));
        assert_eq!(link_file(&store, PATH, &mut state, &app, Link::UseRemote).unwrap_err().kind, Kind::NotFound);
        assert_eq!(link_file(&store, PATH, &mut state, &app, Link::KeepLocal), Ok(Synced::Uploaded));
        assert_eq!(store.bytes(PATH).unwrap(), b"a");
    }

    /// A pass or a link stops at several files of the name, and neither side
    /// nor what is remembered of the file moves.
    fn stops_at_several(store: &FakeStore, app: &App, state: &mut FileState, run: impl Fn(&mut FileState) -> Result<Synced, StoreError>) {
        let before = (app.local(), store.copies(PATH).unwrap(), store.writes(), state.clone());
        let stopped = run(state).unwrap_err();
        assert_eq!(stopped.kind, Kind::Data);
        assert!(stopped.message.contains("The fake store") && stopped.message.contains(PATH), "{}", stopped.message);
        assert_eq!((app.local(), store.copies(PATH).unwrap(), store.writes(), state.clone()), before);
    }

    #[test]
    fn two_first_uploads_that_both_stand_stop_the_next_pass() {
        // This device linked its file; the other's older one shows only now.
        let (store, app, mut state) = linked(b"b");
        store.plant_older(PATH, b"a");
        stops_at_several(&store, &app, &mut state, |state| sync_file(&store, PATH, state, &app));
        app.save(b"b\nc");
        stops_at_several(&store, &app, &mut state, |state| sync_file(&store, PATH, state, &app));
        assert_eq!((app.verified.get(), app.merges.get()), (0, 0));
    }

    #[test]
    fn an_older_file_restored_never_replaces_the_newer_content() {
        let (store, app, mut state) = linked(b"a");
        store.delete(PATH, Precondition::None).unwrap();
        app.save(b"a\nb");
        assert_eq!(link_file(&store, PATH, &mut state, &app, Link::KeepLocal), Ok(Synced::Uploaded));
        store.plant_older(PATH, b"a");
        stops_at_several(&store, &app, &mut state, |state| sync_file(&store, PATH, state, &app));
    }

    #[test]
    fn linking_stops_at_several_files_whatever_the_choice() {
        for local in [b"a", b"c"] {
            let (store, app, mut state) = unlinked(local, Some(b"b"));
            store.plant_older(PATH, b"a");
            stops_at_several(&store, &app, &mut state, |state| sync_file(&store, PATH, state, &app));
            for how in [Link::Merge, Link::UseRemote, Link::KeepLocal] {
                stops_at_several(&store, &app, &mut state, |state| link_file(&store, PATH, state, &app, how));
            }
        }
    }

    #[test]
    fn an_app_brings_several_files_together_and_goes_on() {
        // What shows once the app has deleted the name: nothing; the oldest
        // file, as the delete was cut short; another device's first upload.
        for (left, merged) in [(None, "a\nb"), (Some("a"), "a\nb"), (Some("c"), "a\nb\nc")] {
            let (store, app, _) = linked(b"b");
            store.plant_older(PATH, b"a");
            let copies = store.copies(PATH).unwrap();
            assert_eq!(copies, [b"a", b"b"], "the one read by name first");
            app.save(&copies.join(&b'\n'));
            // `forget_file`.
            let mut state = FileState::default();
            store.delete(PATH, Precondition::None).unwrap();
            if let Some(left) = left {
                store.plant(PATH, left.as_bytes());
            }
            link_file(&store, PATH, &mut state, &app, Link::Merge).unwrap();
            assert_eq!(store.copies(PATH).unwrap(), [merged.as_bytes()], "{left:?}");
            assert_eq!(app.local(), merged.as_bytes(), "{left:?}");
            assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing));
        }
    }

    #[test]
    fn a_forgotten_file_is_never_replaced_by_what_a_cut_short_delete_left() {
        // The person keeps the younger file, the one this device holds already.
        let (store, app, _) = linked(b"b");
        store.plant(PATH, b"a");
        let mut forgotten = FileState::default();
        assert_eq!(sync_file(&store, PATH, &mut forgotten, &app), Ok(Synced::Differs));
        assert_eq!(app.local(), b"b");
    }

    #[test]
    fn a_weak_tag_right_after_a_write_is_the_same_file() {
        let (store, app, mut state) = unlinked(b"a", None);
        store.weak_tags_after_writes();
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded));
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing), "not taken for another device's write");
        app.save(b"a
b");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded));
    }

    #[test]
    fn a_store_without_conditions_cannot_hold_the_file() {
        let (store, app, mut state) = unlinked(b"a", Some(b"a"));
        store.without_conditions();
        assert_eq!(sync_file(&store, PATH, &mut state, &app).unwrap_err().kind, Kind::Unsupported);
        assert_eq!(state, FileState::default(), "not even equal files are linked");
    }

    #[test]
    fn the_persons_save_during_a_download_or_a_merge_is_never_replaced() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"a\nc");
        app.saved_meanwhile.replace(Some(b"a\nb".to_vec()));
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Merged(serde_json::json!({ "lines": 3 }))), "the save is merged instead");
        assert_eq!((app.local(), store.bytes(PATH).unwrap()), (b"a\nb\nc".to_vec(), b"a\nb\nc".to_vec()));
        store.plant(PATH, b"a\nb\nc\nd");
        app.save(b"a\nb\nc\ne");
        app.saved_meanwhile.replace(Some(b"a\nb\nc\ne\nf".to_vec()));
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Merged(serde_json::json!({ "lines": 6 }))));
        assert_eq!(app.local(), b"a\nb\nc\nd\ne\nf", "the save during the merge is merged in the next turn");
        assert_eq!(store.bytes(PATH).unwrap(), app.local());
    }

    #[test]
    fn a_file_the_store_names_unchanged_is_not_read() {
        let (store, app, mut state) = linked(b"a");
        assert_eq!(unchanged(&store, PATH, &state, &app), Ok(true));
        app.save(b"a\nb");
        assert_eq!(unchanged(&store, PATH, &state, &app), Ok(false), "a local change is uploaded after a read");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded));
        store.plant(PATH, b"a\nb\nc");
        assert_eq!(unchanged(&store, PATH, &state, &app), Ok(false), "another revision is read");
    }

    #[test]
    fn a_refused_file_the_store_names_unchanged_is_not_read() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"bad file");
        assert_eq!(sync_file(&store, PATH, &mut state, &app).unwrap_err().message, "Not a file of this app.");
        let reads = store.reads();
        app.save(b"a\nb");
        let refused = unchanged(&store, PATH, &state, &app).unwrap_err();
        assert_eq!((refused.kind, refused.message.as_str()), (Kind::Data, "Not a file of this app."), "a local change waits too");
        assert_eq!(store.reads(), reads);
        store.plant(PATH, b"bad file");
        assert_eq!(unchanged(&store, PATH, &state, &app), Ok(false), "another revision is read");
        assert_eq!(sync_file(&store, PATH, &mut state, &app).unwrap_err().message, "Not a file of this app.");
        assert_eq!(app.verified.get(), 1, "the same bytes are not checked again");
        assert!(unchanged(&store, PATH, &state, &app).is_err(), "the tag of that read is kept");
        // As after a weak tag, a start or `sync_now`.
        state.revision = None;
        assert_eq!(unchanged(&store, PATH, &state, &app), Ok(false), "no strong tag: read");
    }

    #[test]
    fn the_revision_is_never_saved() {
        let state = FileState { hash: Some("ab".into()), mark: Some("7".into()), revision: Some(Revision::Strong("\"1\"".into())), ..FileState::default() };
        assert_eq!(serde_json::to_value(&state).unwrap(), serde_json::json!({ "hash": "ab", "mark": "7" }));
    }

    #[test]
    fn a_weak_tag_is_never_trusted_to_skip_a_read() {
        let (store, app, mut state) = unlinked(b"a", None);
        store.weak_tags_after_writes();
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded));
        assert_eq!(state.revision, None);
        assert_eq!(unchanged(&store, PATH, &state, &app), Ok(false));
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing));
        assert!(matches!(state.revision, Some(Revision::Strong(_))), "the settled tag is kept");
        assert_eq!(unchanged(&store, PATH, &state, &app), Ok(true));
    }

    #[test]
    fn the_state_keeps_its_shape() {
        let state = FileState { hash: Some("ab".into()), mark: Some("7".into()), refused: Some("cd".into()), reason: Some("Not ours.".into()), revision: None };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json, serde_json::json!({ "hash": "ab", "mark": "7", "refused": "cd", "reason": "Not ours." }));
        assert_eq!(serde_json::from_value::<FileState>(json).unwrap(), state);
        assert_eq!(serde_json::to_value(FileState::default()).unwrap(), serde_json::json!({}));
        let before_reasons: FileState = serde_json::from_value(serde_json::json!({ "hash": "ab", "refused": "cd" })).unwrap();
        assert_eq!((before_reasons.refused.as_deref(), before_reasons.reason), (Some("cd"), None));
    }
}
