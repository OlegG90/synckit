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
//! refused file the store names by the strong tag it had when it was read. An
//! upload is conditional on the revision the pass read, so another device's
//! write in between is never overwritten.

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
    /// A remote file the app's `verify` refused: it is not taken, and never
    /// written over, until it changes or the person asks for it to be
    /// checked again (`sync_now`).
    #[serde(flatten)]
    pub refused: Option<Refusal>,
    /// The store's strong tag of the remote file at the last sync: a pass
    /// that finds it unchanged, with the local file unchanged too, reads
    /// nothing. A weak tag can name two versions, so it is never kept. It
    /// lives in memory only: the first pass after a start reads the file.
    #[serde(skip)]
    pub revision: Option<Revision>,
}

impl FileState {
    /// Both sides equal: the remote file with this hash and revision, the
    /// local one with this mark.
    fn synced(hash: String, mark: String, revision: Revision) -> FileState {
        FileState { hash: Some(hash), mark: Some(mark), refused: None, revision: trusted(revision) }
    }

    /// Takes the refusal `kept` holds now in place of the one a pass that
    /// started from `before` left, unless the pass refused another file or
    /// lifted it: a refusal forgotten meanwhile (`sync_now`) stays forgotten.
    /// The tag the pass read the refused file under goes with it.
    pub(crate) fn keep_refusal(&mut self, before: &FileState, kept: &FileState) {
        let hash = |state: &FileState| state.refused.as_ref().map(|r| r.hash.clone());
        if hash(self) != hash(before) {
            return;
        }
        let tag = self.refused.take().map(|r| r.revision);
        self.refused = kept.refused.clone().filter(|r| Some(&r.hash) == hash(before).as_ref());
        if let (Some(refusal), Some(tag)) = (self.refused.as_mut(), tag) {
            refusal.revision = tag;
        }
    }

    /// Whether `synckit.json` holds the same for both: revisions live in
    /// memory only. The fields it holds are the ones serde saves.
    pub(crate) fn saved_alike(&self, other: &FileState) -> bool {
        let saved = |f: &FileState| (f.hash.clone(), f.mark.clone(), f.refused.as_ref().map(|r| (r.hash.clone(), r.reason.clone())));
        saved(self) == saved(other)
    }
}

/// A remote file the app's `verify` refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Refusal {
    /// The refused file's SHA-256, hex.
    #[serde(rename = "refused")]
    pub hash: String,
    /// Why, in the app's words: every pass that meets the refusal fails with
    /// it. `None` in a state file from before reasons were kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The store's strong tag of the refused file, from the read that `verify`
    /// or a later pass saw: while the store names the file so, a pass reads
    /// nothing. In memory only, like `FileState::revision`.
    #[serde(skip)]
    pub revision: Option<Revision>,
}

impl Refusal {
    /// The failure of a pass that meets this refusal.
    fn error(&self) -> StoreError {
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
/// it changes or the person asks for it to be checked again. A store without
/// conditional writes is `Unsupported`.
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
/// since the person chose without seeing it.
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
    match how {
        Link::KeepLocal => upload(store, path, state, hooks, Precondition::IfMatch(remote.revision)),
        Link::UseRemote => {
            let local = hooks.read_local().map_err(StoreError::other)?;
            download(state, hooks, remote, &local.mark)
        }
        Link::Merge => match merge(store, path, state, hooks, remote) {
            // Linked by now: the next turns are a pass's.
            Err(e) if e.kind == Kind::Changed => sync_file(store, path, state, hooks),
            merged => merged,
        },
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
/// write. A linked file refused under the tag the store still names fails
/// with the refusal, whatever the local file did: it is never written over,
/// so a local change waits for it.
pub(crate) fn unchanged(store: &dyn Store, path: &str, state: &FileState, hooks: &dyn FileHooks) -> Result<bool, StoreError> {
    if let Some(refusal) = &state.refused {
        // A file not linked yet is the person's question (`Differs`), refused or not.
        if state.hash.is_some() && refusal.revision.is_some() && store.revision(path)? == refusal.revision {
            return Err(refusal.error());
        }
        return Ok(false);
    }
    let (Some(kept), Some(mark)) = (&state.revision, &state.mark) else {
        return Ok(false);
    };
    Ok(!hooks.local_changed_since(mark) && store.revision(path)?.as_ref() == Some(kept))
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
        Some(mark) if !local_changed => download(state, hooks, remote, &mark),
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
    // The tag comes from the read of these bytes, so it names exactly what was refused.
    let tag = trusted(remote.revision.clone());
    if let Some(refusal) = state.refused.as_mut().filter(|r| r.hash == remote.hash) {
        refusal.revision = tag;
        return Err(refusal.error());
    }
    match hooks.verify(&remote.bytes) {
        Verdict::Accept => Ok(true),
        Verdict::Defer => Ok(false),
        Verdict::Refuse(why) => {
            let refusal = Refusal { hash: remote.hash.clone(), reason: Some(why), revision: tag };
            let failed = refusal.error();
            state.refused = Some(refusal);
            Err(failed)
        }
    }
}

/// Replaces the local file, still at `mark`, with a verified remote one.
fn download(state: &mut FileState, hooks: &dyn FileHooks, remote: Remote, mark: &str) -> Result<Synced, StoreError> {
    let mark = replace_local(hooks, &remote.bytes, mark)?;
    *state = FileState::synced(remote.hash, mark, remote.revision);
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
    let mark = replace_local(hooks, &merged, &local.mark)?;
    // The remote file is in the local one now, and the local one holds what the store lacks.
    *state = FileState { hash: Some(remote.hash), mark: None, refused: None, revision: None };
    put(store, path, state, Local { bytes: merged, mark }, Precondition::IfMatch(remote.revision))?;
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
        /// The app cannot check a remote file now.
        cannot_check: Cell<bool>,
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
            self.save(bytes);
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
    }

    #[test]
    fn a_refused_file_without_a_strong_tag_is_read() {
        let (store, app, mut state) = linked(b"a");
        store.plant(PATH, b"bad file");
        assert_eq!(sync_file(&store, PATH, &mut state, &app).unwrap_err().kind, Kind::Data);
        // As after a weak tag, a start or `sync_now`.
        state.refused.as_mut().unwrap().revision = None;
        assert_eq!(unchanged(&store, PATH, &state, &app), Ok(false));
    }

    #[test]
    fn a_refusal_forgotten_during_a_pass_stays_forgotten_and_a_kept_one_takes_the_passs_tag() {
        let refusal = |revision: Option<&str>| Refusal { hash: "cd".into(), reason: Some("Not ours.".into()), revision: revision.map(|r| Revision::Strong(r.into())) };
        let refused = |revision| FileState { hash: Some("ab".into()), refused: Some(refusal(revision)), ..FileState::default() };
        let before = refused(Some("1"));
        let mut failed = before.clone();
        failed.keep_refusal(&before, &FileState { hash: Some("ab".into()), ..FileState::default() });
        assert_eq!(failed.refused, None, "sync_now forgot it while the pass failed after a stat");
        let mut read = refused(Some("2"));
        read.keep_refusal(&before, &before);
        assert_eq!(read.refused, Some(refusal(Some("2"))), "the tag of the pass's read");
        let mut weak = refused(None);
        weak.keep_refusal(&before, &before);
        assert_eq!(weak.refused, Some(refusal(None)), "a read under a weak tag drops the strong one");
        let mut lifted = FileState { hash: Some("ef".into()), ..FileState::default() };
        lifted.keep_refusal(&before, &before);
        assert_eq!(lifted.refused, None, "a pass that took a new file lifted it");
    }

    #[test]
    fn the_revision_is_never_saved() {
        let state = FileState { hash: Some("ab".into()), mark: Some("7".into()), refused: None, revision: Some(Revision::Strong("\"1\"".into())) };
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
        let refusal = Refusal { hash: "cd".into(), reason: Some("Not ours.".into()), revision: Some(Revision::Strong("\"2\"".into())) };
        let state = FileState { hash: Some("ab".into()), mark: Some("7".into()), refused: Some(refusal), revision: None };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json, serde_json::json!({ "hash": "ab", "mark": "7", "refused": "cd", "reason": "Not ours." }));
        let read = serde_json::from_value::<FileState>(json).unwrap();
        assert!(read.saved_alike(&state) && read.refused.unwrap().revision.is_none(), "the tag is never saved");
        assert_eq!(serde_json::to_value(FileState::default()).unwrap(), serde_json::json!({}));
        let before_reasons: FileState = serde_json::from_value(serde_json::json!({ "hash": "ab", "refused": "cd" })).unwrap();
        assert_eq!(before_reasons.refused, Some(Refusal { hash: "cd".into(), reason: None, revision: None }));
        assert_eq!(serde_json::from_value::<FileState>(serde_json::json!({ "hash": "ab" })).unwrap().refused, None);
    }
}
