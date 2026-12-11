//! The platform document (spec §4.6): one file the app reaches only by
//! reference, such as a document the person picked. It is read whole and
//! replaced in place; it cannot be renamed over and nothing can be written
//! beside it, so its revision is the hash of its content.

use crate::error::{Kind, StoreError};
use crate::store::{Caps, Conditional, Entry, Precondition, Quota, Revision, Store, MAX_FILE_BYTES};

/// A document the app reaches through its platform. The app picks the error
/// kinds (spec §4.6): `NotFound` when the document is gone, `SignIn` when
/// access to it was withdrawn, `Forbidden` when it may be read but not
/// written, `Offline` for a provider out of reach.
pub trait Document: Send + Sync {
    /// The content; `NotFound` when the document is gone.
    fn read(&self) -> Result<Vec<u8>, StoreError>;
    /// Replaces the content in place.
    fn replace(&self, bytes: &[u8]) -> Result<(), StoreError>;
}

/// A store of one file, `name`, held in a document. An empty document counts
/// as no file, as a document a picker just made is empty.
pub struct DocumentStore {
    document: Box<dyn Document>,
    name: String,
}

impl DocumentStore {
    /// The store over `document`, holding the one file `name` (a file name,
    /// in folders or not).
    pub fn new(document: impl Document + 'static, name: &str) -> DocumentStore {
        DocumentStore { document: Box::new(document), name: name.trim_matches('/').to_string() }
    }

    /// The content, `None` when the document is gone or empty. One bigger
    /// than a file may be is `Data`, once it was read.
    fn content(&self) -> Result<Option<Vec<u8>>, StoreError> {
        match self.document.read() {
            Ok(bytes) if bytes.len() as u64 > MAX_FILE_BYTES => Err(StoreError::data(format!("The document holding {} is bigger than a file may be", self.name))),
            Ok(bytes) => Ok(Some(bytes).filter(|bytes| !bytes.is_empty())),
            Err(e) if e.kind == Kind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether `path` names the document's file.
    fn holds(&self, path: &str) -> bool {
        path.trim_matches('/') == self.name
    }

    /// Replaces the content and reads it back. A replace a provider cut short
    /// (what is there is the start of `data`) is made once more; anything else
    /// read back is another program's write, `Changed`.
    fn replace_whole(&self, data: &[u8]) -> Result<(), StoreError> {
        for _ in 0..2 {
            self.document.replace(data)?;
            match self.document.read() {
                Ok(back) if back == data => return Ok(()),
                Ok(back) if data.starts_with(&back) => {}
                Ok(_) => return Err(self.changed()),
                Err(e) if e.kind == Kind::NotFound => return Err(self.changed()),
                Err(e) => return Err(e),
            }
        }
        Err(StoreError::data(format!("The document holding {} did not read back as written", self.name)))
    }

    /// Another write to the document came first.
    fn changed(&self) -> StoreError {
        StoreError::new(Kind::Changed, format!("The document holding {} changed meanwhile", self.name))
    }
}

impl Store for DocumentStore {
    fn id(&self) -> &'static str {
        "document"
    }

    fn label(&self) -> &'static str {
        "The document"
    }

    fn caps(&self) -> Caps {
        Caps { conditional: Conditional::ContentOnly, quota: false, needs_network: false }
    }

    /// The file, when `dir` is its folder and the document holds anything.
    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError> {
        let (folder, file) = self.name.rsplit_once('/').unwrap_or(("", &self.name));
        if dir.trim_matches('/') != folder {
            return Ok(Vec::new());
        }
        Ok(self.content()?.map(|bytes| Entry { name: file.to_string(), revision: Some(Revision::of_content(&bytes)), size: bytes.len() as u64 }).into_iter().collect())
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError> {
        let none = || StoreError::not_found(format!("The document holds no {path}"));
        if !self.holds(path) {
            return Err(none());
        }
        let bytes = self.content()?.ok_or_else(none)?;
        let revision = Revision::of_content(&bytes);
        Ok((bytes, revision))
    }

    /// Replaces the content in place when the condition holds on what the
    /// document holds right before: a write by another program in that
    /// moment is not caught, and a reader in the moment of the replace may
    /// see part of it. An empty file is `Unsupported`: it would read as none.
    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError> {
        if !self.holds(path) {
            return Err(StoreError::unsupported(format!("The document holds only {}, not {path}", self.name)));
        }
        if data.is_empty() {
            return Err(StoreError::unsupported("An empty file in a document can't be told from none."));
        }
        if let Precondition::IfMatch(revision) = &when {
            if !matches!(revision, Revision::Hash(_)) {
                return Err(StoreError::unsupported("A document is known by its content, not by tags."));
            }
        }
        // Only the answer is kept: the content goes before the replace.
        let now = self.content()?.map(|bytes| Revision::of_content(&bytes));
        let holds = match &when {
            Precondition::None => true,
            Precondition::IfAbsent => now.is_none(),
            Precondition::IfMatch(revision) => now.as_ref() == Some(revision),
        };
        if !holds {
            return Err(self.changed());
        }
        self.replace_whole(data)?;
        Ok(Revision::of_content(data))
    }

    fn delete(&self, _path: &str, _when: Precondition) -> Result<(), StoreError> {
        Err(StoreError::unsupported("The document is the person's: SyncKit never deletes it."))
    }

    fn quota(&self) -> Result<Option<Quota>, StoreError> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::tests::App;
    use crate::file::{sync_file, FileState, Synced};
    use std::sync::{Arc, Mutex};

    const NAME: &str = "vault/db.kdbx";

    /// A document in memory, shared with the test. `None` is a document gone.
    #[derive(Default)]
    struct Memory {
        content: Mutex<Option<Vec<u8>>>,
        /// How many of the next replaces keep only half the bytes.
        cut_short: Mutex<u32>,
        /// Written by another program right after the next replace.
        after_replace: Mutex<Option<Vec<u8>>>,
    }

    impl Memory {
        fn holding(bytes: &[u8]) -> Arc<Memory> {
            Arc::new(Memory { content: Mutex::new(Some(bytes.to_vec())), ..Memory::default() })
        }

        fn bytes(&self) -> Option<Vec<u8>> {
            self.content.lock().unwrap().clone()
        }

        fn set(&self, bytes: Option<&[u8]>) {
            *self.content.lock().unwrap() = bytes.map(<[u8]>::to_vec);
        }
    }

    impl Document for Arc<Memory> {
        fn read(&self) -> Result<Vec<u8>, StoreError> {
            self.bytes().ok_or_else(|| StoreError::not_found("gone"))
        }

        fn replace(&self, bytes: &[u8]) -> Result<(), StoreError> {
            let mut cut_short = self.cut_short.lock().unwrap();
            let kept = match *cut_short {
                0 => bytes,
                _ => &bytes[..bytes.len() / 2],
            };
            *cut_short = cut_short.saturating_sub(1);
            self.set(Some(kept));
            if let Some(theirs) = self.after_replace.lock().unwrap().take() {
                self.set(Some(&theirs));
            }
            Ok(())
        }
    }

    fn store(document: &Arc<Memory>) -> DocumentStore {
        DocumentStore::new(document.clone(), NAME)
    }

    #[test]
    fn one_file_by_its_content() {
        let document = Memory::holding(b"one");
        let store = store(&document);
        let (bytes, revision) = store.get(NAME).unwrap();
        assert_eq!((bytes.as_slice(), &revision), (&b"one"[..], &Revision::of_content(b"one")));
        assert_eq!(store.get("other").unwrap_err().kind, Kind::NotFound);
        assert_eq!(store.list("vault").unwrap()[0].name, "db.kdbx");
        assert!(store.list("").unwrap().is_empty());
        assert_eq!(store.put("other", b"x", Precondition::None).unwrap_err().kind, Kind::Unsupported);
        assert_eq!(store.put(NAME, b"x", Precondition::IfMatch(Revision::Strong("t".into()))).unwrap_err().kind, Kind::Unsupported);
        assert_eq!(store.put(NAME, b"", Precondition::None).unwrap_err().kind, Kind::Unsupported);
        assert_eq!(store.delete(NAME, Precondition::None).unwrap_err().kind, Kind::Unsupported);
        assert_eq!(store.revision(NAME).unwrap(), None);
        document.set(None);
        assert_eq!(store.get(NAME).unwrap_err().kind, Kind::NotFound);
        assert!(store.list("vault").unwrap().is_empty());
    }

    #[test]
    fn conditions_compare_the_content_and_an_empty_document_is_absent() {
        let document = Memory::holding(b"");
        let store = store(&document);
        assert_eq!(store.get(NAME).unwrap_err().kind, Kind::NotFound);
        let first = store.put(NAME, b"one", Precondition::IfAbsent).unwrap();
        assert_eq!(store.put(NAME, b"again", Precondition::IfAbsent).unwrap_err().kind, Kind::Changed);
        store.put(NAME, b"two", Precondition::IfMatch(first.clone())).unwrap();
        assert_eq!(store.put(NAME, b"three", Precondition::IfMatch(first)).unwrap_err().kind, Kind::Changed);
        assert_eq!(document.bytes().unwrap(), b"two");
    }

    #[test]
    fn a_replace_cut_short_once_is_made_again_and_twice_fails() {
        let document = Memory::holding(b"");
        let store = store(&document);
        *document.cut_short.lock().unwrap() = 1;
        store.put(NAME, b"one two", Precondition::IfAbsent).unwrap();
        assert_eq!(document.bytes().unwrap(), b"one two");
        *document.cut_short.lock().unwrap() = 2;
        assert_eq!(store.put(NAME, b"three four", Precondition::None).unwrap_err().kind, Kind::Data);
    }

    #[test]
    fn another_write_right_after_the_replace_is_changed_and_kept() {
        let document = Memory::holding(b"one");
        let store = store(&document);
        *document.after_replace.lock().unwrap() = Some(b"theirs".to_vec());
        assert_eq!(store.put(NAME, b"mine", Precondition::None).unwrap_err().kind, Kind::Changed);
        assert_eq!(document.bytes().unwrap(), b"theirs", "never replaced again over another program's write");
    }

    #[test]
    fn class_a_links_syncs_and_misses_a_document() {
        let document = Memory::holding(b"");
        let store = store(&document);
        let (app, mut state) = (App::with(b"a"), FileState::default());
        assert_eq!(sync_file(&store, NAME, &mut state, &app), Ok(Synced::Uploaded), "a fresh document is linked by the first upload");
        assert_eq!(document.bytes().unwrap(), b"a");
        app.save(b"a\nb");
        document.set(Some(b"a\nc"));
        assert!(matches!(sync_file(&store, NAME, &mut state, &app), Ok(Synced::Merged(_))));
        assert_eq!(document.bytes().unwrap(), b"a\nb\nc");
        *document.cut_short.lock().unwrap() = 1;
        app.save(b"a\nb\nc\nd");
        assert_eq!(sync_file(&store, NAME, &mut state, &app), Ok(Synced::Uploaded));
        assert_eq!(document.bytes().unwrap(), b"a\nb\nc\nd");
        document.set(None);
        assert_eq!(sync_file(&store, NAME, &mut state, &app), Ok(Synced::Missing));
    }

    #[test]
    fn class_a_merges_a_write_right_after_its_replace_and_stops_on_a_replace_cut_short_twice() {
        let document = Memory::holding(b"");
        let store = store(&document);
        let (app, mut state) = (App::with(b"a"), FileState::default());
        assert_eq!(sync_file(&store, NAME, &mut state, &app), Ok(Synced::Uploaded));
        app.save(b"a\nb");
        *document.after_replace.lock().unwrap() = Some(b"a\nc".to_vec());
        assert!(matches!(sync_file(&store, NAME, &mut state, &app), Ok(Synced::Merged(_))), "the other write is read and merged, not lost");
        assert_eq!(document.bytes().unwrap(), b"a\nb\nc");
        app.save(b"a\nb\nc\nd");
        *document.cut_short.lock().unwrap() = 2;
        assert_eq!(sync_file(&store, NAME, &mut state, &app).unwrap_err().kind, Kind::Data);
    }
}
