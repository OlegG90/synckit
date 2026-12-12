//! The engine (spec §5): one worker thread that owns the sync work. The app
//! reports what changed; the engine keeps the work as jobs in an outbox saved
//! in `synckit.json`, runs them through the app's handler, retries each
//! failure with a growing wait, holds files on a metered network, and keeps a
//! state per store for the app to show. What a job does is the app's: the
//! engine knows datasets, stores and actions by name only, so a store that is
//! not a file store (the app's own transport) takes part like any other.

use crate::error::{Kind, StoreError};
use crate::file::{self, FileHooks, FileState, Link, Synced};
use crate::lock::Locks;
use crate::store::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The first retry's wait; each failure doubles it, up to `BACKOFF_MAX_MS`.
const BACKOFF_FIRST_MS: u64 = 30_000;
const BACKOFF_MAX_MS: u64 = 30 * 60_000;
/// A store that asks to slow down waits at least this long.
const RATE_LIMIT_MS: u64 = 5 * 60_000;
/// A job that failed this often is dropped until the same work is queued again.
pub const MAX_ATTEMPTS: u32 = 12;
/// How long the worker sleeps with nothing due; it also looks again whether
/// the network lets held files go.
const IDLE_MS: u64 = 60_000;
/// The state file's name in the app's data folder.
pub const STATE_FILE: &str = "synckit.json";
/// The state file's version.
const STATE_VERSION: u32 = 1;

/// What a job does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    Push,
    Pull,
    Upload,
    Download,
    Remove,
    Reconcile,
}

/// One piece of sync work (spec §5.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub dataset: String,
    pub action: Action,
    /// The element the job is about, or none for the whole dataset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The store, or none for work across the stores (a download takes the
    /// first store that has the blob).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    /// What the job carries for the app's handler (the value to push).
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
}

impl Job {
    /// A job with no key, store or payload.
    pub fn new(dataset: &str, action: Action) -> Self {
        Job { dataset: dataset.into(), action, key: None, store: None, payload: Value::Null }
    }

    /// The job about `key`.
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// The job for `store`.
    pub fn store(mut self, store: impl Into<String>) -> Self {
        self.store = Some(store.into());
        self
    }

    /// The job carrying `payload`.
    pub fn payload(mut self, payload: Value) -> Self {
        self.payload = payload;
        self
    }

    /// Two jobs for the same *(dataset, key, store, action)* are the same
    /// work: the newer replaces the waiting one (spec §5.1).
    pub fn same_work(&self, other: &Job) -> bool {
        (&self.dataset, self.action, &self.key, &self.store) == (&other.dataset, other.action, &other.key, &other.store)
    }

    /// Whether two jobs work on the same dataset in the same store, whatever
    /// their action or key: a job without a store works in all of them.
    fn overlaps(&self, other: &Job) -> bool {
        self.dataset == other.dataset && (self.store.is_none() || other.store.is_none() || self.store == other.store)
    }
}

/// A job in the outbox with its retry state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pending {
    pub job: Job,
    /// Failed tries so far; sets how long the next one waits.
    #[serde(default)]
    pub attempts: u32,
    /// Not tried before this time (ms since the epoch).
    #[serde(default)]
    pub not_before: u64,
    /// The last try found the store full: the job waits without counting.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full: bool,
}

impl Pending {
    /// A job due at `not_before`, not tried yet.
    fn new(job: Job, not_before: u64) -> Self {
        Pending { job, attempts: 0, not_before, full: false }
    }
}

/// A dataset as the app declares it (spec §6, §7.1).
#[derive(Debug, Clone)]
pub struct Dataset {
    /// Unique in the app, `[a-z0-9-]+`.
    pub name: &'static str,
    /// How long `changed` waits for no further change before the push (spec §5.2).
    pub settle: Duration,
    /// Whether its jobs move files that wait on a metered network (spec §5.4).
    pub wifi_only: bool,
    /// How often the handler compares local and remote state with nothing
    /// asking (spec §5.2); `None` for never.
    pub reconcile_every: Option<Duration>,
}

/// A store's state, for the app to show (spec §5.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum StoreState {
    /// Nothing ran for it yet, or its last job had nothing to do.
    Unknown,
    /// Synced at that time (ms).
    Idle { last_ok: u64 },
    /// Offline, the store is full, it asks to slow down: the work is kept.
    Waiting { reason: String },
    /// The login is needed again; its jobs wait until the person acts.
    SignIn { message: String },
    /// The certificate is not trusted; its jobs wait until the person acts.
    Certificate { message: String },
    /// The last failure, until a job succeeds.
    Error { message: String, since: u64 },
}

/// What the engine tells the app.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A store's state changed.
    Store { id: String, state: StoreState },
}

/// The app's side of the engine: what jobs do, and what is compared when.
pub trait Handler: Send + Sync {
    /// Does one job. `NotConnected` means there is nothing to do; every other
    /// failure is retried by its kind.
    fn run(&self, job: &Job) -> Result<(), StoreError>;
    /// The stores a dataset's changes go to now (enabled, connected), by id.
    fn stores(&self, dataset: &str) -> Vec<String>;
    /// Compares a dataset's local and remote state and says what is missing;
    /// the engine queues each job unless the same work already waits.
    fn reconcile(&self, dataset: &str) -> Vec<Job> {
        let _ = dataset;
        Vec::new()
    }
    /// The pull when the engine starts (silent: the normal no-network case
    /// just fails).
    fn start(&self) {}
    /// Whether files may move now (an unmetered network, or the person allows
    /// mobile data). Asked only when a `wifi_only` job waits.
    fn files_allowed(&self) -> bool {
        true
    }
    /// After each round: the jobs that ran and how.
    fn ran(&self, results: &[(Job, Result<(), StoreError>)]) {
        let _ = results;
    }
    /// A store's state changed.
    fn event(&self, event: Event) {
        let _ = event;
    }
}

/// What `synckit.json` keeps (spec §5.6). Fields are added, never renamed.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateFile {
    version: u32,
    device_id: String,
    #[serde(default, deserialize_with = "lenient_outbox")]
    outbox: Vec<Pending>,
    /// The stores waiting for the person (a turned-down login, an untrusted
    /// certificate), so a restart doesn't spend their jobs' tries again.
    #[serde(default, skip_serializing_if = "HashMap::is_empty", deserialize_with = "lenient_blocked")]
    blocked: HashMap<String, StoreState>,
    /// What class A remembers of each dataset's file, by dataset and store
    /// (spec §6.1).
    #[serde(default, skip_serializing_if = "HashMap::is_empty", deserialize_with = "lenient_files")]
    files: HashMap<String, HashMap<String, FileState>>,
}

/// Reads class A's files, passing over an entry this version does not know.
fn lenient_files<'de, D: serde::Deserializer<'de>>(d: D) -> Result<HashMap<String, HashMap<String, FileState>>, D::Error> {
    let datasets: HashMap<String, HashMap<String, Value>> = HashMap::deserialize(d)?;
    Ok(datasets
        .into_iter()
        .map(|(dataset, stores)| (dataset, stores.into_iter().filter_map(|(store, e)| Some((store, serde_json::from_value(e).ok()?))).collect()))
        .collect())
}

/// Reads the blocked stores, passing over a state this version does not know.
fn lenient_blocked<'de, D: serde::Deserializer<'de>>(d: D) -> Result<HashMap<String, StoreState>, D::Error> {
    let entries: HashMap<String, Value> = HashMap::deserialize(d)?;
    Ok(entries.into_iter().filter_map(|(id, e)| Some((id, serde_json::from_value(e).ok()?))).filter(|(_, state)| blocks(state)).collect())
}

/// Reads the outbox, passing over entries this version does not know.
fn lenient_outbox<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Pending>, D::Error> {
    let entries: Vec<Value> = Vec::deserialize(d)?;
    Ok(entries.into_iter().filter_map(|e| serde_json::from_value(e).ok()).collect())
}

/// Milliseconds since the epoch.
pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// A new device id: 128 random bits, hex.
fn new_device_id() -> String {
    use rand::RngExt;
    let bits: u128 = rand::rng().random();
    format!("{bits:032x}")
}

/// Reads the state file; a missing one starts empty, a broken one too (it
/// holds nothing that comparing local and remote state can't find again).
fn load(path: &Path) -> StateFile {
    std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// Writes the state file whole, through a temporary file flushed to the disk
/// and a rename, so a crash or a power cut leaves the old one or the new one.
fn save(path: &Path, state: &StateFile) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
    let temp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, path)
}

/// How long a job waits after its `attempts`-th failure of `kind` (spec §5.3).
pub fn backoff(attempts: u32, kind: Kind) -> u64 {
    let wait = BACKOFF_FIRST_MS.saturating_mul(1 << attempts.clamp(1, 10).saturating_sub(1)).min(BACKOFF_MAX_MS);
    match kind {
        Kind::RateLimited { after } => wait.max(RATE_LIMIT_MS).max(after.map_or(0, |a| a.as_millis() as u64)),
        _ => wait,
    }
}

/// Adds a job; the same work already waiting is replaced, due at `not_before`.
pub fn queue(outbox: &mut Vec<Pending>, job: Job, not_before: u64) {
    outbox.retain(|p| !p.job.same_work(&job));
    outbox.push(Pending::new(job, not_before));
}

/// Adds a job unless the same work already waits: a reconcile finds the same
/// work every round, and must not wipe its wait after failures.
/// True when it was added.
pub fn queue_once(outbox: &mut Vec<Pending>, job: Job) -> bool {
    let fresh = !outbox.iter().any(|p| p.job.same_work(&job));
    if fresh {
        outbox.push(Pending::new(job, 0));
    }
    fresh
}

/// Records how a try went. Only the job as it was tried is touched: a newer
/// one queued meanwhile for the same work stays as it was queued.
pub fn settle(outbox: &mut Vec<Pending>, tried: &Pending, result: &Result<(), StoreError>, now: u64) {
    let Some(i) = outbox.iter().position(|p| p.job == tried.job) else { return };
    match result {
        Ok(()) => {
            outbox.remove(i);
        }
        // Nothing to sync with, or a job no try can do (a programming
        // error, reported through the store's state): never retried.
        Err(e) if matches!(e.kind, Kind::NotConnected | Kind::Unsupported) => {
            outbox.remove(i);
        }
        // A full store is no fault of the job: it waits the longest wait,
        // without counting towards giving up, until space frees.
        Err(e) if e.kind == Kind::Full => {
            outbox[i].full = true;
            outbox[i].not_before = now + BACKOFF_MAX_MS;
        }
        Err(e) => {
            let pending = &mut outbox[i];
            pending.full = false;
            pending.attempts += 1;
            if pending.attempts >= MAX_ATTEMPTS {
                outbox.remove(i);
            } else {
                pending.not_before = now + backoff(pending.attempts, e.kind);
            }
        }
    }
}

/// A store's state after a job's result.
fn state_after(result: &Result<(), StoreError>, now: u64, before: &StoreState) -> Option<StoreState> {
    Some(match result {
        Ok(()) => StoreState::Idle { last_ok: now },
        Err(e) => match e.kind {
            Kind::NotConnected => return None,
            Kind::SignIn => StoreState::SignIn { message: e.message.clone() },
            Kind::Certificate => StoreState::Certificate { message: e.message.clone() },
            Kind::Offline | Kind::Full | Kind::RateLimited { .. } | Kind::Busy => StoreState::Waiting { reason: e.message.clone() },
            // A file that is not ours is the file's fault, not the store's.
            Kind::Data | Kind::NotFound | Kind::Changed => return None,
            _ => {
                let since = match before {
                    StoreState::Error { since, .. } => *since,
                    _ => now,
                };
                StoreState::Error { message: e.message.clone(), since }
            }
        },
    })
}

/// Drops what class A remembers that is empty: a file with nothing kept is
/// one not linked.
fn forget_empty(files: &mut HashMap<String, HashMap<String, FileState>>) {
    for stores in files.values_mut() {
        stores.retain(|_, file| *file != FileState::default());
    }
    files.retain(|_, stores| !stores.is_empty());
}

/// Whether a store's state stops its jobs until the person acts (spec §5.3).
fn blocks(state: &StoreState) -> bool {
    matches!(state, StoreState::SignIn { .. } | StoreState::Certificate { .. })
}

/// What the engine shares with its worker.
struct Inner {
    path: PathBuf,
    datasets: Vec<Dataset>,
    handler: Arc<dyn Handler>,
    state: Mutex<StateFile>,
    stores: Mutex<HashMap<String, StoreState>>,
    /// Datasets to compare on the next round.
    reconcile: Mutex<HashSet<String>>,
    /// The jobs a round is running now: the worker's round and one the app
    /// runs itself never work on the same dataset and store at once, and
    /// never wait for each other.
    running: Mutex<Running>,
    /// Rung when `running` counts a change: `drain` waits on it.
    news: Condvar,
    /// Class A passes on one dataset and store run one at a time.
    file_passes: Locks,
    woken: Mutex<bool>,
    bell: Condvar,
    stopping: AtomicBool,
}

/// The jobs rounds are running now, and how many times since the start a
/// round let one go or the outbox may have got more to run.
#[derive(Default)]
struct Running {
    jobs: Vec<Job>,
    changes: u64,
}

impl Running {
    /// Counts a change, and tells a `drain` waiting for one.
    fn changed(&mut self, news: &Condvar) {
        self.changes += 1;
        news.notify_all();
    }
}

/// The running engine; clones share it.
#[derive(Clone)]
pub struct Engine(Arc<Inner>);

impl Engine {
    /// Starts the engine: reads `synckit.json` in `data_dir` (or makes it,
    /// with `device_id` or a new random one), runs the handler's start pull,
    /// then works the outbox in its worker thread.
    pub fn start(data_dir: &Path, device_id: Option<&str>, datasets: Vec<Dataset>, handler: Arc<dyn Handler>) -> io::Result<Engine> {
        let engine = Engine::open(data_dir, device_id, datasets, handler)?;
        let worker = engine.clone();
        std::thread::Builder::new().name("synckit".into()).spawn(move || worker.work())?;
        Ok(engine)
    }

    /// The engine without its worker (tests run rounds by hand).
    fn open(data_dir: &Path, device_id: Option<&str>, datasets: Vec<Dataset>, handler: Arc<dyn Handler>) -> io::Result<Engine> {
        std::fs::create_dir_all(data_dir)?;
        let path = data_dir.join(STATE_FILE);
        let mut state = load(&path);
        let kept = (state.version, state.device_id.clone());
        state.version = STATE_VERSION;
        let stores = state.blocked.clone();
        match device_id {
            Some(id) => state.device_id = id.to_string(),
            None if state.device_id.is_empty() => state.device_id = new_device_id(),
            None => {}
        }
        // A start that changes nothing leaves the file as it is.
        if !path.exists() || kept != (state.version, state.device_id.clone()) {
            save(&path, &state)?;
        }
        let reconcile = datasets.iter().filter(|d| d.reconcile_every.is_some()).map(|d| d.name.to_string()).collect();
        Ok(Engine(Arc::new(Inner {
            path,
            datasets,
            handler,
            state: Mutex::new(state),
            stores: Mutex::new(stores),
            reconcile: Mutex::new(reconcile),
            running: Mutex::default(),
            news: Condvar::new(),
            file_passes: Locks::default(),
            woken: Mutex::new(false),
            bell: Condvar::new(),
            stopping: AtomicBool::new(false),
        })))
    }

    /// This installation's device id.
    pub fn device_id(&self) -> String {
        self.0.state.lock().unwrap().device_id.clone()
    }

    /// Changes the outbox and saves it, in one step. The change holds in
    /// memory even when the file could not be written; the error says so.
    fn update<T>(&self, change: impl FnOnce(&mut Vec<Pending>) -> T) -> io::Result<T> {
        let mut state = self.0.state.lock().unwrap();
        let result = change(&mut state.outbox);
        save(&self.0.path, &state).map(|()| result)
    }

    /// The same, for the engine's own changes: a failed write is logged, and
    /// the next change writes the file again.
    fn update_logged<T>(&self, change: impl FnOnce(&mut Vec<Pending>) -> T) -> Option<T> {
        self.update(change).map_err(|e| eprintln!("synckit: the state file could not be saved: {e}")).ok()
    }

    /// Saves the state as it is now, logging a failed write.
    fn save_logged(&self, state: &StateFile) {
        if let Err(e) = save(&self.0.path, state) {
            eprintln!("synckit: the state file could not be saved: {e}");
        }
    }

    /// Keeps the stores waiting for the person in the state file.
    fn keep_blocks(&self) {
        let blocked: HashMap<String, StoreState> =
            self.0.stores.lock().unwrap().iter().filter(|(_, state)| blocks(state)).map(|(id, state)| (id.clone(), state.clone())).collect();
        let mut state = self.0.state.lock().unwrap();
        if state.blocked != blocked {
            state.blocked = blocked;
            self.save_logged(&state);
        }
    }

    /// The jobs waiting, for the app to show what is pending.
    pub fn outbox(&self) -> Vec<Pending> {
        self.0.state.lock().unwrap().outbox.clone()
    }

    /// Queues jobs (the same work waiting is replaced) and wakes the worker.
    /// An error means `synckit.json` could not be written: the jobs wait in
    /// memory, but would not survive a restart.
    pub fn queue(&self, jobs: impl IntoIterator<Item = Job>) -> io::Result<()> {
        let saved = self.update(|outbox| jobs.into_iter().for_each(|job| queue(outbox, job, 0)));
        self.wake();
        saved
    }

    /// Something changed in a dataset: a push to every store it goes to, once
    /// no further change came for the dataset's settle time (spec §5.2).
    pub fn changed(&self, dataset: &str, key: Option<&str>, payload: Value) {
        let settle = self.dataset(dataset).map_or(0, |d| d.settle.as_millis() as u64);
        let due = now_ms() + settle;
        let stores = self.0.handler.stores(dataset);
        self.update_logged(|outbox| {
            for store in stores {
                let job = Job { dataset: dataset.into(), action: Action::Push, key: key.map(str::to_string), store: Some(store), payload: payload.clone() };
                queue(outbox, job, due);
            }
        });
        self.wake();
    }

    /// Asks for a dataset to be compared on the next round, and wakes the worker.
    pub fn request_reconcile(&self, dataset: &str) {
        self.0.reconcile.lock().unwrap().insert(dataset.into());
        self.wake();
    }

    /// Every dataset compared, every waiting job due, back-off ignored once,
    /// stores waiting for the person tried again, and class A files `verify`
    /// refused checked again on their next pass (spec §5.2).
    pub fn sync_now(&self) {
        self.0.reconcile.lock().unwrap().extend(self.0.datasets.iter().map(|d| d.name.to_string()));
        self.0.stores.lock().unwrap().retain(|_, state| !blocks(state));
        self.keep_blocks();
        self.check_files_again();
        self.update_logged(|outbox| outbox.iter_mut().for_each(|p| p.not_before = 0));
        self.wake();
    }

    /// A store was signed in or set up again: its jobs may run.
    pub fn unblock(&self, store: &str) {
        self.0.stores.lock().unwrap().remove(store);
        self.keep_blocks();
        self.wake();
    }

    /// A store's state.
    pub fn store_state(&self, store: &str) -> StoreState {
        self.0.stores.lock().unwrap().get(store).cloned().unwrap_or(StoreState::Unknown)
    }

    /// Runs one pass for a class A dataset's file at `path` in `store` (spec
    /// §6.1): nothing, an upload, a download or the app's merge, decided from
    /// what SyncKit remembers of the file there, which it keeps in
    /// `synckit.json` whatever the pass returns. For the app's `run(job)`.
    /// The first pass after the start or `sync_now` reads the remote file
    /// whole; later ones skip reading it while the store names it unchanged.
    pub fn sync_file(&self, dataset: &str, store: &dyn Store, path: &str, hooks: &dyn FileHooks) -> Result<Synced, StoreError> {
        self.with_file(dataset, store.id(), |state| match file::unchanged(store, path, state, hooks)? {
            true => Ok(Synced::Nothing),
            false => file::sync_file(store, path, state, hooks),
        })
    }

    /// Links a class A dataset's file at `path` in `store` with the local one
    /// the way the person chose, after `sync_file` answered `Differs` or
    /// `Missing`.
    pub fn link_file(&self, dataset: &str, store: &dyn Store, path: &str, hooks: &dyn FileHooks, how: Link) -> Result<Synced, StoreError> {
        self.with_file(dataset, store.id(), |state| file::link_file(store, path, state, hooks, how))
    }

    /// Forgets what SyncKit remembers of a class A dataset's file in a store
    /// (a store disconnected, a file unlinked): the next pass links it anew.
    /// It waits for a pass on the same file that is running.
    pub fn forget_file(&self, dataset: &str, store: &str) {
        self.with_file(dataset, store, |file| *file = FileState::default());
    }

    /// Runs `pass` on what class A remembers of a dataset's file and a store,
    /// and keeps what it changed. Passes on one file run one at a time, so
    /// each starts from what the last one kept; a hook of the pass must not
    /// call `sync_file`, `link_file` or `forget_file` for the same file.
    fn with_file<T>(&self, dataset: &str, store: &str, pass: impl FnOnce(&mut FileState) -> T) -> T {
        self.0.file_passes.one_at_a_time((dataset, store), || {
            let before = self.0.state.lock().unwrap().files.get(dataset).and_then(|stores| stores.get(store)).cloned().unwrap_or_default();
            let mut file = before.clone();
            let done = pass(&mut file);
            self.keep_file(dataset, store, file, Some(&before));
            done
        })
    }

    /// Keeps what class A remembers of a dataset's file and a store, saving
    /// `synckit.json` when it changed; an empty state forgets it. With the
    /// state a pass started from, only what the pass changed is kept, so a
    /// change made meanwhile (`sync_now` forgetting a refusal) stays. A failed
    /// save is logged: the next start then decides as if the last sync had
    /// not happened, which a merge puts right.
    fn keep_file(&self, dataset: &str, store: &str, mut file: FileState, before: Option<&FileState>) {
        let mut state = self.0.state.lock().unwrap();
        let kept = state.files.get(dataset).and_then(|stores| stores.get(store)).cloned().unwrap_or_default();
        if let Some(before) = before {
            // A revision goes with the sync or the refusal it names: one the
            // pass only settled is kept while what it settled for is still there.
            if (&file.hash, &file.mark) == (&before.hash, &before.mark) {
                (file.hash, file.mark) = (kept.hash.clone(), kept.mark.clone());
                let settled = file.revision != before.revision && (&kept.hash, &kept.mark, &kept.refused) == (&before.hash, &before.mark, &before.refused);
                if !settled {
                    file.revision = kept.revision.clone();
                }
            }
            if (&file.refused, &file.reason) == (&before.refused, &before.reason) {
                (file.refused, file.reason) = (kept.refused.clone(), kept.reason.clone());
            }
        }
        if kept == file {
            return;
        }
        // The revision is not saved: a change to it alone writes nothing.
        let saved = (&kept.hash, &kept.mark, &kept.refused, &kept.reason) != (&file.hash, &file.mark, &file.refused, &file.reason);
        state.files.entry(dataset.to_string()).or_default().insert(store.to_string(), file);
        forget_empty(&mut state.files);
        if saved {
            self.save_logged(&state);
        }
    }

    /// Has every class A file read whole on its next pass, and each remote
    /// file the app's `verify` refused checked again: the person may have
    /// given what it needed.
    fn check_files_again(&self) {
        let mut state = self.0.state.lock().unwrap();
        let mut forgot = false;
        for file in state.files.values_mut().flat_map(|stores| stores.values_mut()) {
            file.revision = None;
            file.reason = None;
            forgot |= file.refused.take().is_some();
        }
        if forgot {
            forget_empty(&mut state.files);
            self.save_logged(&state);
        }
    }

    /// Looks at the outbox now (the app came to the front, the network came back).
    pub fn wake(&self) {
        self.0.running.lock().unwrap().changed(&self.0.news);
        *self.0.woken.lock().unwrap() = true;
        self.0.bell.notify_one();
    }

    /// Runs the due jobs `pick` chooses, in the caller's thread. It never
    /// waits for the worker's round: a job on a dataset and store the worker
    /// is working on is left to it. An app that is closing calls `drain`.
    pub fn run_now(&self, pick: impl Fn(&Job) -> bool) {
        self.round(now_ms(), pick);
    }

    /// Runs the jobs `pick` chooses that may run now, in the caller's thread,
    /// waiting for the worker where it holds their dataset and store, until
    /// none of them may run now or `deadline` passes: an app that is closing
    /// pushes what it owes. A job that fails waits for its next try, and a
    /// job of a stopped store or a file job on a metered network waits too,
    /// so neither holds the call up; no job starts after `deadline`, though
    /// one started runs to its end. Returns the jobs `pick` chooses still in
    /// the outbox, which the next start runs; one the worker is still
    /// running is among them until it ends.
    pub fn drain(&self, pick: impl Fn(&Job) -> bool, deadline: Instant) -> Vec<Pending> {
        while let Some(seen) = self.round_until(now_ms(), &pick, Some(deadline)) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let running = self.0.running.lock().unwrap();
            drop(self.0.news.wait_timeout_while(running, left, |r| r.changes == seen).unwrap());
        }
        self.outbox().into_iter().filter(|p| pick(&p.job)).collect()
    }

    /// Stops the worker after the round it is in, without waiting for it:
    /// `drain` first when the queued work should go. The worker holds the
    /// engine and its handler, so an engine dropped without `stop` works on
    /// until the process ends.
    pub fn stop(&self) {
        self.0.stopping.store(true, Ordering::SeqCst);
        self.wake();
    }

    /// The dataset declared under this name.
    fn dataset(&self, name: &str) -> Option<&Dataset> {
        self.0.datasets.iter().find(|d| d.name == name)
    }

    /// Whether a job moves files that wait on a metered network.
    fn moves_files(&self, job: &Job) -> bool {
        self.dataset(&job.dataset).is_some_and(|d| d.wifi_only)
    }

    /// Whether a job may run at `now`: due, its store not waiting for the
    /// person, and a file job only when files may move.
    fn runnable(&self, pending: &Pending, now: u64, files_allowed: bool, blocked: &HashSet<String>) -> bool {
        pending.not_before <= now
            && pending.job.store.as_ref().is_none_or(|s| !blocked.contains(s))
            && (files_allowed || !self.moves_files(&pending.job))
    }

    /// Whether files may move; the handler is asked only when a file job waits.
    fn files_allowed(&self, pick: &impl Fn(&Job) -> bool) -> bool {
        let waiting = self.0.state.lock().unwrap().outbox.iter().any(|p| self.moves_files(&p.job) && pick(&p.job));
        waiting && self.0.handler.files_allowed()
    }

    /// The stores whose jobs wait for the person.
    fn blocked(&self) -> HashSet<String> {
        self.0.stores.lock().unwrap().iter().filter(|(_, state)| blocks(state)).map(|(id, _)| id.clone()).collect()
    }

    /// Takes the jobs that may run at `now` and that `pick` chooses, leaving
    /// out those on a dataset and store another round is working on: they
    /// stay for the next round. Also says whether it left one out, and the
    /// count of changes when it looked.
    fn claim(&self, now: u64, pick: &impl Fn(&Job) -> bool) -> (Vec<Pending>, bool, u64) {
        let files_allowed = self.files_allowed(pick);
        let blocked = self.blocked();
        let mut running = self.0.running.lock().unwrap();
        let mut held = false;
        let due: Vec<Pending> = self
            .0
            .state
            .lock()
            .unwrap()
            .outbox
            .iter()
            .filter(|p| self.runnable(p, now, files_allowed, &blocked) && pick(&p.job))
            .filter(|p| {
                let busy = running.jobs.iter().any(|r| r.overlaps(&p.job));
                held |= busy;
                !busy
            })
            .cloned()
            .collect();
        running.jobs.extend(due.iter().map(|p| p.job.clone()));
        (due, held, running.changes)
    }

    /// Runs every job that may run at `now` and that `pick` chooses, once.
    fn round(&self, now: u64, pick: impl Fn(&Job) -> bool) {
        self.round_until(now, &pick, None);
    }

    /// Runs every job that may run at `now` and that `pick` chooses, once,
    /// starting none after `deadline`. Each outcome is recorded as it comes, and
    /// the job's dataset and store are let go then, for the other round. A
    /// job that panics counts as failed, so one bad job never stops the
    /// engine. A store that turns its login down holds its other jobs from
    /// then on; once a store says it is full, that round's other file jobs for
    /// it wait with it. Returns, unless it found nothing to run or to wait
    /// for, the count of changes when it looked: once that count moves, there
    /// may be more to run.
    fn round_until(&self, now: u64, pick: &impl Fn(&Job) -> bool, deadline: Option<Instant>) -> Option<u64> {
        let (due, held, seen) = self.claim(now, pick);
        if due.is_empty() {
            return held.then_some(seen);
        }
        let mut results = Vec::new();
        let mut full: HashSet<String> = HashSet::new();
        for tried in &due {
            let late = deadline.is_some_and(|deadline| Instant::now() >= deadline);
            if late || tried.job.store.as_ref().is_some_and(|s| blocks(&self.store_state(s))) {
                self.let_go(&tried.job);
                continue;
            }
            let skip = self.moves_files(&tried.job) && tried.job.store.as_ref().is_some_and(|s| full.contains(s));
            let result = if skip {
                Err(StoreError::new(Kind::Full, "The store is full."))
            } else {
                catch_unwind(AssertUnwindSafe(|| self.0.handler.run(&tried.job)))
                    .unwrap_or_else(|_| Err(StoreError::other("The job failed unexpectedly.")))
            };
            if let (Err(e), Some(store)) = (&result, &tried.job.store) {
                if e.kind == Kind::Full {
                    full.insert(store.clone());
                }
            }
            if !skip {
                self.note(&tried.job, &result, now);
            }
            // Settled before it is let go, so no other round runs it again.
            self.update_logged(|outbox| settle(outbox, tried, &result, now));
            self.let_go(&tried.job);
            results.push((tried.job.clone(), result));
        }
        if !results.is_empty() {
            self.0.handler.ran(&results);
        }
        Some(seen)
    }

    /// Lets the other round take a job's dataset and store again.
    fn let_go(&self, job: &Job) {
        let mut running = self.0.running.lock().unwrap();
        if let Some(i) = running.jobs.iter().position(|r| r == job) {
            running.jobs.remove(i);
        }
        running.changed(&self.0.news);
    }

    /// Updates the store's state after a job, and tells the app when it changed.
    fn note(&self, job: &Job, result: &Result<(), StoreError>, now: u64) {
        let Some(store) = &job.store else { return };
        let mut stores = self.0.stores.lock().unwrap();
        let before = stores.get(store).cloned().unwrap_or(StoreState::Unknown);
        let Some(after) = state_after(result, now, &before) else { return };
        let changed = std::mem::discriminant(&before) != std::mem::discriminant(&after) || !matches!(after, StoreState::Idle { .. });
        let block_changed = blocks(&before) != blocks(&after);
        stores.insert(store.clone(), after.clone());
        drop(stores);
        if block_changed {
            self.keep_blocks();
        }
        if changed {
            self.0.handler.event(Event::Store { id: store.clone(), state: after });
        }
    }

    /// Compares the datasets asked for, and those whose interval has passed.
    fn reconcile(&self, now: u64, last: &mut HashMap<&'static str, u64>) {
        let mut asked = std::mem::take(&mut *self.0.reconcile.lock().unwrap());
        for dataset in &self.0.datasets {
            let every = dataset.reconcile_every.map(|d| d.as_millis() as u64);
            if every.is_some_and(|every| now.saturating_sub(*last.get(dataset.name).unwrap_or(&0)) >= every) {
                asked.insert(dataset.name.to_string());
            }
        }
        for dataset in &self.0.datasets {
            if !asked.contains(dataset.name) {
                continue;
            }
            last.insert(dataset.name, now);
            let jobs = catch_unwind(AssertUnwindSafe(|| self.0.handler.reconcile(dataset.name))).unwrap_or_default();
            // The same work found again changes nothing, and writes nothing.
            let mut state = self.0.state.lock().unwrap();
            if jobs.into_iter().fold(false, |added, job| queue_once(&mut state.outbox, job) | added) {
                self.save_logged(&state);
            }
        }
    }

    /// How long the worker may sleep: until the next job that can run is due,
    /// at most `IDLE_MS`.
    fn sleep_for(&self, now: u64) -> u64 {
        let files_allowed = self.files_allowed(&|_| true);
        let blocked = self.blocked();
        let next = self
            .0
            .state
            .lock()
            .unwrap()
            .outbox
            .iter()
            .filter(|p| (files_allowed || !self.moves_files(&p.job)) && p.job.store.as_ref().is_none_or(|s| !blocked.contains(s)))
            .map(|p| p.not_before)
            .min();
        next.map_or(IDLE_MS, |due| due.saturating_sub(now)).clamp(1_000, IDLE_MS)
    }

    /// Sleeps up to `ms`, or until woken.
    fn sleep(&self, ms: u64) {
        let woken = self.0.woken.lock().unwrap();
        let (mut woken, _) = self.0.bell.wait_timeout_while(woken, Duration::from_millis(ms), |w| !*w).unwrap();
        *woken = false;
    }

    /// The worker: the start pull, then rounds until stopped.
    fn work(&self) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.0.handler.start()));
        let mut last = HashMap::new();
        while !self.0.stopping.load(Ordering::SeqCst) {
            self.reconcile(now_ms(), &mut last);
            self.round(now_ms(), |_| true);
            self.sleep(self.sleep_for(now_ms()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classes::{registers, write_own, Json, Layout, Register};
    use crate::fake::{FakeStore, Op};
    use std::sync::PoisonError;

    fn push(store: &str, key: &str) -> Job {
        Job::new("positions", Action::Push).key(key).store(store)
    }

    /// How a test handler answers a job.
    type Answer = Box<dyn FnMut(&Job) -> Result<(), StoreError> + Send>;

    /// A handler that answers every job with what `answer` says, and keeps
    /// what ran and what it was told.
    struct Script {
        answer: Mutex<Answer>,
        ran: Mutex<Vec<Job>>,
        events: Mutex<Vec<Event>>,
        files: AtomicBool,
    }

    impl Script {
        fn new(answer: impl FnMut(&Job) -> Result<(), StoreError> + Send + 'static) -> Arc<Script> {
            Arc::new(Script { answer: Mutex::new(Box::new(answer)), ran: Mutex::default(), events: Mutex::default(), files: AtomicBool::new(true) })
        }
    }

    impl Handler for Script {
        fn run(&self, job: &Job) -> Result<(), StoreError> {
            self.ran.lock().unwrap().push(job.clone());
            // A job that panics poisons the lock; the next job still gets an answer.
            (self.answer.lock().unwrap_or_else(PoisonError::into_inner))(job)
        }
        fn stores(&self, _dataset: &str) -> Vec<String> {
            vec!["dropbox".into(), "kosync".into()]
        }
        fn reconcile(&self, dataset: &str) -> Vec<Job> {
            vec![Job::new(dataset, Action::Upload).key("fp").store("dropbox")]
        }
        fn files_allowed(&self) -> bool {
            self.files.load(Ordering::SeqCst)
        }
        fn event(&self, event: Event) {
            self.events.lock().unwrap().push(event);
        }
    }

    fn datasets() -> Vec<Dataset> {
        vec![
            Dataset { name: "positions", settle: Duration::ZERO, wifi_only: false, reconcile_every: None },
            Dataset { name: "files", settle: Duration::ZERO, wifi_only: true, reconcile_every: Some(Duration::from_secs(600)) },
        ]
    }

    fn engine(dir: &Path, handler: Arc<Script>) -> Engine {
        Engine::open(dir, Some("pc"), datasets(), handler).unwrap()
    }

    #[test]
    fn a_newer_change_replaces_the_waiting_one_per_store() {
        let mut outbox = Vec::new();
        queue(&mut outbox, push("kosync", "fp").payload(serde_json::json!("a")), 0);
        queue(&mut outbox, push("dropbox", "fp"), 0);
        outbox[0].attempts = 3;
        queue(&mut outbox, push("kosync", "fp").payload(serde_json::json!("b")), 0);
        assert_eq!(outbox.len(), 2);
        let kosync = outbox.iter().find(|p| p.job.store.as_deref() == Some("kosync")).unwrap();
        assert_eq!((kosync.job.payload.clone(), kosync.attempts), (serde_json::json!("b"), 0));
    }

    #[test]
    fn failures_wait_longer_each_time_and_rate_limits_longer_still() {
        assert_eq!(backoff(1, Kind::Offline), 30_000);
        assert_eq!(backoff(2, Kind::Offline), 60_000);
        assert_eq!(backoff(3, Kind::Http { status: 500 }), 120_000);
        assert_eq!(backoff(40, Kind::Offline), BACKOFF_MAX_MS);
        assert_eq!(backoff(1, Kind::RateLimited { after: None }), RATE_LIMIT_MS);
        assert_eq!(backoff(1, Kind::RateLimited { after: Some(Duration::from_secs(900)) }), 900_000);
    }

    #[test]
    fn a_try_settles_only_the_job_it_tried() {
        let mut outbox = Vec::new();
        queue(&mut outbox, push("kosync", "fp").payload(serde_json::json!("a")), 0);
        let tried = outbox[0].clone();
        queue(&mut outbox, push("kosync", "fp").payload(serde_json::json!("b")), 0);
        settle(&mut outbox, &tried, &Ok(()), 1_000);
        assert_eq!(outbox.len(), 1, "the newer one still goes");
        let tried = outbox[0].clone();
        settle(&mut outbox, &tried, &Err(StoreError::offline("no")), 1_000);
        assert_eq!((outbox[0].attempts, outbox[0].not_before), (1, 31_000));
    }

    #[test]
    fn a_full_store_keeps_the_job_waiting_without_giving_up() {
        let mut outbox = Vec::new();
        queue(&mut outbox, Job::new("files", Action::Upload).key("fp"), 0);
        for _ in 0..MAX_ATTEMPTS + 2 {
            let tried = outbox[0].clone();
            settle(&mut outbox, &tried, &Err(StoreError::new(Kind::Full, "full")), 0);
        }
        assert_eq!((outbox.len(), outbox[0].full, outbox[0].not_before), (1, true, BACKOFF_MAX_MS));
    }

    #[test]
    fn a_job_that_keeps_failing_is_dropped_and_one_without_a_login_at_once() {
        let mut outbox = Vec::new();
        queue(&mut outbox, Job::new("files", Action::Download).key("fp"), 0);
        for _ in 0..MAX_ATTEMPTS {
            let tried = outbox[0].clone();
            settle(&mut outbox, &tried, &Err(StoreError::new(Kind::Http { status: 500 }, "no")), 0);
        }
        assert!(outbox.is_empty());
        queue(&mut outbox, push("dropbox", "fp"), 0);
        let tried = outbox[0].clone();
        settle(&mut outbox, &tried, &Err(StoreError::new(Kind::NotConnected, "no")), 0);
        assert!(outbox.is_empty());
    }

    #[test]
    fn the_outbox_survives_a_restart_and_the_device_id_stays() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Err(StoreError::offline("no")));
        let first = Engine::open(dir.path(), None, datasets(), script.clone()).unwrap();
        let id = first.device_id();
        assert_eq!(id.len(), 32);
        first.changed("positions", Some("fp"), serde_json::json!({ "cfi": "a" }));
        let again = Engine::open(dir.path(), None, datasets(), script).unwrap();
        assert_eq!(again.device_id(), id);
        assert_eq!(again.outbox().len(), 2, "one push per store");
    }

    /// A local file of class A in memory, its mark the bytes themselves.
    struct LocalFile(Mutex<Vec<u8>>);

    /// A local file that runs `meanwhile` inside a pass, each time the pass
    /// checks the mark.
    struct Meanwhile<'a, F: Fn()>(&'a LocalFile, F);
    impl<F: Fn()> FileHooks for Meanwhile<'_, F> {
        fn read_local(&self) -> Result<crate::file::Local, String> {
            self.0.read_local()
        }
        fn local_changed_since(&self, mark: &str) -> bool {
            (self.1)();
            self.0.local_changed_since(mark)
        }
        fn verify(&self, remote: &[u8]) -> crate::file::Verdict {
            self.0.verify(remote)
        }
        fn merge(&self, local: &[u8], remote: &[u8]) -> crate::file::Merge {
            self.0.merge(local, remote)
        }
        fn replace_local(&self, bytes: &[u8], mark: &str) -> Result<Option<String>, String> {
            self.0.replace_local(bytes, mark)
        }
    }

    impl FileHooks for LocalFile {
        fn read_local(&self) -> Result<crate::file::Local, String> {
            let bytes = self.0.lock().unwrap().clone();
            Ok(crate::file::Local { mark: String::from_utf8(bytes.clone()).unwrap(), bytes })
        }
        fn local_changed_since(&self, mark: &str) -> bool {
            *self.0.lock().unwrap() != mark.as_bytes()
        }
        fn verify(&self, remote: &[u8]) -> crate::file::Verdict {
            if remote.starts_with(b"bad") {
                crate::file::Verdict::Refuse("not this app's".into())
            } else {
                crate::file::Verdict::Accept
            }
        }
        fn merge(&self, _: &[u8], _: &[u8]) -> crate::file::Merge {
            crate::file::Merge::Defer
        }
        fn replace_local(&self, bytes: &[u8], mark: &str) -> Result<Option<String>, String> {
            if self.local_changed_since(mark) {
                return Ok(None);
            }
            *self.0.lock().unwrap() = bytes.to_vec();
            Ok(Some(String::from_utf8(bytes.to_vec()).unwrap()))
        }
    }

    #[test]
    fn what_class_a_remembers_survives_a_restart_and_can_be_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Ok(()));
        let (store, local) = (FakeStore::new(), LocalFile(Mutex::new(b"a".to_vec())));
        let first = Engine::open(dir.path(), Some("pc"), datasets(), script.clone()).unwrap();
        assert_eq!(first.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Uploaded));
        let saved = || -> Value { serde_json::from_slice(&std::fs::read(dir.path().join(STATE_FILE)).unwrap()).unwrap() };
        assert!(saved()["files"]["notes"]["fake"]["hash"].is_string());
        store.plant("notes.dat", b"b");
        let again = Engine::open(dir.path(), None, datasets(), script.clone()).unwrap();
        assert_eq!(again.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Downloaded), "the last sync is remembered");
        again.forget_file("notes", "fake");
        assert_eq!(saved().get("files"), None, "nothing left of it");
        store.plant("notes.dat", b"c");
        assert_eq!(again.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Differs), "linked anew");
        // A file this version cannot read is passed over; the rest of the state stays.
        let mut changed = saved();
        changed["files"] = serde_json::json!({ "notes": { "fake": { "hash": { "later": 1 } } } });
        changed["outbox"] = serde_json::json!([{ "job": { "dataset": "positions", "action": "push" }, "attempts": 0, "notBefore": 0 }]);
        std::fs::write(dir.path().join(STATE_FILE), serde_json::to_vec(&changed).unwrap()).unwrap();
        let third = Engine::open(dir.path(), None, datasets(), script).unwrap();
        assert_eq!(third.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Differs));
        assert_eq!(third.outbox().len(), 1);
    }

    #[test]
    fn a_pass_skips_reading_an_unchanged_file_except_after_a_start_or_sync_now() {
        let dir = tempfile::tempdir().unwrap();
        let (store, local) = (FakeStore::new(), LocalFile(Mutex::new(b"a".to_vec())));
        let engine = Engine::open(dir.path(), Some("pc"), datasets(), Script::new(|_| Ok(()))).unwrap();
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Uploaded));
        let reads = store.reads();
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Nothing));
        assert_eq!(store.reads(), reads, "the store's revision said enough");
        store.plant("notes.dat", b"c");
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Downloaded), "another revision is read");
        let reads = store.reads();
        engine.sync_now();
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Nothing));
        assert_eq!(store.reads(), reads + 1, "read whole after sync_now");
        let again = Engine::open(dir.path(), None, datasets(), Script::new(|_| Ok(()))).unwrap();
        assert_eq!(again.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Nothing));
        assert_eq!(store.reads(), reads + 2, "read whole after a start");
        assert_eq!(again.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Nothing));
        assert_eq!(store.reads(), reads + 2);
    }

    #[test]
    fn sync_now_has_a_refused_file_checked_again() {
        let dir = tempfile::tempdir().unwrap();
        let (store, local) = (FakeStore::new(), LocalFile(Mutex::new(b"a".to_vec())));
        let engine = Engine::open(dir.path(), Some("pc"), datasets(), Script::new(|_| Ok(()))).unwrap();
        engine.sync_file("notes", &store, "notes.dat", &local).unwrap();
        store.plant("notes.dat", b"bad");
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local).unwrap_err().kind, Kind::Data);
        let refused = || -> Option<Value> {
            let saved: Value = serde_json::from_slice(&std::fs::read(dir.path().join(STATE_FILE)).unwrap()).unwrap();
            saved["files"]["notes"]["fake"].get("refused").cloned()
        };
        assert!(refused().is_some());
        engine.sync_now();
        assert_eq!(refused(), None, "forgotten, and saved so");
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local).unwrap_err().kind, Kind::Data, "checked again, and refused again");
        assert!(refused().is_some());
        assert_eq!(store.bytes("notes.dat").unwrap(), b"bad", "never written over");
        // The person asks while a pass that still knows the refusal runs (the
        // same bytes again, so the pass reads them).
        store.plant("notes.dat", b"bad");
        let asks_meanwhile = Meanwhile(&local, || engine.sync_now());
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &asks_meanwhile).unwrap_err().kind, Kind::Data);
        assert_eq!(refused(), None, "the pass did not put the refusal back");
    }

    #[test]
    fn a_refusal_forgotten_during_a_pass_stays_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let (store, local) = (FakeStore::new(), LocalFile(Mutex::new(b"a".to_vec())));
        let engine = Engine::open(dir.path(), Some("pc"), datasets(), Script::new(|_| Ok(()))).unwrap();
        engine.sync_file("notes", &store, "notes.dat", &local).unwrap();
        store.plant("notes.dat", b"bad");
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local).unwrap_err().kind, Kind::Data);
        let kept = || engine.0.state.lock().unwrap().files["notes"]["fake"].clone();
        let before = kept();
        assert!(before.refused.is_some() && before.revision.is_some());
        // A pass that failed after a stat changes nothing; `sync_now` ran meanwhile.
        engine.sync_now();
        engine.keep_file("notes", "fake", before.clone(), Some(&before));
        let after = kept();
        assert_eq!((after.refused, after.reason, after.revision), (None, None, None));
        // One that read the refused bytes again under a new tag, likewise.
        let mut read = before.clone();
        read.revision = Some(crate::store::Revision::Strong("\"9\"".into()));
        engine.keep_file("notes", "fake", read, Some(&before));
        assert_eq!(kept().revision, None, "the refused file's tag went with its refusal");
    }

    #[test]
    fn a_refusal_keeps_its_reason_and_skips_reads_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (store, local) = (FakeStore::new(), LocalFile(Mutex::new(b"a".to_vec())));
        let engine = Engine::open(dir.path(), Some("pc"), datasets(), Script::new(|_| Ok(()))).unwrap();
        engine.sync_file("notes", &store, "notes.dat", &local).unwrap();
        store.plant("notes.dat", b"bad");
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local).unwrap_err().message, "not this app's");
        let reads = store.reads();
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local).unwrap_err().message, "not this app's");
        assert_eq!(store.reads(), reads, "the store named it unchanged");
        drop(engine);
        let engine = Engine::open(dir.path(), Some("pc"), datasets(), Script::new(|_| Ok(()))).unwrap();
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local).unwrap_err().message, "not this app's", "after a start too");
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local).unwrap_err().message, "not this app's");
        assert_eq!(store.reads(), reads + 1, "read once after the start: the tag of that read is kept");
    }

    #[test]
    fn a_round_runs_due_jobs_and_keeps_failures_for_later() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|job| match job.store.as_deref() {
            Some("kosync") => Err(StoreError::offline("no network")),
            _ => Ok(()),
        });
        let engine = engine(dir.path(), script.clone());
        engine.changed("positions", Some("fp"), Value::Null);
        engine.round(now_ms(), |_| true);
        let left = engine.outbox();
        assert_eq!(left.len(), 1);
        assert_eq!((left[0].job.store.as_deref(), left[0].attempts), (Some("kosync"), 1));
        assert!(matches!(engine.store_state("dropbox"), StoreState::Idle { .. }));
        assert!(matches!(engine.store_state("kosync"), StoreState::Waiting { .. }));
        // Not due yet: nothing runs.
        engine.round(now_ms(), |_| true);
        assert_eq!(script.ran.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_turned_down_login_stops_the_store_until_the_person_acts() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Err(StoreError::new(Kind::SignIn, "sign in again")));
        let engine = engine(dir.path(), script.clone());
        engine.queue([push("dropbox", "fp")]).unwrap();
        engine.round(now_ms(), |_| true);
        engine.update(|outbox| outbox[0].not_before = 0).unwrap();
        engine.round(now_ms(), |_| true);
        assert_eq!(script.ran.lock().unwrap().len(), 1, "blocked until the person acts");
        assert!(matches!(script.events.lock().unwrap()[0], Event::Store { ref id, state: StoreState::SignIn { .. } } if id == "dropbox"));
        engine.unblock("dropbox");
        engine.round(now_ms(), |_| true);
        assert_eq!(script.ran.lock().unwrap().len(), 2);
    }

    #[test]
    fn files_wait_for_an_allowed_network_without_counting_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Ok(()));
        script.files.store(false, Ordering::SeqCst);
        let engine = engine(dir.path(), script.clone());
        engine.queue([Job::new("files", Action::Upload).key("fp").store("dropbox"), push("dropbox", "fp")]).unwrap();
        engine.round(now_ms(), |_| true);
        let left = engine.outbox();
        assert_eq!((left.len(), left[0].attempts), (1, 0), "the position went, the file waits");
        script.files.store(true, Ordering::SeqCst);
        engine.round(now_ms(), |_| true);
        assert!(engine.outbox().is_empty());
    }

    #[test]
    fn a_full_store_holds_the_rounds_other_files_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Err(StoreError::new(Kind::Full, "full")));
        let engine = engine(dir.path(), script.clone());
        engine.queue([Job::new("files", Action::Upload).key("a").store("dropbox"), Job::new("files", Action::Upload).key("b").store("dropbox")]).unwrap();
        engine.round(now_ms(), |_| true);
        assert_eq!(script.ran.lock().unwrap().len(), 1, "the second file was not sent to be refused");
        assert!(engine.outbox().iter().all(|p| p.full));
    }

    #[test]
    fn a_block_lasts_through_a_restart_and_holds_the_rounds_other_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Err(StoreError::new(Kind::SignIn, "sign in again")));
        let engine = engine(dir.path(), script.clone());
        engine.queue([push("dropbox", "a"), push("dropbox", "b")]).unwrap();
        engine.round(now_ms(), |_| true);
        assert_eq!(script.ran.lock().unwrap().len(), 1, "the second job waits with the store");
        assert!(engine.outbox().iter().all(|p| p.attempts <= 1));
        let again = Engine::open(dir.path(), Some("pc"), datasets(), script.clone()).unwrap();
        assert!(matches!(again.store_state("dropbox"), StoreState::SignIn { .. }));
        again.unblock("dropbox");
        let third = Engine::open(dir.path(), Some("pc"), datasets(), script).unwrap();
        assert_eq!(third.store_state("dropbox"), StoreState::Unknown);
    }

    #[test]
    fn a_full_store_never_holds_jobs_spread_over_the_stores() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Err(StoreError::new(Kind::Full, "full")));
        let engine = engine(dir.path(), script.clone());
        engine.queue([Job::new("files", Action::Upload).key("a"), Job::new("files", Action::Upload).key("b")]).unwrap();
        engine.round(now_ms(), |_| true);
        assert_eq!(script.ran.lock().unwrap().len(), 2, "the app knows which store was full, not the engine");
    }

    #[test]
    fn a_job_no_try_can_do_is_never_retried() {
        let mut outbox = Vec::new();
        queue(&mut outbox, push("dropbox", "fp"), 0);
        let tried = outbox[0].clone();
        settle(&mut outbox, &tried, &Err(StoreError::new(Kind::Unsupported, "no")), 0);
        assert!(outbox.is_empty());
    }

    /// A handler whose uploads wait for a gate, as a big file takes time.
    struct Gated {
        gate: Arc<Mutex<()>>,
        ran: Mutex<Vec<Job>>,
    }

    impl Handler for Gated {
        fn run(&self, job: &Job) -> Result<(), StoreError> {
            self.ran.lock().unwrap().push(job.clone());
            if job.action == Action::Upload {
                drop(self.gate.lock().unwrap());
            }
            Ok(())
        }
        fn stores(&self, _dataset: &str) -> Vec<String> {
            Vec::new()
        }
    }

    #[test]
    fn the_apps_own_round_never_waits_for_the_workers() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let (engine, handler, busy) = worker_inside_big_upload(dir.path(), &gate);
        engine.queue([push("kosync", "fp")]).unwrap();
        engine.run_now(|job| job.action == Action::Push);
        assert_eq!(engine.outbox().len(), 1, "the position went while the upload still runs");
        engine.run_now(|_| true);
        assert_eq!(handler.ran.lock().unwrap().len(), 2, "the upload running in the worker is not taken twice");
        drop(held);
        busy.join().unwrap();
        assert!(engine.outbox().is_empty());
    }

    #[test]
    fn a_round_leaves_out_a_dataset_and_store_the_other_round_works_on() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let (engine, _, busy) = worker_inside_big_upload(dir.path(), &gate);
        // Not uploads, which the handler holds: a wrong claim runs them instead of hanging.
        let other_action = Job::new("files", Action::Download).key("big").store("dropbox");
        let other_key = Job::new("files", Action::Download).key("small").store("dropbox");
        let every_store = Job::new("files", Action::Download).key("small");
        let other_store = Job::new("files", Action::Download).key("small").store("gdrive");
        engine.queue([other_action.clone(), other_key.clone(), every_store.clone(), other_store.clone()]).unwrap();
        engine.run_now(|_| true);
        let left: Vec<Job> = engine.outbox().into_iter().map(|p| p.job).collect();
        for job in [&other_action, &other_key, &every_store] {
            assert!(left.contains(job), "{job:?} waits for the next round");
        }
        assert!(!left.contains(&other_store), "another store goes on");
        drop(held);
        busy.join().unwrap();
        engine.run_now(|_| true);
        assert!(engine.outbox().is_empty());
    }

    /// An engine whose worker round is inside an upload of "big" in files and
    /// dropbox, held there while the caller holds `gate`.
    fn worker_inside_big_upload(dir: &Path, gate: &Arc<Mutex<()>>) -> (Engine, Arc<Gated>, std::thread::JoinHandle<()>) {
        let handler = Arc::new(Gated { gate: gate.clone(), ran: Mutex::default() });
        let engine = Engine::open(dir, Some("pc"), datasets(), handler.clone()).unwrap();
        engine.queue([Job::new("files", Action::Upload).key("big").store("dropbox")]).unwrap();
        let worker = engine.clone();
        let busy = std::thread::spawn(move || worker.round(now_ms(), |_| true));
        while handler.ran.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        (engine, handler, busy)
    }

    #[test]
    fn a_round_lets_each_job_go_as_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let handler = Arc::new(Gated { gate: gate.clone(), ran: Mutex::default() });
        let engine = Engine::open(dir.path(), Some("pc"), datasets(), handler.clone()).unwrap();
        engine.queue([Job::new("positions", Action::Download).key("a").store("kosync"), Job::new("files", Action::Upload).key("big").store("dropbox")]).unwrap();
        let worker = engine.clone();
        let busy = std::thread::spawn(move || worker.round(now_ms(), |_| true));
        while handler.ran.lock().unwrap().len() < 2 {
            std::thread::yield_now();
        }
        let next = Job::new("positions", Action::Download).key("b").store("kosync");
        engine.queue([next.clone()]).unwrap();
        engine.run_now(|_| true);
        assert!(handler.ran.lock().unwrap().contains(&next), "the worker's round let positions and kosync go when its job there ended");
        assert_eq!(engine.outbox().len(), 1, "settled at once: only the upload is left");
        drop(held);
        busy.join().unwrap();
        assert_eq!(handler.ran.lock().unwrap().len(), 3, "settled before it was let go: none ran twice");
    }

    #[test]
    fn drain_waits_for_the_worker_then_runs_what_it_left() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let (engine, handler, busy) = worker_inside_big_upload(dir.path(), &gate);
        let small = Job::new("files", Action::Download).key("small").store("dropbox");
        engine.queue([small.clone()]).unwrap();
        let closing = engine.clone();
        let drained = std::thread::spawn(move || closing.drain(|_| true, Instant::now() + Duration::from_secs(10)));
        // Given time to run beside the worker: a drain that does not wait would.
        std::thread::sleep(Duration::from_millis(50));
        assert!(!handler.ran.lock().unwrap().contains(&small), "it waits while the worker holds the dataset and store");
        drop(held);
        assert_eq!(drained.join().unwrap(), Vec::new(), "nothing is owed");
        busy.join().unwrap();
        assert_eq!(*handler.ran.lock().unwrap(), [Job::new("files", Action::Upload).key("big").store("dropbox"), small], "each ran once");
    }

    #[test]
    fn drain_gives_up_at_the_deadline_and_says_what_is_owed() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let (engine, handler, busy) = worker_inside_big_upload(dir.path(), &gate);
        let small = Job::new("files", Action::Download).key("small").store("dropbox");
        engine.queue([small.clone()]).unwrap();
        let owed: Vec<Job> = engine.drain(|_| true, Instant::now() + Duration::from_millis(50)).into_iter().map(|p| p.job).collect();
        assert_eq!(owed, [Job::new("files", Action::Upload).key("big").store("dropbox"), small.clone()]);
        assert!(!handler.ran.lock().unwrap().contains(&small));
        drop(held);
        busy.join().unwrap();
    }

    #[test]
    fn drain_waiting_on_the_worker_runs_what_comes_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let (engine, handler, busy) = worker_inside_big_upload(dir.path(), &gate);
        engine.queue([Job::new("files", Action::Download).key("small").store("dropbox")]).unwrap();
        let closing = engine.clone();
        let drained = std::thread::spawn(move || closing.drain(|_| true, Instant::now() + Duration::from_secs(10)));
        let other = Job::new("files", Action::Download).key("small").store("gdrive");
        // Queued while the drain waits on the worker: it runs before the worker lets go.
        std::thread::sleep(Duration::from_millis(20));
        engine.queue([other.clone()]).unwrap();
        let give_up = Instant::now() + Duration::from_secs(5);
        while !handler.ran.lock().unwrap().contains(&other) {
            assert!(Instant::now() < give_up, "the drain woke for the new job");
            std::thread::yield_now();
        }
        drop(held);
        assert_eq!(drained.join().unwrap(), Vec::new());
        busy.join().unwrap();
    }

    #[test]
    fn drain_ends_when_what_is_left_must_wait() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|job| match job.store.as_deref() {
            Some("kosync") => Err(StoreError::new(Kind::SignIn, "no")),
            _ => Err(StoreError::offline("no")),
        });
        let engine = engine(dir.path(), script.clone());
        engine.queue([push("dropbox", "a"), push("kosync", "a"), Job::new("files", Action::Upload).key("fp").store("dropbox")]).unwrap();
        let start = Instant::now();
        let owed = engine.drain(|job| job.dataset == "positions", start + Duration::from_secs(10));
        assert!(start.elapsed() < Duration::from_secs(5), "a failed job waits for its try, a stopped store for the person");
        assert_eq!(owed.len(), 2);
        assert_eq!(script.ran.lock().unwrap().len(), 2, "each tried once; the job not picked is left");
    }

    #[test]
    fn passes_on_one_file_run_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let (store, local) = (FakeStore::new(), LocalFile(Mutex::new(b"a".to_vec())));
        let engine = Engine::open(dir.path(), Some("pc"), datasets(), Script::new(|_| Ok(()))).unwrap();
        engine.sync_file("notes", &store, "notes.dat", &local).unwrap();
        *local.0.lock().unwrap() = b"b".to_vec();
        let ((inside, entered), (go, wait)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        // The first check of the mark says it is inside the pass, then waits until told.
        let first = Mutex::new(Some((inside, wait)));
        let slow = Meanwhile(&local, || {
            if let Some((inside, go)) = first.lock().unwrap().take() {
                inside.send(()).unwrap();
                go.recv().unwrap();
            }
        });
        std::thread::scope(|s| {
            let first = s.spawn(|| engine.sync_file("notes", &store, "notes.dat", &slow));
            entered.recv().unwrap();
            // Given time to run beside the first: without the turn it would, and both would keep a stale state.
            let second = s.spawn(|| engine.sync_file("notes", &store, "notes.dat", &local));
            std::thread::sleep(Duration::from_millis(50));
            go.send(()).unwrap();
            assert_eq!(first.join().unwrap(), Ok(Synced::Uploaded));
            assert_eq!(second.join().unwrap(), Ok(Synced::Nothing), "the second starts from what the first kept");
        });
        assert_eq!(engine.sync_file("notes", &store, "notes.dat", &local), Ok(Synced::Nothing));
    }

    #[test]
    fn a_reconcile_queues_what_is_missing_once() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Err(StoreError::offline("no")));
        let engine = engine(dir.path(), script);
        let mut last = HashMap::new();
        engine.reconcile(now_ms(), &mut last);
        engine.update(|outbox| outbox[0].attempts = 4).unwrap();
        engine.request_reconcile("files");
        engine.reconcile(now_ms(), &mut last);
        let outbox = engine.outbox();
        assert_eq!((outbox.len(), outbox[0].attempts), (1, 4), "its wait is kept");
    }

    #[test]
    fn a_change_waits_out_its_datasets_settle_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut sets = datasets();
        sets[0].settle = Duration::from_secs(2);
        let engine = Engine::open(dir.path(), Some("pc"), sets, Script::new(|_| Ok(()))).unwrap();
        let before = now_ms();
        engine.changed("positions", Some("fp"), Value::Null);
        assert!(engine.outbox().iter().all(|p| p.not_before >= before + 2_000));
    }

    #[test]
    fn a_broken_state_file_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STATE_FILE), b"{ half a fi").unwrap();
        let engine = Engine::open(dir.path(), None, datasets(), Script::new(|_| Ok(()))).unwrap();
        assert_eq!((engine.device_id().len(), engine.outbox().len()), (32, 0));
        let again: StateFile = serde_json::from_slice(&std::fs::read(dir.path().join(STATE_FILE)).unwrap()).unwrap();
        assert_eq!(again.device_id, engine.device_id(), "the file is whole again");
    }

    #[test]
    fn what_a_newer_version_wrote_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let file = serde_json::json!({
            "version": 1,
            "deviceId": "pc",
            "futureField": true,
            "outbox": [
                { "job": { "dataset": "positions", "action": "push", "key": "fp", "store": "kosync" }, "attempts": 2, "notBefore": 5 },
                { "job": { "dataset": "positions", "action": "teleport" } }
            ],
            "blocked": {
                "dropbox": { "state": "signIn", "message": "sign in again" },
                "gdrive": { "state": "somethingNew" },
                "onedrive": { "state": "idle", "lastOk": 1 }
            }
        });
        std::fs::write(dir.path().join(STATE_FILE), file.to_string()).unwrap();
        let engine = Engine::open(dir.path(), None, datasets(), Script::new(|_| Ok(()))).unwrap();
        assert_eq!(engine.device_id(), "pc");
        assert_eq!(engine.outbox(), [Pending { job: push("kosync", "fp"), attempts: 2, not_before: 5, full: false }]);
        assert!(matches!(engine.store_state("dropbox"), StoreState::SignIn { .. }));
        assert_eq!(engine.store_state("gdrive"), StoreState::Unknown);
        assert_eq!(engine.store_state("onedrive"), StoreState::Unknown, "only a block is kept");
    }

    #[test]
    fn the_state_file_keeps_its_released_shape() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path(), Script::new(|_| Ok(())));
        engine.queue([push("kosync", "fp").payload(serde_json::json!({ "cfi": "a" })), Job::new("files", Action::Reconcile)]).unwrap();
        let file: Value = serde_json::from_slice(&std::fs::read(dir.path().join(STATE_FILE)).unwrap()).unwrap();
        assert_eq!(
            file,
            serde_json::json!({
                "version": 1,
                "deviceId": "pc",
                "outbox": [
                    { "job": { "dataset": "positions", "action": "push", "key": "fp", "store": "kosync", "payload": { "cfi": "a" } }, "attempts": 0, "notBefore": 0 },
                    { "job": { "dataset": "files", "action": "reconcile" }, "attempts": 0, "notBefore": 0 }
                ]
            })
        );
    }

    #[test]
    fn sync_now_tries_stores_waiting_for_the_person_and_waiting_jobs_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let signed_in = Arc::new(AtomicBool::new(false));
        let answer = signed_in.clone();
        let script = Script::new(move |_| if answer.load(Ordering::SeqCst) { Ok(()) } else { Err(StoreError::new(Kind::SignIn, "sign in again")) });
        let engine = engine(dir.path(), script.clone());
        engine.queue([push("dropbox", "fp")]).unwrap();
        engine.round(now_ms(), |_| true);
        assert!(engine.outbox()[0].not_before > now_ms());
        signed_in.store(true, Ordering::SeqCst);
        engine.sync_now();
        engine.round(now_ms(), |_| true);
        assert!(engine.outbox().is_empty());
        assert!(matches!(engine.store_state("dropbox"), StoreState::Idle { .. }));
        let reopened = Engine::open(dir.path(), Some("pc"), datasets(), script).unwrap();
        assert_eq!(reopened.store_state("dropbox"), StoreState::Unknown, "the block is gone from the file too");
    }

    #[test]
    fn a_job_that_panics_counts_as_failed_and_the_round_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|job| match job.store.as_deref() {
            Some("kosync") => panic!("a bug in the app's handler"),
            _ => Ok(()),
        });
        let engine = engine(dir.path(), script.clone());
        engine.queue([push("kosync", "a"), push("dropbox", "b")]).unwrap();
        engine.round(now_ms(), |_| true);
        let left = engine.outbox();
        assert_eq!((left.len(), left[0].job.store.as_deref(), left[0].attempts), (1, Some("kosync"), 1));
        assert!(matches!(engine.store_state("kosync"), StoreState::Error { .. }));
        assert!(matches!(engine.store_state("dropbox"), StoreState::Idle { .. }));
    }

    #[test]
    fn a_store_state_follows_its_last_job() {
        let error = |kind| Err(StoreError::new(kind, "no"));
        assert!(matches!(state_after(&error(Kind::Certificate), 1, &StoreState::Unknown), Some(ref s @ StoreState::Certificate { .. }) if blocks(s)));
        for kind in [Kind::Offline, Kind::Full, Kind::Busy, Kind::RateLimited { after: None }] {
            assert!(matches!(state_after(&error(kind), 1, &StoreState::Unknown), Some(StoreState::Waiting { .. })), "{kind:?}");
        }
        for kind in [Kind::NotConnected, Kind::Data, Kind::NotFound, Kind::Changed] {
            assert_eq!(state_after(&error(kind), 1, &StoreState::Idle { last_ok: 0 }), None, "{kind:?}");
        }
        let first = state_after(&error(Kind::Http { status: 500 }), 10, &StoreState::Idle { last_ok: 0 }).unwrap();
        let second = state_after(&error(Kind::Http { status: 502 }), 20, &first).unwrap();
        assert_eq!(second, StoreState::Error { message: "no".into(), since: 10 }, "the failure lasts since its first time");
        let forbidden = state_after(&error(Kind::Forbidden), 1, &StoreState::Unknown).unwrap();
        assert!(matches!(forbidden, StoreState::Error { .. }) && !blocks(&forbidden), "a refused permission is about a path, not the login");
    }

    #[test]
    fn the_app_hears_of_a_state_only_when_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Ok(()));
        let engine = engine(dir.path(), script.clone());
        engine.queue([push("dropbox", "a")]).unwrap();
        engine.round(now_ms(), |_| true);
        engine.queue([push("dropbox", "b")]).unwrap();
        engine.round(now_ms(), |_| true);
        assert_eq!(script.events.lock().unwrap().len(), 1, "idle, then idle again");
    }

    #[test]
    fn a_dataset_is_compared_again_once_its_interval_passed() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path(), Script::new(|_| Ok(())));
        let mut last = HashMap::new();
        let now = now_ms();
        engine.reconcile(now, &mut last);
        assert_eq!(engine.outbox().len(), 1, "compared at the start");
        engine.update(Vec::clear).unwrap();
        engine.reconcile(now + 1_000, &mut last);
        assert!(engine.outbox().is_empty(), "not yet");
        engine.reconcile(now + 600_000, &mut last);
        assert_eq!(engine.outbox().len(), 1);
    }

    #[test]
    fn the_worker_sleeps_until_the_next_job_it_can_run() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Err(StoreError::new(Kind::SignIn, "sign in again")));
        let engine = engine(dir.path(), script);
        assert_eq!(engine.sleep_for(0), IDLE_MS, "nothing waits");
        engine.queue([push("kosync", "a")]).unwrap();
        engine.update(|outbox| outbox[0].not_before = 5_000).unwrap();
        assert_eq!(engine.sleep_for(0), 5_000);
        assert_eq!(engine.sleep_for(4_900), 1_000, "never a busy loop");
        engine.queue([push("dropbox", "a")]).unwrap();
        engine.run_now(|job| job.store.as_deref() == Some("dropbox"));
        engine.update(|outbox| outbox.iter_mut().for_each(|p| p.not_before = 0)).unwrap();
        assert_eq!(engine.sleep_for(0), 1_000, "the kosync job is due");
        engine.update(|outbox| outbox.retain(|p| p.job.store.as_deref() == Some("dropbox"))).unwrap();
        assert_eq!(engine.sleep_for(0), IDLE_MS, "a blocked store's job is not waited for");
    }

    /// A handler that writes positions to a store as class B records.
    struct Positions {
        store: FakeStore,
    }

    impl Handler for Positions {
        fn run(&self, job: &Job) -> Result<(), StoreError> {
            let record = Register { key: job.key.clone().unwrap(), value: job.payload.clone(), time: 1, device: "pc".into() };
            write_own(&self.store, &Layout::of(&job.dataset), "pc", &Json, &[record])
        }
        fn stores(&self, _dataset: &str) -> Vec<String> {
            vec!["fake".into()]
        }
    }

    #[test]
    fn a_store_offline_and_back_gets_the_change_it_missed() {
        let dir = tempfile::tempdir().unwrap();
        let handler = Arc::new(Positions { store: FakeStore::new() });
        let engine = Engine::open(dir.path(), Some("pc"), datasets(), handler.clone()).unwrap();
        handler.store.fail(Op::Put, Kind::Offline);
        engine.changed("positions", Some("fp"), serde_json::json!({ "cfi": "a" }));
        engine.round(now_ms(), |_| true);
        assert!(matches!(engine.store_state("fake"), StoreState::Waiting { .. }));
        assert_eq!(handler.store.bytes("positions-pc.json"), None);
        // The network is back.
        engine.sync_now();
        engine.round(now_ms(), |_| true);
        assert!(engine.outbox().is_empty());
        let merged = registers(&handler.store, &Layout::of("positions"), &Json).unwrap().unwrap();
        assert_eq!(merged["fp"].value, serde_json::json!({ "cfi": "a" }));
    }
}
