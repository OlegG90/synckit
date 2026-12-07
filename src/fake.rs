//! A store in memory for tests (spec §9): every class and the engine run
//! against it, with the faults a real store shows given on demand.

use crate::error::{Kind, StoreError};
use crate::store::{Caps, Conditional, Entry, Precondition, Quota, Revision, Store};
use std::collections::BTreeMap;
use std::sync::Mutex;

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
pub struct FakeStore {
    files: Mutex<BTreeMap<String, (Vec<u8>, u64)>>,
    faults: Mutex<Vec<(Op, StoreError)>>,
    /// Files the next listing names, as if another device deleted them
    /// right after it.
    vanish: Mutex<Vec<String>>,
    /// Every write and delete that reached the files.
    writes: Mutex<Vec<String>>,
    next: Mutex<u64>,
}

impl FakeStore {
    pub fn new() -> FakeStore {
        FakeStore::default()
    }

    /// The next call of `op` fails with `kind`.
    pub fn fail(&self, op: Op, kind: Kind) {
        self.faults.lock().unwrap().push((op, StoreError::new(kind, format!("{op:?} failed: {kind:?}"))));
    }

    /// The next listing still names `path`, but the file is gone after it.
    pub fn vanish_after_listing(&self, path: &str) {
        self.vanish.lock().unwrap().push(path.to_string());
    }

    /// Puts bytes in as another device would, with no condition and no fault.
    pub fn plant(&self, path: &str, bytes: &[u8]) {
        let revision = self.bump();
        self.files.lock().unwrap().insert(path.to_string(), (bytes.to_vec(), revision));
    }

    /// The bytes of a file, if it is there.
    pub fn bytes(&self, path: &str) -> Option<Vec<u8>> {
        self.files.lock().unwrap().get(path).map(|(bytes, _)| bytes.clone())
    }

    /// The paths written or deleted so far, in order.
    pub fn writes(&self) -> Vec<String> {
        self.writes.lock().unwrap().clone()
    }

    fn bump(&self) -> u64 {
        let mut next = self.next.lock().unwrap();
        *next += 1;
        *next
    }

    fn fault(&self, op: Op) -> Result<(), StoreError> {
        let mut faults = self.faults.lock().unwrap();
        match faults.iter().position(|(o, _)| *o == op) {
            Some(i) => Err(faults.remove(i).1),
            None => Ok(()),
        }
    }

    /// Checks `when` against the file as it is now.
    fn check(&self, path: &str, when: &Precondition) -> Result<(), StoreError> {
        let have = self.files.lock().unwrap().get(path).map(|(_, revision)| tag(*revision));
        let holds = match when {
            Precondition::None => true,
            Precondition::IfAbsent => have.is_none(),
            Precondition::IfMatch(revision) => have.as_ref() == Some(revision),
        };
        if holds {
            Ok(())
        } else {
            Err(StoreError::new(Kind::Changed, format!("{path} changed in the fake store")))
        }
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
        Caps { conditional: Conditional::Atomic, quota: false, needs_network: false }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        self.fault(Op::List)?;
        let prefix = if dir.is_empty() { String::new() } else { format!("{}/", dir.trim_end_matches('/')) };
        let entries = self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(path, (bytes, revision))| {
                let name = path.strip_prefix(&prefix)?;
                (!name.contains('/')).then(|| Entry { name: name.to_string(), revision: Some(tag(*revision)), size: bytes.len() as u64 })
            })
            .collect();
        let mut files = self.files.lock().unwrap();
        for path in self.vanish.lock().unwrap().drain(..) {
            files.remove(&path);
        }
        Ok(entries)
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        self.fault(Op::Get)?;
        match self.files.lock().unwrap().get(path) {
            Some((bytes, revision)) => Ok((bytes.clone(), tag(*revision))),
            None => Err(StoreError::not_found(format!("{path} is not in the fake store"))),
        }
    }

    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        self.fault(Op::Put)?;
        self.check(path, &when)?;
        let revision = self.bump();
        self.files.lock().unwrap().insert(path.to_string(), (data.to_vec(), revision));
        self.writes.lock().unwrap().push(path.to_string());
        Ok(tag(revision))
    }

    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError> {
        self.fault(Op::Delete)?;
        self.check(path, &when)?;
        self.files.lock().unwrap().remove(path);
        self.writes.lock().unwrap().push(path.to_string());
        Ok(())
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        Ok(None)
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
}
