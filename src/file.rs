//! Class A (spec §6.1): one file kept equal with the store that holds it,
//! merged by the app when both sides changed. SyncKit remembers, per store,
//! the remote revision of the last sync and the app's mark of the local file
//! then; every pass decides from those whether to do nothing, upload,
//! download or merge. A dataset of this class syncs with one store.

use crate::error::{Kind, StoreError};
use crate::store::{Precondition, Revision, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How many times a pass starts again from its decision when another device
/// wrote in between, before it gives up as `Changed` until the next pass.
const MAX_TURNS: usize = 5;

/// What SyncKit remembers of a file and one store (kept in `synckit.json`
/// by `Engine::keep_file_state`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    /// The store's revision of the file at the last sync; `None` until the
    /// file is linked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    /// The app's mark of the local file at the last sync; `None` when the
    /// local file holds what the store lacks (a merge not uploaded yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<String>,
    /// A remote revision the app's `verify` refused: it is not downloaded
    /// again, and never written over, until it changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<Revision>,
}

/// The local file as the app reads it, with the app's mark of this version
/// (a hash, a modification time, a counter: anything `local_changed_since`
/// can compare against).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Local {
    pub bytes: Vec<u8>,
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
/// the person.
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
    /// merge), and gives the mark of the version it saved.
    fn replace_local(&self, bytes: &[u8]) -> Result<String, String>;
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
    /// Replace the remote file with the local one.
    KeepLocal,
}

/// Runs one pass for the file at `path` in `store` (spec §6.1), updating
/// `state` as it goes. Whatever it returns, the caller keeps `state` after
/// it (`Engine::keep_file_state`): a pass that fails half way still moved it.
///
/// A file not linked yet is uploaded when the store has none, linked as it is
/// when both sides are equal, and otherwise left for the person (`Differs`).
/// A remote file `verify` refuses fails as `Data`, now and on every pass until
/// it changes.
pub fn sync_file(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks) -> Result<Synced, StoreError> {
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
/// `UseRemote`, which fails as `NotFound`. A remote file written meanwhile by
/// another device fails as `Changed`, since the person chose without seeing it.
pub fn link_file(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks, how: Link) -> Result<Synced, StoreError> {
    let remote = match store.get(path) {
        Err(e) if e.kind == Kind::NotFound && how != Link::UseRemote => return upload(store, path, state, hooks, Precondition::IfAbsent),
        remote => remote?,
    };
    let (bytes, revision) = remote;
    match how {
        Link::KeepLocal => upload(store, path, state, hooks, Precondition::IfMatch(revision)),
        Link::UseRemote => {
            check(state, hooks, &bytes, &revision)?;
            download(state, hooks, &bytes, revision)
        }
        Link::Merge => {
            check(state, hooks, &bytes, &revision)?;
            match merge(store, path, state, hooks, &bytes, revision) {
                // Linked by now: the next turns are a pass's.
                Err(e) if e.kind == Kind::Changed => sync_file(store, path, state, hooks),
                merged => merged,
            }
        }
    }
}

/// One decision of a pass and what it leads to; `Changed` when another
/// device wrote in between.
fn turn(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks) -> Result<Synced, StoreError> {
    let remote = match store.get(path) {
        Err(e) if e.kind == Kind::NotFound => {
            return match state.revision {
                Some(_) => Ok(Synced::Missing),
                None => upload(store, path, state, hooks, Precondition::IfAbsent),
            };
        }
        remote => remote?,
    };
    let (bytes, revision) = remote;
    let Some(last) = state.revision.clone() else {
        let local = hooks.read_local().map_err(local_error)?;
        if local.bytes != bytes {
            return Ok(Synced::Differs);
        }
        *state = FileState { revision: Some(revision), mark: Some(local.mark), refused: None };
        return Ok(Synced::Nothing);
    };
    let local_changed = state.mark.as_deref().is_none_or(|mark| hooks.local_changed_since(mark));
    if same(&revision, &last) {
        return match local_changed {
            false => Ok(Synced::Nothing),
            true => upload(store, path, state, hooks, Precondition::IfMatch(last)),
        };
    }
    check(state, hooks, &bytes, &revision)?;
    match local_changed {
        false => download(state, hooks, &bytes, revision),
        true => merge(store, path, state, hooks, &bytes, revision),
    }
}

/// Sends the local file to the store under `when`.
fn upload(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks, when: Precondition) -> Result<Synced, StoreError> {
    let local = hooks.read_local().map_err(local_error)?;
    let revision = store.put(path, &local.bytes, when)?;
    *state = FileState { revision: Some(revision), mark: Some(local.mark), refused: None };
    Ok(Synced::Uploaded)
}

/// Refuses a remote file the app's `verify` refused, now or before.
fn check(state: &mut FileState, hooks: &dyn FileHooks, bytes: &[u8], revision: &Revision) -> Result<(), StoreError> {
    if state.refused.as_ref().is_some_and(|refused| same(refused, revision)) {
        return Err(StoreError::data("The file in the store was refused before and has not changed since."));
    }
    hooks.verify(bytes).map_err(|why| {
        state.refused = Some(revision.clone());
        StoreError::data(why)
    })
}

/// Replaces the local file with a verified remote one.
fn download(state: &mut FileState, hooks: &dyn FileHooks, bytes: &[u8], revision: Revision) -> Result<Synced, StoreError> {
    let mark = hooks.replace_local(bytes).map_err(local_error)?;
    *state = FileState { revision: Some(revision), mark: Some(mark), refused: None };
    Ok(Synced::Downloaded)
}

/// Merges a verified remote file into the local one, saves the merge and
/// uploads it against the revision it was merged with.
fn merge(store: &dyn Store, path: &str, state: &mut FileState, hooks: &dyn FileHooks, bytes: &[u8], revision: Revision) -> Result<Synced, StoreError> {
    let local = hooks.read_local().map_err(local_error)?;
    let (merged, report) = match hooks.merge(&local.bytes, bytes) {
        Merge::Done(merged, report) => (merged, report),
        Merge::Defer => return Ok(Synced::Deferred),
    };
    hooks.replace_local(&merged).map_err(local_error)?;
    // The remote file is in the local one now, and the local one holds what the store lacks.
    *state = FileState { revision: Some(revision.clone()), mark: None, refused: None };
    upload(store, path, state, hooks, Precondition::IfMatch(revision))?;
    Ok(Synced::Merged(report))
}

/// Whether two revisions name the same version: a weak tag and the strong
/// tag it settled into are the same (spec §4.2).
fn same(a: &Revision, b: &Revision) -> bool {
    match (a, b) {
        (Revision::Strong(a) | Revision::Weak(a), Revision::Strong(b) | Revision::Weak(b)) => a == b,
        (Revision::Hash(a), Revision::Hash(b)) => a == b,
        _ => false,
    }
}

/// A failure of the app's local file: tried again later.
fn local_error(why: String) -> StoreError {
    StoreError::other(why)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeStore, Op};
    use crate::store::{Caps, Entry, Quota};
    use std::cell::{Cell, RefCell};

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
            let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
            let mut lines: Vec<String> = text(local).lines().chain(text(remote).lines()).map(String::from).collect();
            lines.sort();
            lines.dedup();
            Merge::Done(lines.join("\n").into_bytes(), serde_json::json!({ "lines": lines.len() }))
        }

        fn replace_local(&self, bytes: &[u8]) -> Result<String, String> {
            self.save(bytes);
            Ok(self.saves.get().to_string())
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
        assert!(state.revision.is_some() && state.mark.is_some());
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
        let store = std::rc::Rc::new(store);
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
        assert!(state.revision.is_some());
        assert!(store.writes().is_empty());
    }

    #[test]
    fn keeping_the_local_file_never_overwrites_a_write_the_person_did_not_see() {
        let (store, app, mut state) = (FakeStore::new(), App::with(b"a"), FileState::default());
        store.plant(PATH, b"c");
        assert_eq!(sync_file(&store, PATH, &mut state, &app), Ok(Synced::Differs));
        let store = std::rc::Rc::new(store);
        let other = store.clone();
        app.meanwhile.replace(Some(Box::new(move || other.plant(PATH, b"d"))));
        assert_eq!(link_file(&*store, PATH, &mut state, &app, Link::KeepLocal).unwrap_err().kind, Kind::Changed);
        assert_eq!(store.bytes(PATH).unwrap(), b"d");
    }

    #[test]
    fn a_remote_file_that_is_gone_is_the_persons_question() {
        let (store, app, mut state) = linked(b"a");
        store.delete(PATH, crate::store::Precondition::None).unwrap();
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
        assert!(matches!(state.revision, Some(Revision::Weak(_))));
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
                Caps { conditional: crate::store::Conditional::None, ..self.0.caps() }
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
        assert_eq!(sync_file(&store, PATH, &mut state, &app).unwrap_err().kind, Kind::Unsupported);
    }

    #[test]
    fn the_state_keeps_its_shape() {
        let state = FileState { revision: Some(Revision::Strong("\"3\"".into())), mark: Some("7".into()), refused: Some(Revision::Hash("ab".into())) };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json, serde_json::json!({ "revision": { "strong": "\"3\"" }, "mark": "7", "refused": { "hash": "ab" } }));
        assert_eq!(serde_json::from_value::<FileState>(json).unwrap(), state);
        assert_eq!(serde_json::to_value(FileState::default()).unwrap(), serde_json::json!({}));
    }
}
