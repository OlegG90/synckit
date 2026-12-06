//! The engine (spec §5): one worker thread that owns the sync work. The app
//! reports what changed; the engine keeps the work as jobs in an outbox saved
//! in `synckit.json`, runs them through the app's handler, retries each
//! failure with a growing wait, holds files on a metered network, and keeps a
//! state per store for the app to show. What a job does is the app's: the
//! engine knows datasets, stores and actions by name only, so a store that is
//! not a file store (Book Reader's KOSync) takes part like any other.

use crate::error::{Kind, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    /// The element the job is about (a book), or none for the whole dataset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The store, or none for work across the stores (a download takes the
    /// first store that has the blob).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    /// What the job carries for the app's handler (a position).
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
    use rand::Rng;
    let bits: u128 = rand::rng().random();
    format!("{bits:032x}")
}

/// Reads the state file; a missing one starts empty, a broken one too (it
/// holds nothing that comparing local and remote state can't find again).
fn load(path: &Path) -> StateFile {
    std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// Writes the state file whole, through a temporary file and a rename, so a
/// crash leaves the old one or the new one.
fn save(path: &Path, state: &StateFile) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, bytes)?;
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
pub fn queue_once(outbox: &mut Vec<Pending>, job: Job) {
    if !outbox.iter().any(|p| p.job.same_work(&job)) {
        outbox.push(Pending::new(job, 0));
    }
}

/// Records how a try went. Only the job as it was tried is touched: a newer
/// one queued meanwhile for the same work stays as it was queued.
pub fn settle(outbox: &mut Vec<Pending>, tried: &Pending, result: &Result<(), StoreError>, now: u64) {
    let Some(i) = outbox.iter().position(|p| p.job == tried.job) else { return };
    match result {
        Ok(()) => {
            outbox.remove(i);
        }
        Err(e) if e.kind == Kind::NotConnected => {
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
    /// Serialises rounds: the worker's and one the app runs itself.
    round: Mutex<()>,
    woken: Mutex<bool>,
    bell: Condvar,
    stopping: AtomicBool,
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
        state.version = STATE_VERSION;
        match device_id {
            Some(id) => state.device_id = id.to_string(),
            None if state.device_id.is_empty() => state.device_id = new_device_id(),
            None => {}
        }
        save(&path, &state)?;
        let reconcile = datasets.iter().filter(|d| d.reconcile_every.is_some()).map(|d| d.name.to_string()).collect();
        Ok(Engine(Arc::new(Inner {
            path,
            datasets,
            handler,
            state: Mutex::new(state),
            stores: Mutex::new(HashMap::new()),
            reconcile: Mutex::new(reconcile),
            round: Mutex::new(()),
            woken: Mutex::new(false),
            bell: Condvar::new(),
            stopping: AtomicBool::new(false),
        })))
    }

    /// This installation's device id.
    pub fn device_id(&self) -> String {
        self.0.state.lock().unwrap().device_id.clone()
    }

    /// Changes the outbox and saves it, in one step.
    fn update<T>(&self, change: impl FnOnce(&mut Vec<Pending>) -> T) -> T {
        let mut state = self.0.state.lock().unwrap();
        let result = change(&mut state.outbox);
        if let Err(e) = save(&self.0.path, &state) {
            eprintln!("synckit: the state file could not be saved: {e}");
        }
        result
    }

    /// The jobs waiting, for the app to show what is pending.
    pub fn outbox(&self) -> Vec<Pending> {
        self.0.state.lock().unwrap().outbox.clone()
    }

    /// Queues jobs (the same work waiting is replaced) and wakes the worker.
    pub fn queue(&self, jobs: impl IntoIterator<Item = Job>) {
        self.update(|outbox| jobs.into_iter().for_each(|job| queue(outbox, job, 0)));
        self.wake();
    }

    /// Something changed in a dataset: a push to every store it goes to, once
    /// no further change came for the dataset's settle time (spec §5.2).
    pub fn changed(&self, dataset: &str, key: Option<&str>, payload: Value) {
        let settle = self.dataset(dataset).map_or(0, |d| d.settle.as_millis() as u64);
        let due = now_ms() + settle;
        let stores = self.0.handler.stores(dataset);
        self.update(|outbox| {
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
    /// and stores waiting for the person tried again (spec §5.2).
    pub fn sync_now(&self) {
        self.0.reconcile.lock().unwrap().extend(self.0.datasets.iter().map(|d| d.name.to_string()));
        self.0.stores.lock().unwrap().retain(|_, state| !blocks(state));
        self.update(|outbox| outbox.iter_mut().for_each(|p| p.not_before = 0));
        self.wake();
    }

    /// A store was signed in or set up again: its jobs may run.
    pub fn unblock(&self, store: &str) {
        self.0.stores.lock().unwrap().remove(store);
        self.wake();
    }

    /// A store's state.
    pub fn store_state(&self, store: &str) -> StoreState {
        self.0.stores.lock().unwrap().get(store).cloned().unwrap_or(StoreState::Unknown)
    }

    /// Looks at the outbox now (the app came to the front, the network came back).
    pub fn wake(&self) {
        *self.0.woken.lock().unwrap() = true;
        self.0.bell.notify_one();
    }

    /// Runs the due jobs `pick` chooses, in the caller's thread: an app that
    /// is closing waits for what it owes.
    pub fn run_now(&self, pick: impl Fn(&Job) -> bool) {
        self.round(now_ms(), pick);
    }

    /// Stops the worker after the round it is in.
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

    /// Runs every job that may run at `now` and that `pick` chooses, once, and
    /// records the outcomes in one write. A job that panics counts as failed,
    /// so one bad job never stops the engine. Once a store says it is full,
    /// that round's other file jobs for it wait with it.
    fn round(&self, now: u64, pick: impl Fn(&Job) -> bool) {
        let _round = self.0.round.lock().unwrap_or_else(|e| e.into_inner());
        let files_allowed = self.files_allowed(&pick);
        let blocked = self.blocked();
        let due: Vec<Pending> =
            self.0.state.lock().unwrap().outbox.iter().filter(|p| self.runnable(p, now, files_allowed, &blocked) && pick(&p.job)).cloned().collect();
        if due.is_empty() {
            return;
        }
        let mut results = Vec::new();
        let mut full: HashSet<Option<String>> = HashSet::new();
        for tried in due {
            let skip = self.moves_files(&tried.job) && full.contains(&tried.job.store);
            let result = if skip {
                Err(StoreError::new(Kind::Full, "The store is full."))
            } else {
                catch_unwind(AssertUnwindSafe(|| self.0.handler.run(&tried.job)))
                    .unwrap_or_else(|_| Err(StoreError::new(Kind::Http { status: 0 }, "The job failed unexpectedly.")))
            };
            if matches!(&result, Err(e) if e.kind == Kind::Full) {
                full.insert(tried.job.store.clone());
            }
            if !skip {
                self.note(&tried.job, &result, now);
            }
            results.push((tried, result));
        }
        self.update(|outbox| results.iter().for_each(|(tried, result)| settle(outbox, tried, result, now)));
        let ran: Vec<_> = results.into_iter().map(|(p, r)| (p.job, r)).collect();
        self.0.handler.ran(&ran);
    }

    /// Updates the store's state after a job, and tells the app when it changed.
    fn note(&self, job: &Job, result: &Result<(), StoreError>, now: u64) {
        let Some(store) = &job.store else { return };
        let mut stores = self.0.stores.lock().unwrap();
        let before = stores.get(store).cloned().unwrap_or(StoreState::Unknown);
        let Some(after) = state_after(result, now, &before) else { return };
        let changed = std::mem::discriminant(&before) != std::mem::discriminant(&after) || !matches!(after, StoreState::Idle { .. });
        stores.insert(store.clone(), after.clone());
        drop(stores);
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
            if !jobs.is_empty() {
                self.update(|outbox| jobs.into_iter().for_each(|job| queue_once(outbox, job)));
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
            (self.answer.lock().unwrap())(job)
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
        engine.queue([push("dropbox", "fp")]);
        engine.round(now_ms(), |_| true);
        engine.update(|outbox| outbox[0].not_before = 0);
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
        engine.queue([Job::new("files", Action::Upload).key("fp").store("dropbox"), push("dropbox", "fp")]);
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
        engine.queue([Job::new("files", Action::Upload).key("a").store("dropbox"), Job::new("files", Action::Upload).key("b").store("dropbox")]);
        engine.round(now_ms(), |_| true);
        assert_eq!(script.ran.lock().unwrap().len(), 1, "the second file was not sent to be refused");
        assert!(engine.outbox().iter().all(|p| p.full));
    }

    #[test]
    fn a_reconcile_queues_what_is_missing_once() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(|_| Err(StoreError::offline("no")));
        let engine = engine(dir.path(), script);
        let mut last = HashMap::new();
        engine.reconcile(now_ms(), &mut last);
        engine.update(|outbox| outbox[0].attempts = 4);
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
}
