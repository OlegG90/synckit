# SyncKit — Specification

Status: **draft 1**, 29.11.2026. Nothing is implemented yet; `spikes/` holds the probes this draft relies on
(results in `spikes/RESULTS.md`).

SyncKit is a Rust library that gives a Tauri app (Windows and Android) synchronisation between one person's
devices **as an add-on**. The app declares what its data looks like; SyncKit brings the stores, sign-in, a
background engine, the merge rules for common kinds of data, and the status the app shows.

## 1. Principles

1. **The app is complete without SyncKit.** A reader reads, a password manager opens, edits and saves,
   with SyncKit compiled out. SyncKit only adds synchronisation; it never takes over, replaces or wraps a
   main function or the app's own data.
2. **SyncKit knows the shape of the data, not what the app does.** An app declares its datasets and their
   *class* (§6); the class decides the layout in the store and the merge. What the data *means* — a
   KeePass merge, which removals to show — stays in the app.
3. **Local first.** Local saving never waits for SyncKit. Sync runs in the background and converges later.
4. **States, not questions.** SyncKit reports states; it never asks. A question is the app's, and only
   inside an action the person started (linking an existing file, a large first download).
5. **Nothing is silently lost.** A write never overwrites another device's write it has not seen; a file
   that cannot be read is never overwritten; a deletion is a record, not an absence.
6. **NAS first, clouds as extras.** The stores the person controls (WebDAV, a folder on the network) are the
   base; Dropbox, OneDrive and Google Drive are supported, not relied on (their apps may stay in testing).

## 2. Scope

**In:** one person, a few devices; stores without logic of their own (§4); several stores at once; offline
work that catches up; Windows x64 / ARM64 and Android (arm64).

**Out:** several people over the same data, sharing; concurrent text editing (CRDT documents); trees with
moves (a vault — that is SyncServer's); encryption of its own (an app that needs it encrypts before handing
bytes over, as KDBX already is); iOS.

## 3. Architecture

```
app ──(adapter: schema, hooks, status view)──▶ SyncKit
                                               ├─ data classes  A file · B registers · C set · D blobs   (§6)
                                               ├─ engine        outbox, retries, triggers, status        (§5)
                                               ├─ stores        WebDAV · folder · clouds · platform doc  (§4)
                                               └─ platform      credentials, network, browser, data dir  (§7)
```

- **One crate, `synckit`**, with a cargo feature per store: `webdav`, `folder`, `dropbox`, `gdrive`,
  `onedrive`. The platform document store (Android SAF) is implemented by the app through a trait (§4.6).
- **Threading.** SyncKit runs on **its own worker thread** with a private single-threaded tokio runtime
  (the store layer is async, on OpenDAL). The app-facing API is synchronous and never blocks on the network:
  calls queue work or read a snapshot. A panic or hang in the worker is contained there; the app keeps
  working and sees the store in an error state.
- **The app depends on SyncKit only through an adapter module** behind the app's own `sync` cargo feature.
  The app's core never names a SyncKit type. Building the app without `sync` must compile, pass the app's
  tests and run every main function (§7.4).
- **State of its own.** SyncKit keeps its outbox, revisions, device id and last results in
  `synckit.json` in a folder the app names (§5.6). The app's data never lives there.

## 4. Stores

### 4.1 The store interface

Internal to SyncKit (`pub(crate)`); apps choose stores by id and configuration, they do not implement this
trait, except the platform document (§4.6).

```rust
trait Store {
    fn id(&self) -> StoreId;                    // "webdav", "folder", "dropbox", "gdrive", "onedrive", "document"
    fn caps(&self) -> Caps;
    async fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError>;          // name, revision, size
    async fn get(&self, path: &str) -> Result<(Bytes, Revision), StoreError>;
    async fn put(&self, path: &str, data: Bytes, when: Precondition) -> Result<Revision, StoreError>;
    async fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError>;
    async fn quota(&self) -> Result<Option<Quota>, StoreError>;                 // used, total
}

enum Precondition { None, IfMatch(Revision), IfAbsent }

struct Caps {
    conditional: Conditional,   // Atomic | CheckThenWrite | ContentOnly
    quota: bool,
    needs_network: bool,
}
```

**Revision.** What the store says identifies a version of a file:

| Kind | From | Usable as `IfMatch` |
|---|---|---|
| `Strong(tag)` | an ETag, Dropbox `rev`, Drive `version` | yes |
| `Weak(tag)` | an ETag marked `W/` | **no** — see §4.2 |
| `Hash(sha256)` | the content itself (a folder has no tags) | by comparing content |

**Conditional writes.** `Atomic`: the store refuses a write whose condition fails (WebDAV `If-Match`,
Dropbox `update` with `rev`, OneDrive `If-Match`). `CheckThenWrite`: SyncKit reads the revision right before
the write (Google Drive). `ContentOnly`: a folder — SyncKit compares the content hash before the replace.
`IfAbsent` is supported everywhere (create without overwriting).

### 4.2 Stores

| Store | Base | Revision | Conditional | Notes |
|---|---|---|---|---|
| **WebDAV** (`webdav`) | OpenDAL `webdav` for list / get / delete / stat; **SyncKit's own `PUT`** for writes | ETag | `Atomic` via `If-Match` / `If-None-Match: *`; `412` → `Changed` | OpenDAL's webdav refuses conditional writes (`Unsupported`); the server enforces them. Apache gives a **weak** ETag for a file under a second old: a weak tag is never kept as the revision to write against — SyncKit stats the file again once it has settled (≥ 1.5 s), and a `412` against a tag it could not strengthen is checked by content before it counts as `Changed` |
| **Folder** (`folder`) | OpenDAL `fs` with `atomic_write_dir` (temp file + rename) | `Hash` | `ContentOnly`; `IfAbsent` native | A UNC path (`\\nas\share\…`) is SMB done by Windows. A replace refused because another program has the file open (`PermissionDenied`, os error 5) is `Busy`, not a permission problem |
| **Dropbox** | Book Reader's client (ureq), moved as is; OpenDAL `dropbox` later, optional (§10, step 5) | `rev` | `Atomic` (`update` mode) | the conditional upload comes with PswManager's clouds (§10, step 4) |
| **Google Drive** | Book Reader's client (ureq), moved as is; OpenDAL `gdrive` later, optional | `version` | `CheckThenWrite` | duplicate names: the oldest file wins |
| **OneDrive** | Book Reader's client (ureq), moved as is; OpenDAL `onedrive` later, optional | eTag | `Atomic` (`If-Match`) | a new refresh token on every refresh is kept; names with `"*:<>?|` get `_` |

**The clouds come from Book Reader first.** Its three clients already work on Windows and the phone; they
move into SyncKit behind `Store` unchanged (ureq, rustls on ring) and SyncKit's OAuth replaces the app's.
They write per-device files only, so they have no conditional writes yet; those come from PswManager's
clients when its clouds move. Rebuilding the clouds on OpenDAL is a separate, optional step.
| **Platform document** (`document`) | the app (§4.6) | `Hash` | `ContentOnly` | Android SAF; one file |

SMB from Android is not supported (no SMB service in OpenDAL 0.59): the phone reaches the same NAS folder
through WebDAV.

### 4.3 Errors

One error type for every store; each kind has one handling in the engine (§5.3).

| Kind | Meaning | Engine |
|---|---|---|
| `NotConnected` | no login kept | the store is skipped, not failed |
| `Offline` | no answer (network, timeout, refused connection) | retry with back-off |
| `SignIn` | the login was turned down (expired or revoked token, wrong password) | stop for that store; status asks to sign in again |
| `Changed` | a condition failed: someone else wrote first | start the job again from its decision |
| `Busy` | the file is in use (a folder replace refused) | retry soon: 25 ms steps for up to 1 s, then back-off |
| `RateLimited { after }` | the store asks to slow down | wait at least `after`, at least 5 min |
| `Full` | no space | wait 30 min, not counted as a failure |
| `NotFound` | no such file | per job (a missing remote file is not an error for a first upload) |
| `Data` | the answer is not what SyncKit wrote (foreign or broken file) | that file is passed over; the rest goes on |
| `Certificate` | TLS refused the server's certificate | stop for that store; status says so (§4.5) |
| `Http { status }` | any other answer | retry with back-off |
| `Unsupported` | the store cannot do what was asked | a programming error: reported, never retried |

### 4.4 Sign-in to the clouds

- OAuth 2 with PKCE (S256) in the system browser. Desktop: a loopback redirect on `::1` and `127.0.0.1`
  only, on a port the app registers per store. Android: the app's own scheme (an intent filter) or the
  loopback address, per provider.
- The loopback listener reads at most 8 KiB of a request line, gives a connection 5 s, and turns away any
  request without this login's `state` (a favicon, a stray program) while it keeps waiting.
- A provider is data, not code: authorisation and token URLs, scopes, client id, redirect, whether a client
  secret is required (Google Desktop), whether refresh tokens rotate (Microsoft). **Client ids and secrets
  are the app's** and come from the app at build time; SyncKit holds none.
- The narrowest scope that still reaches the app's folder: Dropbox app folder, Drive `drive.file` or
  `drive.appdata` (the app's choice), OneDrive `Files.ReadWrite.AppFolder`.
- The newest refresh token is always the one kept. An access token lives in memory only.

### 4.5 WebDAV and folder: login and transport

- **WebDAV:** address, user name, password. The password is kept through the platform's credential store
  (§7.2), never in `synckit.json`.
- **Plain `http://`** is allowed only to private addresses, single-label names, `.local` / `.lan` and
  Tailscale (`100.64.0.0/10`, `*.ts.net`); anything else is refused for `http`. Basic auth over `http`
  sends the password in the clear, so the setup says so once.
- **TLS:** rustls with the **ring** provider, the same as the apps (SyncKit installs it and the HTTP
  transport on start, as `opendal-http-transport-reqwest` with `rustls-no-provider` requires). A NAS with a
  self-signed certificate (QNAP's default) is refused by normal validation; the store may instead **pin the
  certificate's SHA-256 fingerprint**, shown to the person once when the store is set up. A real
  certificate (`tailscale cert`, Let's Encrypt) needs no pin.
- **Folder:** a path the app's file dialog returned. No login.

### 4.6 The platform document

An Android app that reaches a file through SAF implements:

```rust
trait Document: Send + Sync {
    fn read(&self) -> Result<Vec<u8>, StoreError>;
    fn replace(&self, bytes: &[u8]) -> Result<(), StoreError>;
}
```

SyncKit wraps it as a one-file store with `Hash` revisions.

## 5. Engine

### 5.1 Jobs and the outbox

- Work is a **job**: *(dataset, key, store, action)*, action one of push, pull, upload blob, download blob,
  remove blob, reconcile.
- The **outbox** is persisted in `synckit.json` (written atomically, temp file + rename) on every change, so
  it survives a restart and a crash.
- **Coalescing:** a new job for the same *(dataset, key, store, action)* replaces the waiting one (a newer
  position replaces the older one waiting for the same store).
- **Per store:** a job exists per store; one store failing never holds another.

### 5.2 Triggers

| Trigger | What runs |
|---|---|
| `changed(dataset, key)` from the app | after the dataset's **settle time** (no further change for that long; default 2 s, PswManager 10 s), push jobs for every connected store |
| the app comes to the front / starts | pull for every dataset (once per start: a silent startup pull), then due jobs |
| the network comes back, or becomes unmetered | due jobs |
| `sync_now()` from the app | every dataset, every store, back-off ignored once |
| reconcile timer (per dataset, default 10 min) | compares local and remote state (class C / D) and queues what is missing |
| poll timer (per store, default 5 min, can be off) | checks remote revisions; pulls only what changed. A safety net only: stores that can notify use that instead (later) |

Nothing starts while a pass is running for the same dataset; a trigger in that time marks the dataset for one
more pass.

### 5.3 Retries

- A failed job waits 30 s, doubling up to 30 min; `RateLimited` at least 5 min or what the store asked;
  `Full` 30 min without counting; `Busy` short steps first (§4.3).
- After **12** failed tries a job is dropped until the same work is queued again; the store's status keeps
  the last failure.
- `SignIn` and `Certificate` stop every job for that store until the person acts; the jobs stay.

### 5.4 Network policy

- The platform says whether the network is metered (§7.2). A dataset marked `wifi_only` (blobs, by default)
  waits on a metered network without counting a failure. On the desktop every network counts as unmetered;
  on the phone a network that cannot be checked counts as metered.

### 5.5 Status

Per store, one state, which the app shows (a row in settings, a status line, a tray tooltip):

| State | Meaning |
|---|---|
| `NotConnected` | no login |
| `Idle { last_ok }` | synced at that time |
| `Syncing` | a pass is running |
| `Waiting { reason }` | offline, metered network, the store is full — work is kept |
| `SignIn` | the login is needed again |
| `Certificate` | the certificate changed or is not trusted |
| `Error { message, since }` | the last failure, until a sync succeeds |

Per dataset, the last pass's **result**: what came in and what went out (counts and, for class A, the
merged entries the app reports). A pass that moved nothing raises no event. The app subscribes to a
callback that gets *(store or dataset, new state)*; it never polls SyncKit in a loop.

### 5.6 Device id and the state file

- A **device id** is made once per installation (random, 128 bits, hex) and kept in `synckit.json`; the app
  may pass its own existing id instead (Book Reader keeps its device id).
- `synckit.json` lives in the folder the app names (its data folder). Deleting it loses nothing of the
  app's: the next pass starts from comparing local and remote state (§6).
- The file has a `version`; fields are added, never renamed or reshaped; older versions keep reading.

## 6. Data classes

An app declares each **dataset**: a name (unique in the app, `[a-z0-9-]+`), a class, and the hooks the class
needs. Every dataset lives under the app's root in a store (`Apps/<App>` in a cloud, a folder the person
picked on a NAS).

### 6.1 Class A — one file with a merge of its own

For data that is one file with a format-defined merge (KDBX).

- **Layout:** `<file name>` the person chose, anywhere under the root (an existing file can be linked).
- **SyncKit remembers:** the remote revision of the last sync (a strong tag or a hash) and whether the local
  file changed since.
- **Decision**, at every pass:

  | Remote since the last sync | Local since the last sync | Action |
  |---|---|---|
  | unchanged | unchanged | nothing |
  | unchanged | changed | upload, `IfMatch(last revision)` |
  | changed | unchanged | download; the app's `verify` must accept it before it replaces the local file |
  | changed | changed | download, the app's `merge(local, remote)` → result saved locally by the app, then uploaded `IfMatch(the downloaded revision)` |

  `Changed` on the upload starts again from the decision. A remote file `verify` refuses is never
  downloaded again until its revision changes, and is never overwritten.
- **Hooks:** `read_local()`, `local_changed_since(mark)`, `verify(bytes) -> Result`, `merge(local, remote) ->
  Merge`, where `Merge` is `Done(bytes, report)` or **`Defer`** (the app cannot merge now — PswManager while
  the database is locked: the job waits until the app calls `changed` or `sync_now`). Uploading the local
  file when nothing needs merging does not need the app (PswManager's lock and quit).
- **Linking** an existing remote file to a local one that differs is the app's question (Merge / use remote /
  keep local); SyncKit gives the three actions.

### 6.2 Class B — registers by key, newest wins

For values by key where the newest is right (reading positions, per-key settings).

- **Layout:** `<dataset>-<device id>.json` — **each device writes only its own file**, so two devices never
  write the same file and no conditional write is needed.
- **Record:** `{ "key": …, "value": …, "time": <ms since epoch, the saving device's clock>, "device": <id> }`;
  a value another device saved keeps that device's id and time.
- **Merge:** read every `<dataset>-*.json`; per key, the record with the newest `time` wins; equal times —
  the greater device id. A broken file of another device is passed over (`Data`), the rest merges.
- **Hooks:** `local_records()`, `apply(winners)`; the app decides what a newer remote value does (Book Reader
  offers a jump; a startup pull applies silently).
- **Clock:** the device's own clock. A device far off can misorder records; that is accepted for one person
  (§11).

### 6.3 Class C — a set with removals

For membership (the books in a library, bookmarks, tags).

- **Layout:** `<dataset>-<device id>.json`, as class B.
- **Record:** `{ "key": …, "added": <ms>, "removed": <ms or null>, "device": <id> }` plus optional
  app data per element (a name, a size).
- **Merge:** an element is in the set when its newest `added` across all devices is later than its newest
  `removed`. Adding again after a removal brings it back.
- **Removal records are kept** (no garbage collection yet, §11).
- **Safety:** a local scan that finds nothing (an unreachable folder looks the same) adds no removals; the
  app passes `scan_empty_is_suspicious` (true by default).
- **Hooks:** `local_elements()`, `apply(added, removed)`.

### 6.4 Class D — blobs addressed by content

For big files that do not change (book files, attachments).

- **Layout:** `<prefix>-<sha256 or the app's fingerprint>-<name>`; membership and metadata through a class C
  dataset the app pairs it with.
- **Upload** when a store lacks the blob; **download** verifies the hash (or the app's `verify`) before the
  file lands; a failed check tries the next store.
- **Order:** the app's `priority(key)` (books being read first, then newest); `Full` stores keep the blob
  waiting (§5.3); `wifi_only` by default.
- **Large first downloads:** above a limit the app sets (Book Reader: 10 files or 100 MB) SyncKit reports
  the count and size and waits for the app's go-ahead.
- **Hooks:** `local_path(key)`, `land(key, bytes) -> path` (the app names the file), `priority(key)`.

### 6.5 Compatibility with layouts already in stores

An app's existing files keep working: a dataset's file names can be overridden by the app
(`positions-<device>.json`, `books-<device>.json` and `book-<fingerprint>-<name>` in Book Reader already
match classes B, C and D). Legacy files (Book Reader's shared `sync-state.json`) are read through an app
hook, never written. SyncKit never renames or reshapes a file an app has already released.

## 7. App integration

### 7.1 What the app gives

- The **schema**: datasets, classes, hooks, settle times, `wifi_only`, name overrides.
- The **stores** it offers and their configuration (ports, client ids, scopes, the app folder name).
- The **platform** implementation (§7.2) and the data folder for `synckit.json`.
- The **UI**: SyncKit has none. It gives states, results and actions; the app draws them in its own words.

### 7.2 Platform

```rust
trait Platform: Send + Sync {
    fn credential_get(&self, key: &str) -> Option<Secret>;   // Windows Credential Manager / Android Keystore
    fn credential_set(&self, key: &str, value: &Secret) -> Result<(), String>;
    fn credential_delete(&self, key: &str);
    fn network(&self) -> Network;                              // Offline | Metered | Unmetered
    fn open_browser(&self, url: &str) -> Result<(), String>;
}
```

- Credential keys are namespaced by the app: `<app>:synckit:<store>:<account>`, so two apps under one
  Windows user never meet. Apps that already keep tokens under their own names map them (§10).
- Android background work (WorkManager) is the app's: it calls SyncKit's `run_due()` from its worker.

### 7.3 API (shape)

```rust
let kit = SyncKit::start(config, schema, platform)?;   // spawns the worker
kit.changed("positions", Some(key));                   // queue; returns at once
kit.sync_now();
kit.connect_cloud(StoreId::Dropbox)?;                  // opens the browser, waits for the redirect in the worker
kit.connect_webdav(address, user, password, pin)?;
kit.disconnect(store);                                 // forgets the login; data stays everywhere
kit.status();                                          // snapshot: per store and per dataset
kit.on_event(|event| …);
kit.stop(Duration::from_secs(3));                      // push what is owed, at most that long
```

### 7.4 Turning it off

- **Compiled out:** the app builds without its `sync` feature; nothing of SyncKit is linked.
- **Turned off at runtime** (the app's module switch): `stop()`, then no worker. The app's data is
  untouched; `synckit.json` stays; turning it on again continues from there.
- **A store disconnected:** its login is deleted; its files in the store stay; its jobs are dropped.
- **Files left in a store stay readable without SyncKit:** a KDBX opens in Keepass2Android, a blob keeps its
  name, JSON records are plain JSON.

## 8. Security

- **What SyncKit sees:** the bytes the app hands over (already encrypted where the app needs it), file
  names, logins and tokens. It never parses an app's file except class B/C records it writes itself.
- **Secrets:** passwords and tokens are held in `zeroize`-on-drop types, kept only through the platform's
  credential store, never in `synckit.json`, logs or error messages. An access token lives in memory.
- **What leaves the device:** only requests to the configured stores. No telemetry, no other host; a
  redirect to another host is not followed with credentials.
- **Inputs from a store are untrusted:** sizes are bounded before reading (records 16 MiB, a listing 100,000
  entries); a broken record is `Data`; a blob is verified before it lands.
- **Loopback sign-in:** §4.4 limits. **Plain http:** §4.5 rules.
- Every release answers in its PR: what new code can read, where cleartext lives and when it is wiped, what
  leaves the device.

## 9. Testing

- **A fake store** with faults on demand runs every class through one matrix:
  another device's write between decision and upload; a half-written file; an older copy coming back; clock
  skew between devices; offline and back; a revoked login; a full store; another device's broken file;
  `Busy` on replace; a weak tag right after a write.
- **Property tests** for classes B and C: any order of the same records merges to the same result; no
  record is lost by a merge.
- **Store tests** against real servers, opt-in by environment: a local dav-server always, the NAS's WebDAV
  and a UNC folder when `SYNCKIT_DAV_*` / `SYNCKIT_FOLDER` are set, clouds by hand before a release.
- **Compatibility:** files an app has already released are read and written byte-for-byte as before
  (fixtures from Book Reader and PswManager).
- **CI:** Windows x64 and ARM64 build and test; Android arm64 build (the NDK's clang for ring); `cargo
  clippy`, `cargo audit`, Dependabot.

## 10. Adoption

New stores are written only in SyncKit — the first app to get WebDAV moves to it. In the end SyncKit holds
every store an app syncs with, the clouds included; how an app gets there depends on its shape.

| Step | What | When |
|---|---|---|
| 0 | Spike: OpenDAL, the NAS's WebDAV, a UNC folder, builds, size | done (29.11.2026) |
| 1 | This specification | done (29.11.2026) |
| 2 | **Book Reader, all at once:** WebDAV and a folder through SyncKit; its engine and classes B, C, D become SyncKit's; **its three clouds move over as they are** (§4.2). KOSync stays the app's, as its own transport (§4.6) | WebDAV in Book Reader |
| 3 | **PswManager, in parts:** WebDAV and a folder through SyncKit, class A with its KeePass merge as the hook. A database synced with a cloud keeps the app's own code for now | WebDAV in PswManager, after Book Reader |
| 4 | **PswManager's clouds** move onto SyncKit's clients: the differences between the two apps' cloud code are listed and settled first (errors, retries, Drive duplicates, name escaping), and the conditional uploads class A needs are added | when PswManager's cloud code has to change |
| 5 | Clouds rebuilt on OpenDAL — optional, only for a reason (a fix OpenDAL already has, less code); its conditional writes confirmed per cloud first | when there is a reason |
| 6 | A new app uses SyncKit from its first day | a new app with sync |

Why the two apps differ:

- **Book Reader sends every change to every connected store** (positions and books fan out). Moving its
  engine without its clouds would leave two engines side by side — two outboxes, two sets of retries, two
  statuses — so the engine and every store move together.
- **PswManager syncs each database with one remote file.** A database on the NAS can go through SyncKit
  while one in a cloud still uses the app's code; nothing is shared between the two paths. This
  in-between state is deliberate: the password manager moves the smallest part first.

Each step keeps the app's released layout (§6.5), its credential keys (mapped, §7.2 — no one signs in again)
and its tests green.

## 11. Open questions

- **Clock** for classes B and C: the device's clock (now), the store's time from its metadata, or a hybrid
  logical clock.
- **Removal records** in class C: when (if ever) they can be dropped.
- **WebDAV conditional write:** keep SyncKit's own `PUT`, or contribute `write_with_if_match` to OpenDAL's
  webdav service.
- **A NAS over https:** pinning (§4.5) as the default, or a real certificate as a setup step.
- **HTTP stack:** OpenDAL's reqwest (+1.2 MB, a second stack next to the apps' ureq) or an `HttpTransport`
  over ureq.
- **Notifications** instead of the poll timer: Dropbox longpoll, Drive changes, Graph delta; none for WebDAV.
- **SMB from Android**, once OpenDAL has an SMB service.
