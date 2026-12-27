//! A store in memory for tests (spec §9): every class and the engine run
//! against it, with the faults a real store shows given on demand.

use crate::error::{Kind, StoreError};
use crate::store::{Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

/// What a fault waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    List,
    Get,
    Put,
    Delete,
}

/// A store that keeps its files in memory and compares revisions itself, as
/// a WebDAV server does. A fault given with `fail` answers the next call of
/// its kind instead of the store; the rest go on as usual.
#[derive(Default)]
pub struct FakeStore(Mutex<State>);

#[derive(Default)]
struct State {
    /// Each file's bytes and revision.
    files: BTreeMap<String, (Vec<u8>, u64)>,
    /// The younger files of a name that has several, as on Google Drive: no
    /// read or write by name reaches them.
    younger: BTreeMap<String, Vec<Vec<u8>>>,
    /// When a file was last modified, where a test said so.
    modified: BTreeMap<String, SystemTime>,
    faults: Vec<(Op, StoreError)>,
    /// Files the next listing names, as if another device deleted them
    /// right after it.
    vanish: Vec<String>,
    /// Files the next listing does not name yet, though they are there.
    unlisted: Vec<String>,
    /// Every write and delete that reached the files.
    writes: Vec<String>,
    /// How many files were read.
    reads: usize,
    /// The last revision given.
    revision: u64,
    /// A write answers with a weak tag, as Apache does for a file under a
    /// second old.
    weak_tags: bool,
    /// The store writes without conditions (`Conditional::None`).
    unconditional: bool,
}

impl State {
    /// Stores bytes at a new revision.
    fn insert(&mut self, path: &str, bytes: &[u8]) -> u64 {
        self.revision += 1;
        self.modified.remove(path);
        self.files.insert(path.to_string(), (bytes.to_vec(), self.revision));
        self.revision
    }

    /// Answers a call of `op` with the first fault waiting for it.
    fn fault(&mut self, op: Op) -> Result<(), StoreError> {
        match self.faults.iter().position(|(o, _)| *o == op) {
            Some(i) => Err(self.faults.remove(i).1),
            None => Ok(()),
        }
    }

    /// Checks `when` against the file as it is now.
    fn check(&self, path: &str, when: &Precondition) -> Result<(), StoreError> {
        let have = self.files.get(path).map(|(_, revision)| tag(*revision));
        let holds = match when {
            Precondition::None => true,
            _ if self.unconditional => return Err(StoreError::unsupported("The fake store writes without conditions.")),
            Precondition::IfAbsent => have.is_none(),
            // A weak tag is written against once it is strong, as the WebDAV store does.
            Precondition::IfMatch(Revision::Weak(tag)) => have == Some(Revision::Strong(tag.clone())),
            Precondition::IfMatch(revision) => have.as_ref() == Some(revision),
        };
        if holds {
            Ok(())
        } else {
            Err(StoreError::new(Kind::Changed, format!("{path} changed in the fake store")))
        }
    }
}

impl FakeStore {
    /// An empty store with no faults waiting.
    pub fn new() -> FakeStore {
        FakeStore::default()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// The next call of `op` fails with `kind`.
    pub fn fail(&self, op: Op, kind: Kind) {
        self.state().faults.push((op, StoreError::new(kind, format!("{op:?} failed: {kind:?}"))));
    }

    /// The next listing, of any folder, still names `path`, but the file is
    /// gone after it.
    pub fn vanish_after_listing(&self, path: &str) {
        self.state().vanish.push(path.to_string());
    }

    /// The next listing, of any folder, leaves `path` out, as one that lags
    /// behind a write does.
    pub fn leave_out_of_listing(&self, path: &str) {
        self.state().unlisted.push(path.to_string());
    }

    /// Every write from now answers with a weak tag.
    pub fn weak_tags_after_writes(&self) {
        self.state().weak_tags = true;
    }

    /// The store writes without conditions from now: `IfMatch` and `IfAbsent`
    /// are `Unsupported`.
    pub fn without_conditions(&self) {
        self.state().unconditional = true;
    }

    /// Puts bytes in as another device would, with no condition and no fault.
    pub fn plant(&self, path: &str, bytes: &[u8]) {
        self.state().insert(path, bytes);
    }

    /// An older file of the same name shows, as Google Drive allows: the name
    /// means it from now, and the file there was is a younger one.
    pub fn plant_older(&self, path: &str, bytes: &[u8]) {
        let mut state = self.state();
        if let Some((younger, _)) = state.files.remove(path) {
            state.younger.entry(path.to_string()).or_default().insert(0, younger);
        }
        state.insert(path, bytes);
    }

    /// The store says the file was last modified then, until its next write.
    pub fn set_modified(&self, path: &str, time: SystemTime) {
        self.state().modified.insert(path.to_string(), time);
    }

    /// The bytes of a file, if it is there.
    pub fn bytes(&self, path: &str) -> Option<Vec<u8>> {
        self.state().files.get(path).map(|(bytes, _)| bytes.clone())
    }

    /// How many files were read so far.
    pub fn reads(&self) -> usize {
        self.state().reads
    }

    /// The paths written or deleted so far, in order.
    pub fn writes(&self) -> Vec<String> {
        self.state().writes.clone()
    }
}

/// The strong tag of a file's revision.
fn tag(revision: u64) -> Revision {
    Revision::Strong(format!("\"{revision}\""))
}

impl Store for FakeStore {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn label(&self) -> &'static str {
        "The fake store"
    }

    fn caps(&self) -> Caps {
        let conditional = if self.state().unconditional { Conditional::None } else { Conditional::Atomic };
        Caps { conditional, quota: false, needs_network: false }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        let mut state = self.state();
        state.fault(Op::List)?;
        let unlisted = std::mem::take(&mut state.unlisted);
        let prefix = if dir.is_empty() { String::new() } else { format!("{}/", dir.trim_end_matches('/')) };
        let entries = state
            .files
            .iter()
            .map(|(path, (bytes, revision))| (path, bytes, Some(tag(*revision))))
            .chain(state.younger.iter().flat_map(|(path, files)| files.iter().map(move |bytes| (path, bytes, None))))
            .filter(|(path, ..)| !unlisted.contains(path))
            .filter_map(|(path, bytes, revision)| {
                let name = path.strip_prefix(&prefix)?;
                (!name.contains('/')).then(|| Entry { name: name.to_string(), revision, size: bytes.len() as u64 })
            })
            .collect();
        for path in std::mem::take(&mut state.vanish) {
            state.files.remove(&path);
            state.younger.remove(&path);
        }
        Ok(entries)
    }

    fn revision(&self, path: &str) -> Result<Option<Revision>, StoreError> {
        Ok(self.state().files.get(path).map(|(_, revision)| tag(*revision)))
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        let mut state = self.state();
        state.fault(Op::Get)?;
        state.reads += 1;
        match state.files.get(path) {
            Some((bytes, revision)) => Ok((bytes.clone(), tag(*revision))),
            None => Err(StoreError::not_found(format!("{path} is not in the fake store"))),
        }
    }

    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        let mut state = self.state();
        state.fault(Op::Put)?;
        state.check(path, &when)?;
        let revision = state.insert(path, data);
        state.writes.push(path.to_string());
        match tag(revision) {
            Revision::Strong(tag) if state.weak_tags => Ok(Revision::Weak(tag)),
            revision => Ok(revision),
        }
    }

    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        let mut state = self.state();
        state.fault(Op::Delete)?;
        state.check(path, &when)?;
        // A condition names one version only: the others are unseen.
        if when != Precondition::None && state.younger.contains_key(path) {
            return Err(StoreError::new(Kind::Changed, format!("The fake store holds several files named {path}")));
        }
        state.files.remove(path);
        state.younger.remove(path);
        state.writes.push(path.to_string());
        Ok(())
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        Ok(None)
    }

    fn modified(&self, path: &str) -> Result<Option<SystemTime>, StoreError> {
        let state = self.state();
        Ok(state.modified.get(path).filter(|_| state.files.contains_key(path)).copied())
    }

    fn several(&self, path: &str) -> Result<bool, StoreError> {
        Ok(self.state().younger.contains_key(path))
    }

    fn copies(&self, path: &str) -> Result<Vec<Vec<u8>>, StoreError> {
        let state = self.state();
        let younger = state.younger.get(path).into_iter().flatten().cloned();
        Ok(state.files.get(path).map(|(bytes, _)| bytes.clone()).into_iter().chain(younger).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions_are_kept_and_faults_answer_once() {
        let store = FakeStore::new();
        let first = store.put("a", b"1", Precondition::IfAbsent).unwrap();
        assert_eq!(store.put("a", b"2", Precondition::IfAbsent).unwrap_err().kind, Kind::Changed);
        let second = store.put("a", b"2", Precondition::IfMatch(first.clone())).unwrap();
        assert_eq!(store.delete("a", Precondition::IfMatch(first)).unwrap_err().kind, Kind::Changed);
        store.fail(Op::Get, Kind::Offline);
        assert_eq!(store.get("a").unwrap_err().kind, Kind::Offline);
        assert_eq!(store.get("a").unwrap(), (b"2".to_vec(), second));
        store.put("dir/b", b"b", Precondition::None).unwrap();
        let names: Vec<String> = store.list("").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["a"], "files in the folder only");
        assert_eq!(store.list("dir").unwrap()[0].name, "b");
    }

    #[test]
    fn a_files_time_is_the_one_a_test_set() {
        let store = FakeStore::new();
        store.set_modified("a", SystemTime::UNIX_EPOCH);
        assert_eq!(store.modified("a"), Ok(None), "no such file");
        store.plant("a", b"1");
        assert_eq!(store.modified("a"), Ok(None), "not said");
        store.set_modified("a", SystemTime::UNIX_EPOCH);
        assert_eq!(store.modified("a"), Ok(Some(SystemTime::UNIX_EPOCH)));
    }
}
