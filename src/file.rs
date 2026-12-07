//! Class A (spec §6.1): one file kept equal with the store that holds it,
//! merged by the app when both sides changed. SyncKit remembers, per store,
//! the content hash of the remote file at the last sync and the app's mark of
//! the local file then; every pass reads the remote file and decides from
//! those whether to do nothing, upload, download or merge. A dataset of this
//! class syncs with one store.
//!
//! The remote file is told apart by its content, not by its tag: a pass reads
//! it anyway, and a weak tag (Apache's for a file under a second old) can name
//! two versions. An upload is conditional on the revision the pass just read,
//! so another device's write in between is never overwritten.

use crate::error::{Kind, StoreError};
use crate::store::{sha256_hex, Conditional, Precondition, Revision, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How many times a pass starts again from its decision when another device
/// or the person wrote in between, before it gives up as `Changed` until the
/// next pass.
const MAX_TURNS: usize = 5;

/// What SyncKit remembers of a file and one store (kept in `synckit.json`
/// by `Engine::keep_file_state`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    /// The SHA-256 of the remote file at the last sync, hex; `None` until the
    /// file is linked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// The app's mark of the local file at the last sync; `None` when the
    /// local file holds what the store lacks (a merge not uploaded yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<String>,
    /// The SHA-256 of a remote file the app's `verify` refused: it is not
    /// taken, and never written over, until it changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

impl FileState {
    /// Both sides equal: the remote file with this hash, the local one with this mark.
    fn synced(hash: String, mark: String) -> FileState {
        FileState { hash: Some(hash), mark: Some(mark), refused: None }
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
    /// Accepts a remote file before it may replace the local one; `Err` for a
    /// file that is not this dataset's, or cannot be read.
    fn verify(&self, remote: &[u8]) -> Result<(), String>;
    /// Merges the local and the remote file.
    fn merge(&self, local: &[u8], remote: &[u8]) -> Merge;
    /// Replaces the local file with these bytes (a verified download, or a
    /// merge) while it is still the version `mark` names, and gives the mark
    /// of the version it saved. `None`, saving nothing, when the person
    /// changed the file since: the pass decides again.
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
    /// Both sides changed and the app could not merge now.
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
/// it (`Engine::keep_file_state`): a pass that fails half way still moved it.
///
/// A file not linked yet is uploaded when the store has none, linked as it is
/// when both sides are equal, and otherwise left for the person (`Differs`).
/// A remote file `verify` refuses fails as `Data`, now and on every pass until
/// it changes. A store without conditional writes is `Unsupported`.
pub fn sync_file(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks) -> Result<Synced, StoreError> {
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
/// since the person chose without seeing it.
pub fn link_file(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks, how: Link) -> Result<Synced, StoreError> {
    conditional(store)?;
    let Some(remote) = read_remote(store, path)? else {
        if how == Link::UseRemote {
            return Err(StoreError::not_found(format!("{path} is not in {}", store.label().to_lowercase())));
        }
        return upload(store, path, state, hooks, Precondition::IfAbsent);
    };
    match how {
        Link::KeepLocal => upload(store, path, state, hooks, Precondition::IfMatch(remote.revision)),
        Link::UseRemote => {
            check(state, hooks, &remote)?;
            let local = hooks.read_local().map_err(StoreError::other)?;
            download(state, hooks, remote, &local.mark)
        }
        Link::Merge => {
            check(state, hooks, &remote)?;
            match merge(store, path, state, hooks, remote) {
                // Linked by now: the next turns are a pass's.
                Err(e) if e.kind == Kind::Changed => sync_file(store, path, state, hooks),
                merged => merged,
            }
        }
    }
}

/// Refuses a store that cannot write on a condition: class A never writes
/// over a version it has not seen.
fn conditional(store: &dyn Store) -> Result<(), StoreError> {
    match store.caps().conditional {
        Conditional::None => Err(StoreError::unsupported(format!("{} can't hold a file that is merged: it has no conditional writes yet.", store.label()))),
        _ => Ok(()),
    }
}

/// The remote file, or `None` when the store has no such file.
fn read_remote(store: &dyn Store, path: &str) -> Result<Option<Remote>, StoreError> {
    match store.get(path) {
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
        *state = FileState::synced(remote.hash, local.mark);
        return Ok(Synced::Nothing);
    };
    let local_changed = state.mark.as_deref().is_none_or(|mark| hooks.local_changed_since(mark));
    if remote.hash == *last {
        if !local_changed {
            return Ok(Synced::Nothing);
        }
        return upload(store, path, state, hooks, Precondition::IfMatch(remote.revision));
    }
    check(state, hooks, &remote)?;
    match &state.mark {
        Some(mark) if !local_changed => {
            let mark = mark.clone();
            download(state, hooks, remote, &mark)
        }
        _ => merge(store, path, state, hooks, remote),
    }
}

/// Sends the local file to the store under `when`.
fn upload(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks, when: Precondition) -> Result<Synced, StoreError> {
    let local = hooks.read_local().map_err(StoreError::other)?;
    store.put(path, &local.bytes, when)?;
    *state = FileState::synced(sha256_hex(&local.bytes), local.mark);
    Ok(Synced::Uploaded)
}

/// Refuses a remote file the app's `verify` refused, now or before.
fn check(state: &mut FileState, hooks: &dyn FileHooks, remote: &Remote) -> Result<(), StoreError> {
    if state.refused.as_ref() == Some(&remote.hash) {
        return Err(StoreError::data("The file in the store was refused before and has not changed since."));
    }
    hooks.verify(&remote.bytes).map_err(|why| {
        state.refused = Some(remote.hash.clone());
        StoreError::data(why)
    })
}

/// Replaces the local file, still at `mark`, with a verified remote one.
fn download(state: &mut FileState, hooks: &dyn FileHooks, remote: Remote, mark: &str) -> Result<Synced, StoreError> {
    let mark = replace_local(hooks, &remote.bytes, mark)?;
    *state = FileState::synced(remote.hash, mark);
    Ok(Synced::Downloaded)
}

/// Merges a verified remote file into the local one, saves the merge and
/// uploads it against the revision it was merged with.
fn merge(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks, remote: Remote) -> Result<Synced, StoreError> {
    let local = hooks.read_local().map_err(StoreError::other)?;
    let (merged, report) = match hooks.merge(&local.bytes, &remote.bytes) {
        Merge::Done(merged, report) => (merged, report),
        Merge::Defer => return Ok(Synced::Deferred),
    };
    replace_local(hooks, &merged, &local.mark)?;
    // The remote file is in the local one now, and the local one holds what the store lacks.
    *state = FileState { hash: Some(remote.hash), mark: None, refused: None };
    upload(store, path, state, hooks, Precondition::IfMatch(remote.revision))?;
    Ok(Synced::Merged(report))
}

/// The app's `replace_local`: `Changed` when the person saved meanwhile.
fn replace_local(hooks: &dyn FileHooks, bytes: &[u8], mark: &str) -> Result<String, StoreError> {
    hooks.replace_local(bytes, mark).map_err(StoreError::other)?.ok_or_else(|| StoreError::new(Kind::Changed, "The local file changed meanwhile."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeStore, Op};
    use crate::store::{Caps, Entry, Quota};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const PATH: &str = "vault/db.kdbx";

    /// An app's file: lines that merge as a sorted union. A file starting
    /// with `bad` is not this dataset's.
    #[derive(Default)]
    struct App {
        bytes: RefCell<Vec<u8>>,
        saves: Cell<u32>,
        locked: Cell<bool>,
        merges: Cell<u32>,
        verified: Cell<u32>,
        /// Run once when the local file is next read: another device writing meanwhile.
        meanwhile: RefCell<Option<Box<dyn FnOnce()>>>,
        /// Saved by the person while the next remote file is verified or merged.
        saved_meanwhile: RefCell<Option<Vec<u8>>>,
    }

    impl App {
        fn with(bytes: &[u8]) -> App {
            let app = App::default();
            app.bytes.replace(bytes.to_vec());
            app
        }

        /// The person saves the local file.
        fn save(&self, bytes: &[u8]) {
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
            Ok(Local { bytes: self.local(), mark: self.saves.get().to_string() })
        }

        fn local_changed_since(&self, mark: &str) -> bool {
            self.saves.get().to_string() != mark
        }

        fn verify(&self, remote: &[u8]) -> Result<(), String> {
            self.verified.set(self.verified.get() + 1);
            self.person_saves_meanwhile();
            if remote.starts_with(b"bad") {
                Err("Not a file of this app.".into())
            } else {
                Ok(())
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
            self.save(bytes);
            Ok(Some(self.saves.get().to_string()))
        }
    }

    /// A linked file: the store and the app both hold `bytes`.
    fn linked(bytes: &[u8]) -> (FakeStore, App, FileState) {
        let (store, app, mut state) = (FakeStore::new(), App::with(bytes), FileState::default());
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded));
        (store, app, state)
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
            let (store, app, mut state) = (FakeStore::new(), App::with(b"a"), FileState::default());
            store.plant(PATH, b"c");
            assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Differs), "{how:?}");
            assert_eq!(state, FileState::default());
            link_file(&store, PATH, &mut state, &app, how).unwrap();
            assert_eq!((app.local(), store.bytes(PATH).unwrap()), (local.as_bytes().to_vec(), remote.as_bytes().to_vec()), "{how:?}");
            assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing), "{how:?}");
        }
    }

    #[test]
    fn equal_files_link_by_themselves() {
        let (store, app, mut state) = (FakeStore::new(), App::with(b"a"), FileState::default());
        store.plant(PATH, b"a");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing));
        assert!(state.hash.is_some());
        assert!(store.writes().is_empty());
    }

    #[test]
    fn keeping_the_local_file_never_overwrites_a_write_the_person_did_not_see() {
        let (store, app, mut state) = (FakeStore::new(), App::with(b"a"), FileState::default());
        store.plant(PATH, b"c");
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

    /// The fake store, giving a weak tag for a write, as Apache does for a
    /// file under a second old.
    struct WeakAfterWrite(FakeStore);

    impl Store for WeakAfterWrite {
        fn id(&self) -> &'static str {
            self.0.id()
        }
        fn label(&self) -> &'static str {
            self.0.label()
        }
        fn caps(&self) -> Caps {
            self.0.caps()
        }
        fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
            self.0.list(dir)
        }
        fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
            self.0.get(path)
        }
        fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
            let when = match when {
                Precondition::IfMatch(Revision::Weak(tag)) => Precondition::IfMatch(Revision::Strong(tag)),
                when => when,
            };
            match self.0.put(path, data, when)? {
                Revision::Strong(tag) => Ok(Revision::Weak(tag)),
                revision => Ok(revision),
            }
        }
        fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
            self.0.delete(path, when)
        }
        fn quota(&self) -> Result<Option<Quota>, StoreError> {
            self.0.quota()
        }
    }

    #[test]
    fn a_weak_tag_right_after_a_write_is_the_same_file() {
        let (store, app, mut state) = (WeakAfterWrite(FakeStore::new()), App::with(b"a"), FileState::default());
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded));
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Nothing), "not taken for another device's write");
        app.save(b"a\nb");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Uploaded));
    }

    #[test]
    fn a_store_without_conditions_cannot_hold_the_file() {
        struct NoConditions(FakeStore);
        impl Store for NoConditions {
            fn id(&self) -> &'static str {
                "cloud"
            }
            fn label(&self) -> &'static str {
                "The cloud"
            }
            fn caps(&self) -> Caps {
                Caps { conditional: Conditional::None, ..self.0.caps() }
            }
            fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
                self.0.list(dir)
            }
            fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
                self.0.get(path)
            }
            fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
                match when {
                    Precondition::None => self.0.put(path, data, when),
                    _ => Err(StoreError::unsupported("no conditions")),
                }
            }
            fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
                self.0.delete(path, when)
            }
            fn quota(&self) -> Result<Option<Quota>, StoreError> {
                Ok(None)
            }
        }
        let (store, app, mut state) = (NoConditions(FakeStore::new()), App::with(b"a"), FileState::default());
        store.0.plant(PATH, b"a");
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
    fn the_state_keeps_its_shape() {
        let state = FileState { hash: Some("ab".into()), mark: Some("7".into()), refused: Some("cd".into()) };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json, serde_json::json!({ "hash": "ab", "mark": "7", "refused": "cd" }));
        assert_eq!(serde_json::from_value::<FileState>(json).unwrap(), state);
        assert_eq!(serde_json::to_value(FileState::default()).unwrap(), serde_json::json!({}));
    }
}
