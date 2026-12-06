//! The data classes' files in a store (spec §6): where each device writes its
//! own file, how everyone's files merge, and blobs addressed by content. The
//! app's released files keep their names and shapes: a dataset's layout and
//! format come from the app (§6.5).

use crate::error::{Kind, StoreError};
use crate::store::{Precondition, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// The largest records file read (spec §8): a bigger one is not a dataset's.
pub const MAX_RECORDS_BYTES: u64 = 16 * 1024 * 1024;

/// Where a dataset's files are: `<prefix><device id><suffix>` per device, and
/// a legacy shared file earlier versions of the app wrote, read and never
/// written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub prefix: String,
    pub suffix: String,
    pub legacy: Option<String>,
}

impl Layout {
    /// SyncKit's own layout: `<dataset>-<device id>.json`.
    pub fn of(dataset: &str) -> Self {
        Layout { prefix: format!("{dataset}-"), suffix: ".json".into(), legacy: None }
    }

    /// This device's own file.
    pub fn own(&self, device: &str) -> String {
        format!("{}{device}{}", self.prefix, self.suffix)
    }

    /// Every device's file in a listing, in name order, then the legacy file
    /// when it is there. For a dataset whose files the app reads whole (a
    /// class D file per device).
    pub fn files(&self, listed: &[String]) -> Vec<String> {
        let mut names: Vec<String> = listed.iter().filter(|n| n.starts_with(&self.prefix) && n.ends_with(&self.suffix)).cloned().collect();
        names.sort();
        names.dedup();
        names.extend(self.legacy.iter().filter(|legacy| listed.contains(legacy)).cloned());
        names
    }
}

/// A class B record: a value by key, the newest winning (spec §6.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Register {
    pub key: String,
    pub value: Value,
    /// When it was saved (ms since the epoch, the saving device's clock).
    pub time: u64,
    /// The device that saved it; a value taken from another device keeps its id.
    pub device: String,
}

impl Register {
    /// Whether this record wins over `other`: newer, or as new from a
    /// greater device id.
    pub fn beats(&self, other: &Register) -> bool {
        (self.time, &self.device) > (other.time, &other.device)
    }
}

/// A class C record: an element of a set, with when it was added and removed
/// (spec §6.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub key: String,
    /// When it was added (ms).
    pub added: u64,
    /// When it was removed (ms), if it was.
    pub removed: Option<u64>,
    /// The device that wrote the record.
    pub device: String,
    /// The app's data for the element (a name, a size).
    pub data: Value,
}

impl Member {
    /// Whether the element is in the set: added after its last removal.
    pub fn present(&self) -> bool {
        self.removed.is_none_or(|removed| self.added > removed)
    }

    /// When its latest event happened: the removal, else the adding.
    pub fn event_time(&self) -> u64 {
        self.removed.map_or(self.added, |removed| removed.max(self.added))
    }
}

/// How a dataset's file is written: SyncKit's JSON, or the app's own shape
/// for files it released before SyncKit (§6.5).
pub trait Format<R>: Send + Sync {
    /// The records in a file; `Err` for a file that is not this dataset's.
    fn parse(&self, bytes: &[u8]) -> Result<Vec<R>, String>;
    /// A file holding these records.
    fn render(&self, records: &[R]) -> Result<Vec<u8>, String>;
}

/// SyncKit's own file: `{ "version": 1, "records": [ … ] }`; unknown fields
/// are passed over, so later versions can add some.
pub struct Json;

#[derive(Deserialize)]
struct Envelope<R> {
    records: Vec<R>,
}

#[derive(Serialize)]
struct EnvelopeOut<'a, R> {
    version: u32,
    records: &'a [R],
}

impl<R: Serialize + for<'de> Deserialize<'de>> Format<R> for Json {
    fn parse(&self, bytes: &[u8]) -> Result<Vec<R>, String> {
        serde_json::from_slice::<Envelope<R>>(bytes).map(|e| e.records).map_err(|e| e.to_string())
    }

    fn render(&self, records: &[R]) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&EnvelopeOut { version: 1, records }).map_err(|e| e.to_string())
    }
}

/// Reads a records file: a file the listing says is too big is not read, and
/// one that turns out too big is not parsed (spec §8); both are `Data`.
fn read_records(store: &dyn Store, name: &str, listed_size: u64) -> Result<Vec<u8>, StoreError> {
    let too_big = || StoreError::data(format!("{name} in {} is too big to be a records file", store.label()));
    if listed_size > MAX_RECORDS_BYTES {
        return Err(too_big());
    }
    let (bytes, _) = store.get(name)?;
    if bytes.len() as u64 > MAX_RECORDS_BYTES {
        return Err(too_big());
    }
    Ok(bytes)
}

/// Every device's records of a dataset, or `None` when no device ever wrote
/// one. A file that is not the dataset's (another device's broken or
/// oversized file) is passed over, so it never stops the rest; a store that
/// can't be read fails.
fn all<R>(store: &dyn Store, layout: &Layout, format: &dyn Format<R>) -> Result<Option<Vec<R>>, StoreError> {
    let listing = store.list("")?;
    let listed: Vec<String> = listing.iter().map(|e| e.name.clone()).collect();
    let mut found: Option<Vec<R>> = None;
    for name in layout.files(&listed) {
        let size = listing.iter().find(|e| e.name == name).map_or(0, |e| e.size);
        let bytes = match read_records(store, &name, size) {
            Ok(bytes) => bytes,
            // Gone between the listing and the read, or not the dataset's.
            Err(e) if matches!(e.kind, Kind::NotFound | Kind::Data) => continue,
            Err(e) => return Err(e),
        };
        if let Ok(records) = format.parse(&bytes) {
            found.get_or_insert_with(Vec::new).extend(records);
        }
    }
    Ok(found)
}

/// Every device's registers merged: per key, the newest record (spec §6.2).
/// `None` when no device ever wrote one.
pub fn registers(store: &dyn Store, layout: &Layout, format: &dyn Format<Register>) -> Result<Option<HashMap<String, Register>>, StoreError> {
    Ok(all(store, layout, format)?.map(|records| {
        let mut merged: HashMap<String, Register> = HashMap::new();
        for record in records {
            if merged.get(&record.key).is_none_or(|have| record.beats(have)) {
                merged.insert(record.key.clone(), record);
            }
        }
        merged
    }))
}

/// Every device's members merged: per key, the record of the latest event, so
/// an element is in the set when its newest adding is later than its newest
/// removal (spec §6.3). Removed elements stay in the map, `present()` false.
/// `None` when no device ever wrote one.
pub fn members(store: &dyn Store, layout: &Layout, format: &dyn Format<Member>) -> Result<Option<HashMap<String, Member>>, StoreError> {
    Ok(all(store, layout, format)?.map(|records| {
        let mut merged: HashMap<String, Member> = HashMap::new();
        for record in records {
            if merged.get(&record.key).is_none_or(|have| record.event_time() > have.event_time()) {
                merged.insert(record.key.clone(), record);
            }
        }
        merged
    }))
}

/// Writes this device's own file. Only this device writes it, so nothing
/// needs reading first and no condition is needed.
pub fn write_own<R>(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<R>, records: &[R]) -> Result<(), StoreError> {
    let bytes = format.render(records).map_err(StoreError::data)?;
    store.put(&layout.own(device), &bytes, Precondition::None).map(|_| ())
}

/// This device's own members, read back from the store. A missing file is an
/// empty set. A broken one is `Data` and a store that can't be read fails,
/// so a write never drops what the file held: an app that would rather start
/// the file over says so by handling `Data`.
pub fn own_members(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<Member>) -> Result<Vec<Member>, StoreError> {
    let name = layout.own(device);
    match read_records(store, &name, 0) {
        Ok(bytes) => format.parse(&bytes).map_err(|e| StoreError::data(format!("{name} in {} is broken: {e}", store.label()))),
        Err(e) if e.kind == Kind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Records a member in this device's own file: read, replaced by key, written.
pub fn record_member(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<Member>, member: Member) -> Result<(), StoreError> {
    let mut mine = own_members(store, layout, device, format)?;
    mine.retain(|m| m.key != member.key);
    mine.push(member);
    write_own(store, layout, device, format, &mine)
}

/// Downloads a blob and checks it before it is handed over (spec §6.4): a blob
/// `verify` refuses is `Data`, so the caller tries the next store.
pub fn download_blob(store: &dyn Store, name: &str, verify: impl Fn(&[u8]) -> bool) -> Result<Vec<u8>, StoreError> {
    let (bytes, _) = store.get(name)?;
    if !verify(&bytes) {
        return Err(StoreError::data(format!("{name} in {} is not the file it should be", store.label())));
    }
    Ok(bytes)
}

#[cfg(all(test, feature = "folder"))]
mod tests {
    use super::*;
    use crate::Folder;

    fn register(key: &str, time: u64, device: &str) -> Register {
        Register { key: key.into(), value: serde_json::json!(time), time, device: device.into() }
    }

    fn member(key: &str, added: u64, removed: Option<u64>, device: &str) -> Member {
        Member { key: key.into(), added, removed, device: device.into(), data: Value::Null }
    }

    #[test]
    fn every_device_writes_its_own_file_and_the_newest_wins() {
        let dir = tempfile::tempdir().unwrap();
        let store = Folder::new(dir.path()).unwrap();
        let layout = Layout::of("positions");
        assert_eq!(registers(&store, &layout, &Json).unwrap(), None, "no device wrote one yet");
        write_own(&store, &layout, "pc", &Json, &[register("a", 100, "pc"), register("b", 300, "pc")]).unwrap();
        write_own(&store, &layout, "phone", &Json, &[register("a", 200, "phone"), register("b", 300, "phone")]).unwrap();
        // A broken file of a third device is passed over.
        store.put("positions-tablet.json", b"not json", Precondition::None).unwrap();
        let merged = registers(&store, &layout, &Json).unwrap().unwrap();
        assert_eq!(merged["a"].device, "phone");
        assert_eq!(merged["b"].device, "phone", "equal times: the greater device id");
    }

    #[test]
    fn an_element_is_in_the_set_when_added_after_its_last_removal() {
        let dir = tempfile::tempdir().unwrap();
        let store = Folder::new(dir.path()).unwrap();
        let layout = Layout::of("books");
        record_member(&store, &layout, "pc", &Json, member("x", 10, None, "pc")).unwrap();
        record_member(&store, &layout, "phone", &Json, member("x", 10, Some(20), "phone")).unwrap();
        record_member(&store, &layout, "pc", &Json, member("y", 5, None, "pc")).unwrap();
        let merged = members(&store, &layout, &Json).unwrap().unwrap();
        assert!(!merged["x"].present());
        assert!(merged["y"].present());
        assert_eq!(own_members(&store, &layout, "pc", &Json).unwrap().len(), 2, "recording keeps the rest");
        // A broken own file is never written over.
        store.put("books-tablet.json", b"not json", Precondition::None).unwrap();
        assert_eq!(record_member(&store, &layout, "tablet", &Json, member("z", 1, None, "tablet")).unwrap_err().kind, Kind::Data);
        assert_eq!(store.get("books-tablet.json").unwrap().0, b"not json");
        // Added again after the removal: back.
        record_member(&store, &layout, "pc", &Json, member("x", 30, None, "pc")).unwrap();
        assert!(members(&store, &layout, &Json).unwrap().unwrap()["x"].present());
    }

    #[test]
    fn legacy_files_are_read_after_every_device_file() {
        let layout = Layout { prefix: "positions-".into(), suffix: ".json".into(), legacy: Some("sync-state.json".into()) };
        let listed = ["sync-state.json", "positions-b.json", "book-x.epub", "positions-a.json"].map(String::from);
        assert_eq!(layout.files(&listed), ["positions-a.json", "positions-b.json", "sync-state.json"]);
    }

    #[test]
    fn an_oversized_file_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let store = Folder::new(dir.path()).unwrap();
        let layout = Layout::of("positions");
        write_own(&store, &layout, "pc", &Json, &[register("a", 100, "pc")]).unwrap();
        store.put("positions-huge.json", &vec![b' '; MAX_RECORDS_BYTES as usize + 1], Precondition::None).unwrap();
        assert_eq!(registers(&store, &layout, &Json).unwrap().unwrap().len(), 1);
    }

    #[test]
    fn a_blob_lands_only_once_checked() {
        let dir = tempfile::tempdir().unwrap();
        let store = Folder::new(dir.path()).unwrap();
        store.put("book-fp-a.epub", b"bytes", Precondition::None).unwrap();
        assert_eq!(download_blob(&store, "book-fp-a.epub", |b| b == b"bytes").unwrap(), b"bytes");
        assert_eq!(download_blob(&store, "book-fp-a.epub", |_| false).unwrap_err().kind, Kind::Data);
    }
}
