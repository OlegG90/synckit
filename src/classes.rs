//! The data classes' files in a store (spec §6): where each device writes its
//! own file, how everyone's files merge, and blobs addressed by content. The
//! app's released files keep their names and shapes: a dataset's layout and
//! format come from the app (§6.5).

use crate::error::{Kind, StoreError};
use crate::lock::Locks;
use crate::store::{Precondition, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// The largest records file read (spec §8): a bigger one is not a dataset's.
pub const MAX_RECORDS_BYTES: u64 = 16 * 1024 * 1024;

/// How long a device may go without writing before the app offers to forget
/// it, and how long a removal is kept (spec §6.6): 180 days.
pub const KEEP_MS: u64 = 180 * 24 * 60 * 60 * 1000;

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

    /// The device whose own file this is; `None` for any other name.
    pub fn device_of<'a>(&self, name: &'a str) -> Option<&'a str> {
        name.strip_prefix(self.prefix.as_str())?.strip_suffix(self.suffix.as_str()).filter(|id| !id.is_empty())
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

/// A record with the time of its latest event, to tell when a device last
/// wrote (spec §6.6).
pub trait Timed {
    fn time(&self) -> u64;
}

impl Timed for Register {
    fn time(&self) -> u64 {
        self.time
    }
}

impl Timed for Member {
    fn time(&self) -> u64 {
        self.event_time()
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

    /// Whether this record wins over `other`: a later event; at the same
    /// time a removal, since an element is in the set only when added after
    /// its last removal; then the greater device id, so any order of the
    /// same records merges alike.
    pub fn beats(&self, other: &Member) -> bool {
        self.rank() > other.rank()
    }

    /// What `beats` compares.
    fn rank(&self) -> (u64, bool, &str) {
        (self.event_time(), !self.present(), &self.device)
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

/// The records in a file. A file that is not the dataset's (broken or too
/// big) is `Data`.
fn parse_records<R>(store: &dyn Store, name: &str, listed_size: u64, format: &dyn Format<R>) -> Result<Vec<R>, StoreError> {
    let bytes = read_records(store, name, listed_size)?;
    format.parse(&bytes).map_err(|e| StoreError::data(format!("{name} in {} is broken: {e}", store.label())))
}

/// A file's name, and its records or why it has none.
type FileRead<R> = (String, Result<Vec<R>, StoreError>);

/// What the listed files of a dataset gave.
struct EveryFile<R> {
    /// Every name with its records or why it has none: `NotFound` when the
    /// file went after the listing, `Data` when it is not the dataset's.
    files: Vec<FileRead<R>>,
    /// The names the store holds several files under (Google Drive): only the
    /// one `get` reads is in `files`, the others were not read.
    several: Vec<String>,
}

impl<R> EveryFile<R> {
    /// Whether every file was read, so none can hold a record not seen.
    fn all_read(&self) -> bool {
        self.several.is_empty() && self.files.iter().all(|(_, records)| records.is_ok())
    }
}

/// Reads every listed file of a dataset. A store that can't be read fails.
fn every_file<R>(store: &dyn Store, layout: &Layout, format: &dyn Format<R>) -> Result<EveryFile<R>, StoreError> {
    let listing = store.list("")?;
    let listed: Vec<String> = listing.iter().map(|e| e.name.clone()).collect();
    let mut files = Vec::new();
    let mut several = Vec::new();
    for name in layout.files(&listed) {
        if listed.iter().filter(|n| **n == name).count() > 1 {
            several.push(name.clone());
        }
        let size = listing.iter().find(|e| e.name == name).map_or(0, |e| e.size);
        match parse_records(store, &name, size, format) {
            Err(e) if !matches!(e.kind, Kind::NotFound | Kind::Data) => return Err(e),
            records => files.push((name, records)),
        }
    }
    Ok(EveryFile { files, several })
}

/// Each device's records of a dataset, by file name. A file that is not the
/// dataset's (another device's broken or oversized file) is passed over, so it
/// never stops the rest; a store that can't be read fails.
fn per_file<R>(store: &dyn Store, layout: &Layout, format: &dyn Format<R>) -> Result<Vec<(String, Vec<R>)>, StoreError> {
    Ok(records_by_file(every_file(store, layout, format)?.files))
}

/// The files that gave records, with them.
fn records_by_file<R>(files: Vec<FileRead<R>>) -> Vec<(String, Vec<R>)> {
    files.into_iter().filter_map(|(name, records)| Some((name, records.ok()?))).collect()
}

/// What a read of a dataset found (`read_registers`, `read_members`). With no
/// `records` and nothing in `passed_over`, the listing showed no file of the
/// dataset.
#[derive(Debug, Clone, PartialEq)]
pub struct DatasetRead<R> {
    /// The merged records by key; `None` when no file was read.
    pub records: Option<HashMap<String, R>>,
    /// The listed files that gave no records, by name, and why: `Data` for a
    /// broken or oversized one, `NotFound` for one that went after the
    /// listing. While there are any, a key missing from `records` may still be
    /// in one of them. Where a store holds several files with one name, only
    /// the one `Store::get` reads is read, and the name is here once, as
    /// `Data`, for all the others: also when that one gave records, and a
    /// second time when it did not. `Store::several` says there are others.
    pub passed_over: Vec<(String, StoreError)>,
}

/// Every device's records of a dataset, merged, and the files passed over.
fn read_dataset<R>(store: &dyn Store, layout: &Layout, format: &dyn Format<R>, merge: fn(Vec<R>) -> HashMap<String, R>) -> Result<DatasetRead<R>, StoreError> {
    let mut records: Option<Vec<R>> = None;
    let EveryFile { files, several } = every_file(store, layout, format)?;
    let not_read = |name: String| {
        let why = StoreError::data(format!("{} holds several files named {name}, and only one is read", store.label()));
        (name, why)
    };
    let mut passed_over: Vec<_> = several.into_iter().map(not_read).collect();
    for (name, file) in files {
        match file {
            Ok(held) => records.get_or_insert_default().extend(held),
            Err(e) => passed_over.push((name, e)),
        }
    }
    Ok(DatasetRead { records: records.map(merge), passed_over })
}

/// Registers merged: per key, the newest record.
fn merge_registers(records: impl IntoIterator<Item = Register>) -> HashMap<String, Register> {
    newest(records, |r| &r.key, Register::beats)
}

/// Members merged: per key, the record of the latest event.
fn merge_members(records: impl IntoIterator<Item = Member>) -> HashMap<String, Member> {
    newest(records, |r| &r.key, Member::beats)
}

/// Per key, the record that beats every other of its key.
fn newest<R>(records: impl IntoIterator<Item = R>, key: fn(&R) -> &String, beats: fn(&R, &R) -> bool) -> HashMap<String, R> {
    let mut merged: HashMap<String, R> = HashMap::new();
    for record in records {
        if merged.get(key(&record)).is_none_or(|have| beats(&record, have)) {
            merged.insert(key(&record).clone(), record);
        }
    }
    merged
}

/// Every device's registers merged: per key, the newest record (spec §6.2).
/// `None` when no file was read: none is listed, or every one was passed over
/// (broken, too big, or gone after the listing). `read_registers` tells these
/// apart.
pub fn registers(store: &dyn Store, layout: &Layout, format: &dyn Format<Register>) -> Result<Option<HashMap<String, Register>>, StoreError> {
    Ok(read_registers(store, layout, format)?.records)
}

/// Every device's registers merged, as `registers` does, with the files that
/// were passed over (spec §6.2). A store that can't be read fails.
pub fn read_registers(store: &dyn Store, layout: &Layout, format: &dyn Format<Register>) -> Result<DatasetRead<Register>, StoreError> {
    read_dataset(store, layout, format, merge_registers)
}

/// Every device's members merged: per key, the record of the latest event, so
/// an element is in the set when its newest adding is later than its newest
/// removal (spec §6.3). Removed elements stay in the map, `present()` false.
/// `None` when no file was read: none is listed, or every one was passed over
/// (broken, too big, or gone after the listing). `read_members` tells these
/// apart.
pub fn members(store: &dyn Store, layout: &Layout, format: &dyn Format<Member>) -> Result<Option<HashMap<String, Member>>, StoreError> {
    Ok(read_members(store, layout, format)?.records)
}

/// Every device's members merged, as `members` does, with the files that were
/// passed over (spec §6.3). A store that can't be read fails.
pub fn read_members(store: &dyn Store, layout: &Layout, format: &dyn Format<Member>) -> Result<DatasetRead<Member>, StoreError> {
    read_dataset(store, layout, format, merge_members)
}

/// Writes this device's own file. Only this device writes it, so nothing
/// needs reading first and no condition is needed.
pub fn write_own<R>(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<R>, records: &[R]) -> Result<(), StoreError> {
    let bytes = format.render(records).map_err(StoreError::data)?;
    store.put(&layout.own(device), &bytes, Precondition::None).map(|_| ())
}

/// This device's own records, read back from the store. A missing file is
/// empty. A broken one is `Data` and a store that can't be read fails, so a
/// write never drops what the file held.
fn own_records<R>(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<R>) -> Result<Vec<R>, StoreError> {
    match parse_records(store, &layout.own(device), 0, format) {
        Err(e) if e.kind == Kind::NotFound => Ok(Vec::new()),
        records => records,
    }
}

/// This device's own members, read back from the store. A missing file is an
/// empty set. A broken one is `Data` and a store that can't be read fails,
/// so a write never drops what the file held: an app that would rather start
/// the file over says so by handling `Data`.
pub fn own_members(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<Member>) -> Result<Vec<Member>, StoreError> {
    own_records(store, layout, device, format)
}

/// When each other device last wrote this dataset: the newest time in its
/// file (spec §6.6). The app takes the newest across its datasets and stores,
/// and offers to forget a device quiet for `KEEP_MS`.
pub fn last_written<R: Timed>(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<R>) -> Result<HashMap<String, u64>, StoreError> {
    let files = per_file(store, layout, format)?;
    Ok(files
        .iter()
        .filter_map(|(name, records)| {
            let id = layout.device_of(name).filter(|id| *id != device)?;
            Some((id.to_string(), records.iter().map(Timed::time).max().unwrap_or(0)))
        })
        .collect())
}

/// The files of `gone` devices, and the records of the rest.
fn split_gone<'a, R>(files: &'a [(String, Vec<R>)], layout: &Layout, gone: &[String]) -> (Vec<&'a (String, Vec<R>)>, Vec<&'a R>) {
    let is_gone = |name: &str| layout.device_of(name).is_some_and(|id| gone.iter().any(|g| g == id));
    let (forgotten, kept): (Vec<_>, Vec<_>) = files.iter().partition(|(name, _)| is_gone(name));
    (forgotten, kept.into_iter().flat_map(|(_, records)| records).collect())
}

/// Deletes the files of forgotten devices; one already gone is fine. A name in
/// `several` stays: a delete takes every file of the name, also those not read.
fn drop_files<R>(store: &dyn Store, files: &[&(String, Vec<R>)], several: &[String]) -> Result<(), StoreError> {
    for (name, _) in files.iter().filter(|(name, _)| !several.contains(name)) {
        match store.delete(name, Precondition::None) {
            Err(e) if e.kind != Kind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// Forgets devices in a registers dataset, when the person asks (spec §6.6):
/// the records only they held that win move into this device's own file, then
/// their files go, so the merge stays the same. A name the store holds several
/// files under stays, as only one of them was read. Returns the records that
/// moved: the app writes its own file whole, so it keeps them too.
pub fn forget_registers(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<Register>, gone: &[String]) -> Result<Vec<Register>, StoreError> {
    changing_own(store, layout, device, || {
        let EveryFile { files, several } = every_file(store, layout, format)?;
        let files = records_by_file(files);
        let (forgotten, kept) = split_gone(&files, layout, gone);
        let rest = merge_registers(kept.into_iter().cloned());
        let moving = merge_registers(forgotten.iter().flat_map(|(_, records)| records.iter().cloned()));
        let moving: Vec<Register> = moving.into_values().filter(|r| rest.get(&r.key).is_none_or(|have| r.beats(have))).collect();
        if !moving.is_empty() {
            let mut mine = own_records(store, layout, device, format)?;
            mine.retain(|m| !moving.iter().any(|r| r.key == m.key));
            mine.extend(moving.iter().cloned());
            write_own(store, layout, device, format, &mine)?;
        }
        drop_files(store, &forgotten, &several)?;
        Ok(moving)
    })
}

/// Forgets devices in a set, when the person asks (spec §6.6): the records
/// only they held that win move into this device's own file, then their
/// files go, so the set stays the same. A name the store holds several files
/// under stays, as only one of them was read.
pub fn forget_members(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<Member>, gone: &[String]) -> Result<(), StoreError> {
    changing_own(store, layout, device, || {
        let EveryFile { files, several } = every_file(store, layout, format)?;
        let files = records_by_file(files);
        let (forgotten, kept) = split_gone(&files, layout, gone);
        let rest = merge_members(kept.into_iter().cloned());
        let moving = merge_members(forgotten.iter().flat_map(|(_, records)| records.iter().cloned()));
        let moving: Vec<Member> = moving.into_values().filter(|r| rest.get(&r.key).is_none_or(|have| r.event_time() > have.event_time())).collect();
        if !moving.is_empty() {
            let mut mine = own_members(store, layout, device, format)?;
            mine.retain(|m| !moving.iter().any(|r| r.key == m.key));
            mine.extend(moving);
            write_own(store, layout, device, format, &mine)?;
        }
        drop_files(store, &forgotten, &several)
    })
}

/// Whether the record is a removal older than `KEEP_MS` (spec §6.6).
fn old_removal(member: &Member, now: u64) -> bool {
    !member.present() && member.event_time().saturating_add(KEEP_MS) < now
}

/// Forgets, in this device's own file, the elements whose latest event is a
/// removal older than `KEEP_MS` (spec §6.6): their addings at once, the removal
/// itself once every other device's file was read and none still adds the
/// element (or it would come back). True when the file changed.
pub fn tidy_removals(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<Member>, now: u64) -> Result<bool, StoreError> {
    changing_own(store, layout, device, || {
        let read = every_file(store, layout, format)?;
        // A file passed over may still add any element.
        let all_read = read.all_read();
        let files = read.files;
        // A broken own file stops here: it is never written over.
        let mut mine = own_members(store, layout, device, format)?;
        let before = mine.len();
        // The own file counts even when a listing that lags leaves it out.
        let merged = merge_members(files.iter().flat_map(|(_, records)| records.iter().flatten()).chain(&mine).cloned());
        let own = layout.own(device);
        let others = files.iter().filter(|(name, _)| *name != own).flat_map(|(_, records)| records.iter().flatten());
        let still_added: HashSet<&str> = others.filter(|r| r.present()).map(|r| r.key.as_str()).collect();
        mine.retain(|m| {
            let Some(latest) = merged.get(&m.key) else { return true };
            !old_removal(latest, now) || (!m.present() && (!all_read || still_added.contains(m.key.as_str())))
        });
        if mine.len() == before {
            return Ok(false);
        }
        write_own(store, layout, device, format, &mine)?;
        Ok(true)
    })
}

/// This device's own file in a store, against what `merge_set` found.
#[derive(Debug, Clone, PartialEq)]
pub enum OwnFile {
    /// It holds the result: nothing to write.
    UpToDate,
    /// It is missing, or holds something else.
    Behind,
    /// It is there but is not the dataset's (broken or too big). The app
    /// decides whether to start it over: what only it held is lost then.
    Broken(StoreError),
}

/// What `merge_set` found.
#[derive(Debug, Clone, PartialEq)]
pub struct MergedSet {
    /// The app's members and the stores' merged, removals included, without
    /// the old removals that can be forgotten.
    pub members: HashMap<String, Member>,
    /// The present members `usable` refused that no later event in `members`
    /// beats, so a key can be in both. The app does not use them, but writes
    /// them to its own file after its members, or an element only that file
    /// holds would be lost.
    pub unusable: HashMap<String, Member>,
    /// Per store, by id and in the order given: whether this device's own file
    /// there already holds `members` and `unusable`, or why the store could
    /// not be read.
    pub stores: Vec<(&'static str, Result<OwnFile, StoreError>)>,
}

/// Merges a set the app keeps itself (`mine`, removals included) with every
/// device's file in several stores (spec §6.3). It only reads. The app takes
/// `members` into its state where its own record is not newer by then, and
/// drops from it each removal it gave in `mine` that is not in `members` and
/// has not changed since. Then it writes its own file (`write_own`), from the
/// state after that and `unusable`, to each store where it is `Behind`.
///
/// `usable` says whether this version of the app can use a present member; one
/// it cannot never displaces one it can. A removal older than `KEEP_MS` is left
/// out only when every file in every store given was read and nothing, `mine`
/// and refused members included, still adds the element (spec §6.6).
pub fn merge_set(
    stores: &[&dyn Store],
    layout: &Layout,
    device: &str,
    format: &dyn Format<Member>,
    mine: &[Member],
    usable: &dyn Fn(&Member) -> bool,
    now: u64,
) -> MergedSet {
    let own = layout.own(device);
    let mut records = mine.to_vec();
    // With no store given, nothing says who else still adds an element.
    let mut all_read = !stores.is_empty();
    let mut own_files = Vec::new();
    for store in stores {
        // Why the store can't be read, or the own file's records or why it is broken.
        let own_file = every_file(*store, layout, format).map(|read| {
            all_read &= read.all_read();
            let mut held = Ok(Vec::new());
            for (name, file) in read.files {
                records.extend(file.iter().flatten().cloned());
                // An own file that went after the listing is an empty one.
                if name == own && !matches!(&file, Err(e) if e.kind == Kind::NotFound) {
                    held = file;
                }
            }
            held
        });
        all_read &= own_file.is_ok();
        own_files.push((store.id(), own_file));
    }

    let still_added: HashSet<String> = records.iter().filter(|m| m.present()).map(|m| m.key.clone()).collect();
    let (accepted, refused): (Vec<_>, Vec<_>) = records.into_iter().partition(|m| !m.present() || usable(m));
    let mut members = merge_members(accepted);
    let mut unusable = merge_members(refused);
    unusable.retain(|key, m| members.get(key).is_none_or(|have| m.beats(have)));
    if all_read {
        members.retain(|key, m| still_added.contains(key) || !old_removal(m, now));
    }

    // Compared as the format keeps them: a field it drops is no difference.
    // Records it cannot write are in no file; `write_own` says why.
    let result: Vec<Member> = members.values().chain(unusable.values()).cloned().collect();
    let expected = format.render(&result).and_then(|bytes| format.parse(&bytes)).ok().map(in_order);
    let compare = |file| match file {
        Err(e) => OwnFile::Broken(e),
        Ok(held) => if expected == Some(in_order(held)) { OwnFile::UpToDate } else { OwnFile::Behind },
    };
    let stores = own_files.into_iter().map(|(id, file)| (id, file.map(compare))).collect();
    MergedSet { members, unusable, stores }
}

/// Members by key, then by which wins, to compare files whatever their order.
fn in_order(mut members: Vec<Member>) -> Vec<Member> {
    members.sort_by(|a, b| (&a.key, a.rank()).cmp(&(&b.key, b.rank())));
    members
}

/// Records a member in this device's own file: read, replaced by key, written.
pub fn record_member(store: &dyn Store, layout: &Layout, device: &str, format: &dyn Format<Member>, member: Member) -> Result<(), StoreError> {
    changing_own(store, layout, device, || {
        let mut mine = own_members(store, layout, device, format)?;
        mine.retain(|m| m.key != member.key);
        mine.push(member);
        write_own(store, layout, device, format, &mine)
    })
}

/// Runs a change of this device's own file (read, changed, written whole)
/// once no other change of it is running in this process: one change never
/// writes over another's member it did not read.
fn changing_own<T>(store: &dyn Store, layout: &Layout, device: &str, change: impl FnOnce() -> T) -> T {
    static OWN_FILES: std::sync::OnceLock<Locks> = std::sync::OnceLock::new();
    OWN_FILES.get_or_init(Locks::default).one_at_a_time((store.id(), &layout.own(device)), change)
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
    use super::matrix::{member, register};
    use super::*;
    use crate::Folder;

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
    fn members_recorded_at_once_are_all_kept() {
        let store = crate::fake::FakeStore::new();
        let layout = Layout::of("books");
        std::thread::scope(|s| {
            for key in ["a", "b", "c", "d", "e", "f", "g", "h"] {
                let (store, layout) = (&store, &layout);
                s.spawn(move || record_member(store, layout, "pc", &Json, member(key, 1, None, "pc")).unwrap());
            }
        });
        assert_eq!(own_members(&store, &layout, "pc", &Json).unwrap().len(), 8, "no change wrote over another");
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

    const DAY: u64 = 24 * 60 * 60 * 1000;

    #[test]
    fn each_other_device_says_when_it_last_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let store = Folder::new(dir.path()).unwrap();
        let layout = Layout::of("books");
        record_member(&store, &layout, "pc", &Json, member("x", 300 * DAY, None, "pc")).unwrap();
        record_member(&store, &layout, "old", &Json, member("y", 10 * DAY, Some(20 * DAY), "old")).unwrap();
        let written = last_written::<Member>(&store, &layout, "pc", &Json).unwrap();
        assert_eq!(written, HashMap::from([("old".to_string(), 20 * DAY)]), "this device is not listed; a removal counts");
        assert_eq!(layout.device_of("books-old.json"), Some("old"));
        assert_eq!(layout.device_of("books-.json"), None);
    }

    #[test]
    fn a_forgotten_device_s_registers_move_here_and_its_file_goes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Folder::new(dir.path()).unwrap();
        let layout = Layout::of("positions");
        write_own(&store, &layout, "pc", &Json, &[register("a", 300 * DAY, "pc"), register("b", 10 * DAY, "old")]).unwrap();
        // "a" is beaten here and "b" is the same; "c" only the old device has.
        write_own(&store, &layout, "old", &Json, &[register("a", 5 * DAY, "old"), register("b", 10 * DAY, "old"), register("c", 20 * DAY, "old")]).unwrap();
        write_own(&store, &layout, "phone", &Json, &[register("d", 390 * DAY, "phone")]).unwrap();
        let merged = registers(&store, &layout, &Json).unwrap();
        let moved = forget_registers(&store, &layout, "pc", &Json, &["old".to_string()]).unwrap();
        assert_eq!(moved, [register("c", 20 * DAY, "old")]);
        assert!(store.get("positions-old.json").is_err());
        assert!(store.get("positions-phone.json").is_ok());
        assert_eq!(registers(&store, &layout, &Json).unwrap(), merged, "the merge stays the same");
    }

    #[test]
    fn a_forgotten_device_s_members_move_here_and_its_file_goes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Folder::new(dir.path()).unwrap();
        let layout = Layout::of("books");
        record_member(&store, &layout, "pc", &Json, member("x", 300 * DAY, None, "pc")).unwrap();
        // The old device held the only record of "y", and a stale adding of "x".
        write_own(&store, &layout, "old", &Json, &[member("y", 10 * DAY, None, "old"), member("x", 5 * DAY, None, "old")]).unwrap();
        let merged = members(&store, &layout, &Json).unwrap();
        forget_members(&store, &layout, "pc", &Json, &["old".to_string()]).unwrap();
        assert!(store.get("books-old.json").is_err());
        assert_eq!(members(&store, &layout, &Json).unwrap(), merged, "the set stays the same");
        assert_eq!(own_members(&store, &layout, "pc", &Json).unwrap().len(), 2);
    }

    #[test]
    fn an_old_removal_goes_only_once_no_device_still_adds_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Folder::new(dir.path()).unwrap();
        let layout = Layout::of("books");
        let now = 400 * DAY;
        // The phone removed "x" long ago; the PC still has its old adding.
        record_member(&store, &layout, "phone", &Json, member("x", 10 * DAY, Some(20 * DAY), "phone")).unwrap();
        record_member(&store, &layout, "phone", &Json, member("fresh", 390 * DAY, None, "phone")).unwrap();
        record_member(&store, &layout, "pc", &Json, member("x", 10 * DAY, None, "pc")).unwrap();
        record_member(&store, &layout, "pc", &Json, member("new", 395 * DAY, None, "pc")).unwrap();
        // The phone keeps its removal while the PC still adds "x".
        assert!(!tidy_removals(&store, &layout, "phone", &Json, now).unwrap());
        // The PC forgets its stale adding; then the phone can forget the removal.
        assert!(tidy_removals(&store, &layout, "pc", &Json, now).unwrap());
        assert!(tidy_removals(&store, &layout, "phone", &Json, now).unwrap());
        let merged = members(&store, &layout, &Json).unwrap().unwrap();
        assert!(!merged.contains_key("x"), "forgotten everywhere, and not back");
        assert!(merged["fresh"].present() && merged["new"].present());
        // A removal newer than KEEP_MS stays.
        record_member(&store, &layout, "phone", &Json, member("y", 300 * DAY, Some(380 * DAY), "phone")).unwrap();
        assert!(!tidy_removals(&store, &layout, "phone", &Json, now).unwrap());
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

/// The classes against a store in memory (spec §9): the faults a real store
/// shows, and merges of the same records in any order.
#[cfg(test)]
mod matrix {
    use super::*;
    use crate::fake::{FakeStore, Op};
    use rand::rngs::StdRng;
    use rand::seq::SliceRandom;
    use rand::{RngExt, SeedableRng};
    use serde_json::json;

    const DEVICES: [&str; 3] = ["pc", "phone", "tablet"];
    const KEYS: [&str; 4] = ["a", "b", "c", "d"];

    pub(super) fn register(key: &str, time: u64, device: &str) -> Register {
        Register { key: key.into(), value: json!(format!("{key}@{time} from {device}")), time, device: device.into() }
    }

    pub(super) fn member(key: &str, added: u64, removed: Option<u64>, device: &str) -> Member {
        Member { key: key.into(), added, removed, device: device.into(), data: Value::Null }
    }

    /// A store where the pc and the phone each wrote their positions.
    fn two_devices() -> (FakeStore, Layout) {
        let store = FakeStore::new();
        let layout = Layout::of("positions");
        write_own(&store, &layout, "pc", &Json, &[register("a", 100, "pc")]).unwrap();
        write_own(&store, &layout, "phone", &Json, &[register("a", 200, "phone"), register("b", 50, "phone")]).unwrap();
        (store, layout)
    }

    #[test]
    fn a_store_that_cannot_be_read_fails_the_merge_rather_than_saying_nothing() {
        let (store, layout) = two_devices();
        for (op, kind) in [(Op::List, Kind::Offline), (Op::Get, Kind::Offline), (Op::Get, Kind::SignIn), (Op::List, Kind::RateLimited { after: None })] {
            store.fail(op, kind);
            assert_eq!(registers(&store, &layout, &Json).unwrap_err().kind, kind, "{op:?}");
        }
        assert_eq!(registers(&store, &layout, &Json).unwrap().unwrap().len(), 2, "back once the store answers");
    }

    #[test]
    fn a_file_gone_after_the_listing_is_passed_over() {
        let (store, layout) = two_devices();
        store.vanish_after_listing("positions-phone.json");
        let merged = registers(&store, &layout, &Json).unwrap().unwrap();
        assert_eq!((merged.len(), merged["a"].device.as_str()), (1, "pc"));
    }

    /// The files a read passed over, by name, with the kind of the reason.
    fn passed_over<R>(read: &DatasetRead<R>) -> Vec<(&str, Kind)> {
        read.passed_over.iter().map(|(name, e)| (name.as_str(), e.kind)).collect()
    }

    #[test]
    fn a_read_tells_no_file_from_files_that_could_not_be_read() {
        let store = FakeStore::new();
        let layout = Layout { legacy: Some("sync-state.json".into()), ..Layout::of("positions") };
        store.plant("books-pc.json", b"another dataset's");
        let read = read_registers(&store, &layout, &Json).unwrap();
        assert_eq!(read, DatasetRead { records: None, passed_over: Vec::new() }, "no file of the dataset");

        store.plant("positions-pc.json", b"half a fi");
        store.plant("sync-state.json", b"not json");
        let read = read_registers(&store, &layout, &Json).unwrap();
        assert_eq!(read.records, None);
        assert_eq!(passed_over(&read), [("positions-pc.json", Kind::Data), ("sync-state.json", Kind::Data)]);
        assert_eq!(registers(&store, &layout, &Json).unwrap(), None);
    }

    #[test]
    fn an_oversized_file_alone_is_not_an_empty_dataset() {
        let store = FakeStore::new();
        store.plant("books-pc.json", &vec![b' '; MAX_RECORDS_BYTES as usize + 1]);
        let read = read_members(&store, &books(), &Json).unwrap();
        assert_eq!(read.records, None);
        assert_eq!(passed_over(&read), [("books-pc.json", Kind::Data)]);
        assert_eq!(store.reads(), 0, "not read");
    }

    #[test]
    fn a_read_says_which_files_the_merge_is_without() {
        let (store, layout) = two_devices();
        store.plant("positions-tablet.json", b"half a fi");
        store.vanish_after_listing("positions-phone.json");
        let read = read_registers(&store, &layout, &Json).unwrap();
        assert_eq!(read.records.as_ref().unwrap()["a"].device, "pc");
        assert_eq!(passed_over(&read), [("positions-phone.json", Kind::NotFound), ("positions-tablet.json", Kind::Data)]);
        assert_eq!(registers(&store, &layout, &Json).unwrap(), read.records);
    }

    #[test]
    fn a_file_with_no_records_is_read_all_the_same() {
        let store = FakeStore::new();
        write_own::<Member>(&store, &books(), "pc", &Json, &[]).unwrap();
        let read = read_members(&store, &books(), &Json).unwrap();
        assert_eq!(read, DatasetRead { records: Some(HashMap::new()), passed_over: Vec::new() });
    }

    #[test]
    fn a_half_written_file_of_another_device_is_passed_over() {
        let (store, layout) = two_devices();
        let whole = Format::<Register>::render(&Json, &[register("a", 900, "tablet")]).unwrap();
        store.plant("positions-tablet.json", &whole[..whole.len() / 2]);
        let merged = registers(&store, &layout, &Json).unwrap().unwrap();
        assert_eq!(merged["a"].device, "phone");
    }

    #[test]
    fn a_half_written_own_file_is_never_written_over() {
        let store = FakeStore::new();
        let layout = Layout::of("books");
        let whole = Format::<Member>::render(&Json, &[member("x", 1, None, "pc")]).unwrap();
        store.plant("books-pc.json", &whole[..whole.len() - 3]);
        assert_eq!(record_member(&store, &layout, "pc", &Json, member("y", 2, None, "pc")).unwrap_err().kind, Kind::Data);
        assert!(store.writes().is_empty());
    }

    #[test]
    fn an_own_file_that_cannot_be_read_is_not_written_from_nothing() {
        let store = FakeStore::new();
        let layout = Layout::of("books");
        record_member(&store, &layout, "pc", &Json, member("x", 1, None, "pc")).unwrap();
        store.fail(Op::Get, Kind::Offline);
        assert_eq!(record_member(&store, &layout, "pc", &Json, member("y", 2, None, "pc")).unwrap_err().kind, Kind::Offline);
        assert_eq!(store.writes().len(), 1, "only the first record was written");
        assert_eq!(own_members(&store, &layout, "pc", &Json).unwrap().len(), 1);
    }

    #[test]
    fn a_refused_write_leaves_the_file_as_it_was() {
        let (store, layout) = two_devices();
        let before = store.bytes("positions-pc.json");
        for kind in [Kind::Full, Kind::Busy, Kind::SignIn, Kind::Offline] {
            store.fail(Op::Put, kind);
            assert_eq!(write_own(&store, &layout, "pc", &Json, &[register("a", 300, "pc")]).unwrap_err().kind, kind);
            assert_eq!(store.bytes("positions-pc.json"), before);
        }
    }

    #[test]
    fn an_older_copy_coming_back_never_beats_a_newer_record() {
        let (store, layout) = two_devices();
        write_own(&store, &layout, "pc", &Json, &[register("a", 150, "pc")]).unwrap();
        // The phone's file comes back as it was before its newest save.
        store.plant("positions-phone.json", &Format::<Register>::render(&Json, &[register("a", 120, "phone")]).unwrap());
        assert_eq!(registers(&store, &layout, &Json).unwrap().unwrap()["a"].time, 150);
    }

    #[test]
    fn a_clock_ahead_wins_whatever_the_order_of_the_saves() {
        // Accepted for one person (spec §6.2, §10): the device's own clock decides.
        let store = FakeStore::new();
        let layout = Layout::of("positions");
        write_own(&store, &layout, "tablet", &Json, &[register("a", 5_000, "tablet")]).unwrap();
        write_own(&store, &layout, "pc", &Json, &[register("a", 1_000, "pc")]).unwrap();
        assert_eq!(registers(&store, &layout, &Json).unwrap().unwrap()["a"].device, "tablet");
    }

    #[test]
    fn a_blob_that_cannot_be_fetched_is_the_stores_failure() {
        let store = FakeStore::new();
        assert_eq!(download_blob(&store, "book-fp-a.epub", |_| true).unwrap_err().kind, Kind::NotFound);
        store.plant("book-fp-a.epub", b"bytes");
        store.fail(Op::Get, Kind::Offline);
        assert_eq!(download_blob(&store, "book-fp-a.epub", |_| true).unwrap_err().kind, Kind::Offline);
    }

    const NOW: u64 = 2 * KEEP_MS;

    fn books() -> Layout {
        Layout::of("books")
    }

    /// `merge_set` on the pc, for an app that cannot use a member whose data
    /// is "new".
    fn merge_on_pc(stores: &[&dyn Store], mine: &[Member]) -> MergedSet {
        merge_set(stores, &books(), "pc", &Json, mine, &|m| m.data != json!("new"), NOW)
    }

    /// Writes what `merge_set` found as the pc's own file.
    fn write_merged(store: &FakeStore, merged: &MergedSet) {
        let records: Vec<Member> = merged.members.values().chain(merged.unusable.values()).cloned().collect();
        write_own(store, &books(), "pc", &Json, &records).unwrap();
    }

    fn unusable(key: &str, added: u64, device: &str) -> Member {
        Member { data: json!("new"), ..member(key, added, None, device) }
    }

    #[test]
    fn a_set_merges_with_every_store_and_says_which_own_files_are_behind() {
        let (nas, cloud) = (FakeStore::new(), FakeStore::new());
        write_own(&nas, &books(), "phone", &Json, &[member("a", NOW, None, "phone")]).unwrap();
        write_own(&cloud, &books(), "tablet", &Json, &[member("b", NOW, None, "tablet"), member("mine", 1, Some(NOW), "tablet")]).unwrap();
        let mine = [member("mine", 1, None, "pc"), member("c", NOW, None, "pc")];
        let writes = (nas.writes(), cloud.writes());
        let merged = merge_on_pc(&[&nas, &cloud], &mine);
        assert_eq!((nas.writes(), cloud.writes()), writes, "it only reads");
        assert_eq!(merged.members.len(), 4);
        assert!(!merged.members["mine"].present(), "removed on the tablet since");
        assert_eq!(merged.stores, [("fake", Ok(OwnFile::Behind)), ("fake", Ok(OwnFile::Behind))]);
        write_merged(&nas, &merged);
        let mine: Vec<Member> = merged.members.values().cloned().collect();
        let again = merge_on_pc(&[&nas, &cloud], &mine);
        assert_eq!(again.members, merged.members);
        assert_eq!(again.stores, [("fake", Ok(OwnFile::UpToDate)), ("fake", Ok(OwnFile::Behind))]);
        assert_eq!(merge_on_pc(&[&FakeStore::new()], &[]).stores, [("fake", Ok(OwnFile::UpToDate))], "nothing to write");
    }

    #[test]
    fn a_store_that_cannot_be_read_stops_no_other_but_no_removal_is_forgotten() {
        let (nas, cloud) = (FakeStore::new(), FakeStore::new());
        write_own(&cloud, &books(), "phone", &Json, &[member("a", NOW, None, "phone")]).unwrap();
        let mine = [member("x", 1, Some(2), "pc")];
        nas.fail(Op::List, Kind::Offline);
        let merged = merge_on_pc(&[&nas, &cloud], &mine);
        assert!(merged.members["a"].present());
        assert!(merged.members.contains_key("x"));
        assert_eq!(merged.stores[0].1.as_ref().unwrap_err().kind, Kind::Offline);
        assert_eq!(merged.stores[1].1, Ok(OwnFile::Behind));
        assert!(!merge_on_pc(&[&nas, &cloud], &mine).members.contains_key("x"), "every store was read");
        assert!(merge_on_pc(&[], &mine).members.contains_key("x"), "no store was");
    }

    #[test]
    fn an_old_removal_stays_while_anything_still_adds_the_element() {
        let removal = member("x", 1, Some(2), "phone");
        let adding = member("x", 1, None, "tablet");
        let store_of = |device: &str, record: &Member| {
            let store = FakeStore::new();
            write_own(&store, &books(), device, &Json, std::slice::from_ref(record)).unwrap();
            store
        };
        let removed = store_of("phone", &removal);
        let kept = |other: &FakeStore, mine: &[Member]| merge_on_pc(&[&removed, other], mine).members.get("x").cloned();
        let empty = FakeStore::new();
        assert_eq!(kept(&store_of("tablet", &adding), &[]), Some(removal.clone()), "in the other store");
        assert_eq!(kept(&store_of("pc", &adding), &[]), Some(removal.clone()), "in the own file");
        assert_eq!(kept(&empty, std::slice::from_ref(&adding)), Some(removal.clone()), "in the app's state only");
        assert_eq!(kept(&store_of("tablet", &unusable("x", 1, "tablet")), &[]), Some(removal.clone()), "as a member the app cannot use");
        assert_eq!(kept(&empty, &[]), None, "nowhere: another device's removal is not taken back");
        // A removal newer than KEEP_MS stays.
        assert!(kept(&empty, &[member("x", 1, Some(NOW - KEEP_MS), "pc")]).is_some());
    }

    #[test]
    fn a_file_passed_over_may_still_add_the_element_of_an_old_removal() {
        let store = FakeStore::new();
        write_own(&store, &books(), "phone", &Json, &[member("a", NOW, None, "phone")]).unwrap();
        store.plant("books-tablet.json", b"half a fi");
        let mine = [member("x", 1, Some(2), "pc")];
        let merged = merge_on_pc(&[&store], &mine);
        assert!(merged.members["a"].present() && merged.members.contains_key("x"));
        assert_eq!(merged.stores, [("fake", Ok(OwnFile::Behind))], "another device's broken file is no failure");
        store.vanish_after_listing("books-tablet.json");
        store.plant("books-tablet.json", b"");
        assert!(merge_on_pc(&[&store], &mine).members.contains_key("x"), "gone after the listing");
        assert!(!merge_on_pc(&[&store], &mine).members.contains_key("x"));
    }

    #[test]
    fn tidying_keeps_an_old_removal_while_a_file_is_passed_over() {
        let store = FakeStore::new();
        write_own(&store, &books(), "pc", &Json, &[member("x", 1, Some(2), "pc"), member("y", 1, None, "pc")]).unwrap();
        write_own(&store, &books(), "phone", &Json, &[member("y", 1, Some(2), "phone")]).unwrap();
        store.plant("books-tablet.json", b"half a fi");
        let tidy = |device: &str| tidy_removals(&store, &books(), device, &Json, NOW).unwrap();
        assert!(tidy("pc"), "an adding older than the removal goes at once");
        assert_eq!(own_members(&store, &books(), "pc", &Json).unwrap(), [member("x", 1, Some(2), "pc")]);
        assert!(!tidy("pc") && !tidy("phone"), "the broken file may still add them");
        store.vanish_after_listing("books-tablet.json");
        assert!(!tidy("pc"), "so may one gone after the listing");
        assert!(tidy("pc") && tidy("phone"), "every file was read");
        assert!(members(&store, &books(), &Json).unwrap().unwrap().is_empty());
    }

    /// The phone's file as two files of one name, as Google Drive allows: the
    /// one read holds nothing, the younger one still adds "x".
    fn a_younger_file_adds_x(store: &FakeStore) {
        write_own(store, &books(), "phone", &Json, &[member("x", 1, None, "phone")]).unwrap();
        let empty = Format::<Member>::render(&Json, &[]).unwrap();
        store.plant_older("books-phone.json", &empty);
    }

    #[test]
    fn an_old_removal_stays_while_a_file_of_the_same_name_is_not_read() {
        let store = FakeStore::new();
        let mine = [member("x", 1, Some(2), "pc")];
        write_own(&store, &books(), "pc", &Json, &mine).unwrap();
        a_younger_file_adds_x(&store);
        assert!(merge_on_pc(&[&store], &mine).members.contains_key("x"));
        assert!(!tidy_removals(&store, &books(), "pc", &Json, NOW).unwrap());
        assert_eq!(own_members(&store, &books(), "pc", &Json).unwrap(), mine);
    }

    #[test]
    fn forgetting_a_device_never_deletes_a_file_that_was_not_read() {
        let store = FakeStore::new();
        a_younger_file_adds_x(&store);
        forget_members(&store, &books(), "pc", &Json, &["phone".into()]).unwrap();
        assert_eq!(store.copies("books-phone.json").unwrap().len(), 2);

        let (store, layout) = two_devices();
        store.plant_older("positions-phone.json", &Format::<Register>::render(&Json, &[register("a", 300, "phone")]).unwrap());
        let moved = forget_registers(&store, &layout, "pc", &Json, &["phone".into()]).unwrap();
        assert_eq!(moved, [register("a", 300, "phone")], "what was read still moves");
        assert_eq!(store.copies("positions-phone.json").unwrap().len(), 2);
    }

    #[test]
    fn a_read_names_a_file_of_the_same_name_it_did_not_read() {
        let store = FakeStore::new();
        a_younger_file_adds_x(&store);
        let read = read_members(&store, &books(), &Json).unwrap();
        assert_eq!(read.records, Some(HashMap::new()));
        assert_eq!(passed_over(&read), [("books-phone.json", Kind::Data)]);
    }

    #[test]
    fn tidying_keeps_a_new_adding_the_listing_does_not_show_yet() {
        let store = FakeStore::new();
        write_own(&store, &books(), "phone", &Json, &[member("x", 1, Some(2), "phone")]).unwrap();
        write_own(&store, &books(), "pc", &Json, &[member("x", NOW, None, "pc")]).unwrap();
        store.leave_out_of_listing("books-pc.json");
        assert!(!tidy_removals(&store, &books(), "pc", &Json, NOW).unwrap());
        assert!(members(&store, &books(), &Json).unwrap().unwrap()["x"].present());
    }

    #[test]
    fn a_broken_own_file_is_said_and_the_rest_of_its_store_still_merges() {
        let store = FakeStore::new();
        write_own(&store, &books(), "phone", &Json, &[member("a", NOW, None, "phone")]).unwrap();
        store.plant("books-pc.json", b"half a fi");
        let merged = merge_on_pc(&[&store], &[member("x", 1, Some(2), "pc")]);
        assert!(matches!(&merged.stores[0].1, Ok(OwnFile::Broken(e)) if e.kind == Kind::Data));
        assert!(merged.members["a"].present() && merged.members.contains_key("x"));
        // A listing that makes no sense says nothing about the own file.
        store.fail(Op::List, Kind::Data);
        assert_eq!(merge_on_pc(&[&store], &[]).stores[0].1.as_ref().unwrap_err().kind, Kind::Data);
    }

    #[test]
    fn a_member_the_app_cannot_use_displaces_none_and_is_not_lost() {
        let store = FakeStore::new();
        // Only the own file holds "only" and the newer "x": a later version of the app wrote it.
        write_own(&store, &books(), "pc", &Json, &[unusable("only", 5, "pc"), unusable("x", 9, "pc"), unusable("gone", 5, "pc")]).unwrap();
        write_own(&store, &books(), "phone", &Json, &[member("x", 5, None, "phone"), member("gone", 5, Some(NOW), "phone")]).unwrap();
        let merged = merge_on_pc(&[&store], &[]);
        assert_eq!(merged.members["x"], member("x", 5, None, "phone"));
        assert!(!merged.members.contains_key("only"));
        assert_eq!(merged.unusable, HashMap::from([("only".into(), unusable("only", 5, "pc")), ("x".into(), unusable("x", 9, "pc"))]), "a removal beats \"gone\"");
        assert_eq!(merged.stores, [("fake", Ok(OwnFile::Behind))]);
        write_merged(&store, &merged);
        let again = merge_on_pc(&[&store], &[]);
        assert_eq!((&again.members, &again.unusable), (&merged.members, &merged.unusable));
        assert_eq!(again.stores, [("fake", Ok(OwnFile::UpToDate))]);
        assert_eq!(members(&store, &books(), &Json).unwrap().unwrap()["x"].added, 9, "a version that can use it still sees it");
    }

    #[test]
    fn a_field_the_format_does_not_keep_does_not_leave_the_own_file_behind() {
        /// An app's own shape, without the data.
        struct NoData;
        impl Format<Member> for NoData {
            fn parse(&self, bytes: &[u8]) -> Result<Vec<Member>, String> {
                Json.parse(bytes)
            }
            fn render(&self, records: &[Member]) -> Result<Vec<u8>, String> {
                let bare: Vec<Member> = records.iter().map(|m| Member { data: Value::Null, ..m.clone() }).collect();
                Json.render(&bare)
            }
        }
        let store = FakeStore::new();
        let mine = [Member { data: json!("size"), ..member("a", NOW, None, "pc") }];
        write_own(&store, &books(), "pc", &NoData, &mine).unwrap();
        let merged = merge_set(&[&store], &books(), "pc", &NoData, &mine, &|_| true, NOW);
        assert_eq!(merged.members["a"], mine[0], "the app's own record is kept whole");
        assert_eq!(merged.stores, [("fake", Ok(OwnFile::UpToDate))]);
    }

    /// A store holding `records` spread at random over the devices' files
    /// and the legacy file, each file in a random order, some records copied
    /// into a second file (a value taken from another device keeps its id).
    fn spread<R: Clone + Serialize + for<'de> Deserialize<'de>>(records: &[R], layout: &Layout, rng: &mut StdRng) -> FakeStore {
        let mut files: Vec<(String, Vec<R>)> = DEVICES.iter().map(|d| (layout.own(d), Vec::new())).collect();
        files.push((layout.legacy.clone().unwrap(), Vec::new()));
        for record in records {
            let copies = if rng.random_bool(0.3) { 2 } else { 1 };
            for _ in 0..copies {
                let i = rng.random_range(0..files.len());
                files[i].1.push(record.clone());
            }
        }
        let store = FakeStore::new();
        for (name, mut held) in files {
            held.shuffle(rng);
            store.plant(&name, &Json.render(&held).unwrap());
        }
        store
    }

    /// A layout with a legacy file, so the records spread over it too.
    fn layout() -> Layout {
        Layout { prefix: "set-".into(), suffix: ".json".into(), legacy: Some("legacy.json".into()) }
    }

    /// One record per key and device at most, as a device keeps one per key.
    fn pairs(rng: &mut StdRng) -> Vec<(&'static str, &'static str)> {
        KEYS.iter().flat_map(|k| DEVICES.iter().map(move |d| (*k, *d))).filter(|_| rng.random_bool(0.6)).collect()
    }

    #[test]
    fn registers_merge_alike_in_any_order_and_keep_the_newest_of_every_key() {
        let layout = layout();
        for seed in 0..300 {
            let mut rng = StdRng::seed_from_u64(seed);
            // Few times, so equal times are common.
            let records: Vec<Register> = pairs(&mut rng).into_iter().map(|(k, d)| register(k, rng.random_range(0..4), d)).collect();
            let first = registers(&spread(&records, &layout, &mut rng), &layout, &Json).unwrap().unwrap_or_default();
            let second = registers(&spread(&records, &layout, &mut rng), &layout, &Json).unwrap().unwrap_or_default();
            assert_eq!(first, second, "seed {seed}");
            for record in &records {
                let winner = &first[&record.key];
                assert!(winner == record || winner.beats(record), "seed {seed}: {record:?} beats {winner:?}");
            }
            assert_eq!(first.len(), records.iter().map(|r| &r.key).collect::<HashSet<_>>().len(), "seed {seed}: no key is lost");
        }
    }

    #[test]
    fn members_merge_alike_in_any_order_and_follow_the_last_adding_and_removal() {
        let layout = layout();
        for seed in 0..300 {
            let mut rng = StdRng::seed_from_u64(seed);
            let records: Vec<Member> = pairs(&mut rng)
                .into_iter()
                .map(|(k, d)| {
                    let removed = rng.random_bool(0.5).then(|| rng.random_range(0..5));
                    member(k, rng.random_range(0..5), removed, d)
                })
                .collect();
            let first = members(&spread(&records, &layout, &mut rng), &layout, &Json).unwrap().unwrap_or_default();
            let second = members(&spread(&records, &layout, &mut rng), &layout, &Json).unwrap().unwrap_or_default();
            assert_eq!(first, second, "seed {seed}");
            for key in records.iter().map(|r| &r.key).collect::<HashSet<_>>() {
                let of_key = records.iter().filter(|r| &r.key == key);
                let added = of_key.clone().map(|r| r.added).max();
                let removed = of_key.filter_map(|r| r.removed).max();
                // Spec §6.3: in the set when the newest adding is later than the newest removal.
                let present = removed.is_none_or(|removed| added > Some(removed));
                assert_eq!(first[key].present(), present, "seed {seed}, key {key}: {records:?}");
            }
        }
    }
}
