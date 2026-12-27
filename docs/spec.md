# SyncKit — Specification

Status: **draft 1**, 29.11.2026, kept current with the code since. What is still undecided is in
§10. `spikes/` holds the probes the draft relied on (results in `spikes/RESULTS.md`).

SyncKit is a Rust library that gives a Tauri app (Windows and Android) synchronisation between one person's
devices **as an add-on**. The app declares what its data looks like; SyncKit brings the stores, sign-in, a
background engine, the merge rules for common kinds of data, and the status the app shows.

## 1. Principles

1. **The app is complete without SyncKit.** Every main function works with SyncKit compiled out.
   SyncKit only adds synchronisation; it never takes over, replaces or wraps a main function or the app's
   own data.
2. **SyncKit knows the shape of the data, not what the app does.** An app declares its datasets and their
   *class* (§6); the class decides the layout in the store and the merge. What the data *means* — the
   merge of a file format, which removals to show — stays in the app.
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
moves; encryption of its own (an app that needs it encrypts before handing bytes over); iOS.

## 3. Architecture

```
app ──(adapter: schema, hooks, status view)──▶ SyncKit
                                               ├─ data classes  A file · B registers · C set · D blobs   (§6)
                                               ├─ engine        outbox, retries, triggers, status        (§5)
                                               ├─ stores        WebDAV · folder · clouds · platform doc  (§4)
                                               └─ platform      credentials, network, browser, data dir  (§7)
```

- **One crate, `synckit`**, with a cargo feature per store: `webdav`, `folder`, `document`, `dropbox`,
  `gdrive`, `onedrive` (all on by default). Without any of them SyncKit is the engine and the data classes alone, with
  no network code, and `folder` alone adds none either (no HTTP or TLS crate). The platform document store
  (Android SAF) reaches its document through a trait the app implements (§4.6); `document` adds no
  dependency.
- **Threading.** The engine runs on **its own worker thread**. Stores are synchronous to their callers; the
  ones built on OpenDAL hand each call to SyncKit's private tokio runtime (one worker thread, made on first
  use) and wait for it, so they work the same from a plain thread and from a thread of the app's own runtime.
  The app-facing engine API never blocks on the network: calls queue work or read a snapshot. A panic in a
  store call is a failure of that call, never of the caller, and a store that stops answering fails the
  call as `Offline` (OpenDAL calls: 60 s for a call that moves no file, 30 s without a byte during a
  transfer; HTTP: 60 s; any call: 30 min at most), so a round always ends.
- **The app depends on SyncKit through adapter modules.** Its stores (and their network code) come in behind
  the app's own `sync` cargo feature; building the app without `sync` must compile, pass the app's tests and
  run every main function (§7.4). An app whose own transport needs the engine anyway links the
  engine in every build.
- **State of its own.** SyncKit keeps its outbox, revisions, device id and last results in
  `synckit.json` in a folder the app names (§5.6). The app's data never lives there.

## 4. Stores

### 4.1 The store interface

Apps choose SyncKit's stores by id and configuration. The trait is public so an app can put its own
reach to a store behind it (the platform document, §4.6; an app that adds its own login to SyncKit's
stores):

```rust
trait Store: Send + Sync {
    fn id(&self) -> &'static str;               // "webdav", "folder", "dropbox", "gdrive", "onedrive", "document"
    fn label(&self) -> &'static str;            // the store's name in messages
    fn caps(&self) -> Caps;
    fn list(&self, dir: &str) -> Result<Vec<Entry>, StoreError>;                // name, revision, size
    fn get(&self, path: &str) -> Result<(Vec<u8>, Revision), StoreError>;
    fn put(&self, path: &str, data: &[u8], when: Precondition) -> Result<Revision, StoreError>;
    fn delete(&self, path: &str, when: Precondition) -> Result<(), StoreError>;
    fn quota(&self) -> Result<Option<Quota>, StoreError>;                       // used, total
    fn revision(&self, path: &str) -> Result<Option<Revision>, StoreError> {   // without reading the file
        Ok(None)                                                                // the store cannot say
    }
    fn modified(&self, path: &str) -> Result<Option<SystemTime>, StoreError> { // for showing to people only
        Ok(None)                                                                // the store cannot say
    }
    fn several(&self, path: &str) -> Result<bool, StoreError> {                // more than one file of the name
        Ok(false)                                                               // a name is one file
    }
    fn copies(&self, path: &str) -> Result<Vec<Vec<u8>>, StoreError> { … }     // each one's bytes; by default `get`'s
}

enum Precondition { None, IfMatch(Revision), IfAbsent }

struct Caps {
    conditional: Conditional,   // Atomic | CheckThenWrite | ContentOnly | None
    quota: bool,                // for the app's screens, like needs_network
    needs_network: bool,
}
```

**Revision.** What the store says identifies a version of a file:

| Kind | From | Usable as `IfMatch` |
|---|---|---|
| `Strong(tag)` | an ETag, Dropbox `rev`, Drive `headRevisionId`, OneDrive `eTag` | yes |
| `Weak(tag)` | an ETag marked `W/` | **no** — see §4.2 |
| `Hash(sha256)` | the content itself (a folder has no tags) | by comparing content |

`revision(path)` names a file's version without reading it; `None` when the store cannot say, or there is no
such file. By default the store cannot say; WebDAV answers with a stat (`PROPFIND`, depth 0), the clouds with
the file's metadata (one call). A folder keeps the default. A condition on a kind of revision the store never
hands out (a `Hash` on a cloud) is `Unsupported`: a mistake in the caller.

`modified(path)` says when the file was last modified, as the store has it (§4.2), without reading the file;
`None` when the store cannot say, there is no such file, or the time cannot be parsed. It is **for showing to
people only**, such as next to the question which of two different files to keep (§6.1), also when the app
cannot open one of them. No pass, merge or condition uses it: stores' clocks differ, some let a client set the
time, and a later time does not mean newer content. By default the store cannot say, so a store that wraps
another one answers `None` until it passes the call on.

`several(path)` says whether more than one file answers to `path`, and `copies(path)` gives the bytes of each,
the one `get` reads first (an empty list when there is none). By default a name is one file; Google Drive,
which allows several, implements both (§4.2). Class A asks `several` in every pass that reads the file (§6.1).
A store that wraps Google Drive has to pass both calls on, or duplicates go unseen.

**Conditional writes.** `Atomic`: the store refuses a write whose condition fails (WebDAV `If-Match`,
Dropbox `update` with `rev`, OneDrive `If-Match`). `CheckThenWrite`: SyncKit reads the revision right before
the write (Google Drive). `ContentOnly`: a folder — SyncKit compares the content hash before the replace.
`IfAbsent` is supported everywhere that has conditions (create without overwriting). `None`: the store
writes without conditions; `IfMatch` and `IfAbsent` there are `Unsupported`, so only datasets that write
per-device files (classes B, C, D) use it. None of SyncKit's stores is `None`; an app's own store may be.

### 4.2 Stores

| Store | Base | Revision | Conditional | Notes |
|---|---|---|---|---|
| **WebDAV** (`webdav`) | OpenDAL `webdav` for list / get / stat; **SyncKit's own `PUT` and `DELETE`** for writes | ETag | `Atomic` via `If-Match` / `If-None-Match: *`; `412` → `Changed` | The server enforces the conditions. SyncKit sends the writes itself: OpenDAL's webdav has conditional writes since 0.60, but it can take a redirected delete for one done, and it follows redirects §8 rules out. Reads and writes go to one folder whatever its name: the address's path is unescaped once, and both escape it the same way, so a space or a letter beyond ASCII may be typed escaped or not (a `%` that two hex digits follow is typed `%25`). Apache gives a **weak** ETag for a file under a second old: a weak tag is never kept as the revision to write against — SyncKit stats the file again once it has settled (≥ 1.5 s), and a `412` against a tag it could not strengthen is checked by content before it counts as `Changed`. A `PUT` of a file that is not empty asks first (`Expect: 100-continue`, on a connection closed after it) and sends the file once the server agrees or has said nothing for 1 s: a server may refuse by the headers alone (`401`, `409`, `412`) and close without reading the file, and sending into that would lose its answer and look like `Offline`. A `417` is tried again without the `Expect`. A `DELETE` without a condition takes a `404` as done (the file is gone already); a `207`, which names what could not be deleted, is a failure. A `PUT` or a `DELETE` answered with a redirect is repeated only for a `307` / `308` to the same origin; any other redirect is a failure (`Http`), never a write done (§8) |
| **Folder** (`folder`) | OpenDAL `fs` for list / get / delete; **SyncKit's own write** (a temp file in a `.synckit-tmp-<random>` folder of its own + rename) | `Hash` | `ContentOnly`; `IfAbsent` native: the file goes in by a hard link, which refuses a name already there; a filesystem without hard links gets a check right before the rename, which a file another device makes in between still loses to | A UNC path (`\\nas\share\…`) is SMB done by Windows. A replace refused because another program has the file open (`PermissionDenied`, os error 5) is `Busy`, not a permission problem. The folder may be the person's own, so the store never creates it (a missing folder is `Offline` on every call, not an empty one) and every write removes the temporary folder it made (only a write cut short, as when the app ends in the middle, leaves one behind, which can be deleted by hand). Each write has its own, as a shared one could be removed by another device between being made and being written into; up to v0.6.0 all shared `.synckit-tmp`, and both kinds work in one folder side by side. OpenDAL's own write would make missing folders, the root too, so the folder's writes are SyncKit's |
| **Dropbox** | SyncKit's own client (ureq); OpenDAL `dropbox` later, optional | `rev` (from the download's `Dropbox-API-Result`, an upload's answer, `get_metadata`) | `Atomic`: `IfMatch` is `update` mode with that `rev` and strict conflicts, `IfAbsent` `add` mode; a conflict is `Changed`; a delete names `parent_rev` | the app's folder, flat; a `Dropbox-API-Arg` header is ASCII (anything beyond is escaped) |
| **Google Drive** | SyncKit's own client (ureq); OpenDAL `gdrive` later, optional | `headRevisionId` (it moves with the content only; `version` moves with metadata and sharing too) | `CheckThenWrite`: `IfMatch` finds the file by name and reads its revision by id right before the update (a search may lag; a read by id does not), so a write by another device in that moment is not caught (as on a folder, §6.1), and Drive keeps the revision it replaced in the file's history; `IfAbsent` creates, then looks again, and if an older file with the name shows, the one just made is deleted and the answer is `Changed` (the oldest wins); a search that does not show the other device's file yet lets both stand, and the oldest wins from then on. A download reads the revision before (with the lookup) and after it, and is made again if it moved | flat, in one of two places the app picks: the hidden app-data folder (`GoogleDrive::new`, scope `drive.appdata`), or a visible folder of the app's own (`GoogleDrive::in_folder`, scope `drive.file`) that other programs can open the files in. Duplicate names: the oldest file wins. The visible folder is found by name anywhere in the Drive (the login sees only what the app made, so a folder the person moved is still the app's) and made at the top by the first write, never by a read; two folders with the name (two devices making it at once) are both searched, and new files go to the oldest (an empty one a device made in that race is deleted). The folders found are kept in memory; a listing, and a lookup that finds nothing, look them up again, so a device that has not listed since another folder appeared may write to the copy of a name it found before until its next listing. Folders inside the app's folder are not files. Shared drives are not searched. A file another program replaced as a new file is not the app's, so the store does not see it |
| **OneDrive** | SyncKit's own client (ureq); OpenDAL `onedrive` later, optional | `eTag` (it also moves on metadata changes; a spurious `Changed` costs class A only a read, and `cTag` is not taken by `If-Match`) | `Atomic`: `IfMatch` is `If-Match` on the file found by name, written by its id, so a file deleted meanwhile is never made again (`412`, or a file gone, is `Changed`), `IfAbsent` a create with `conflictBehavior=fail` (`409` is `Changed`). A download reads the item before and after it (the bytes come from a short-lived https address that does not name the revision), and is made again if the `eTag` moved | the app's folder, flat; a new refresh token on every refresh is kept; names with `"*:<>?|` get `_` |
| **Platform document** (`document`) | `DocumentStore` over the app's `Document` (§4.6) | `Hash` | `ContentOnly`: a read right before the replace; `IfAbsent` holds while the document is gone or empty | one file; see §4.6 |

**The time a file was last modified** (`modified`, §4.1) is the store's own where it also keeps one a client
declared, and costs one metadata request:

| Store | From |
|---|---|
| WebDAV | `getlastmodified`, from a `PROPFIND` of SyncKit's own, depth 0 (OpenDAL's stat fails on a time it cannot parse); `None` when the server leaves it out |
| Folder | the file system's modification time, from a stat |
| Dropbox | `server_modified` from `get_metadata`, not `client_modified` |
| Google Drive | `modifiedTime`, from the lookup by name, so it is of the same file `get` reads |
| OneDrive | the item's `lastModifiedDateTime`, not the one in `fileSystemInfo` |
| Platform document | `None`: the app holds the document and can ask its platform |

**The clouds' clients** are SyncKit's own (ureq, rustls on ring) and follow the same rules:

- **Files by name**, in the app's folder. An app that kept a cloud file by its id maps it to its name once
  when it moves to SyncKit. A file renamed in the cloud is then a missing one (`NotFound`; for class A,
  `Missing`), never one written over.
- **A token the cloud turns down (401) is renewed once** and the request made again; only a second 401 is
  `SignIn`. A token may end before the time it was given for, and asking the person to sign in again for
  that would be wrong.
- **Errors:** a cloud's answers are sorted into the kinds of §4.3 (a rate limit, `5xx`, a full account) as
  WebDAV's are; the engine retries, not the client.
- **Drive duplicates:** the oldest file with a name wins (`IfAbsent` included, above).
  - **A delete** without a condition deletes every file of the name, however many, or the next oldest would
    become the file; the youngest goes first, so one cut short leaves the oldest. With `IfMatch` and several
    files it deletes none and is `Changed`: the condition names one version, the caller has not seen the
    others, and Drive's delete does not go through the trash. It stays `Changed` until one file is left, so a
    caller must not repeat it in a loop. Both look the app's folders up again first.
  - **Class A stops** at several files (`several`, a lookup by name with a limit of two, the app's folders
    looked up again first), since the younger ones may hold what no device has seen (§6.1). Per-device files
    (classes B and C) and blobs named by their content (class D) go on with the oldest; classes B and C count
    the others as files not read (§6.2, §6.6).
  - **The way out.** In a visible folder the person can rename or delete the files they do not want. In the
    hidden folder nobody sees them, so the app does it, as the person's action, in this order:
    1. `copies(path)` reads each file; the app merges them or lets the person choose, and saves the result
       as the local file.
    2. `engine.forget_file`: whatever is in the store after this is a question (`Differs`), never a download
       over the local file, also when the app ends or the network goes in the next step.
    3. `delete(path, None)`. A write by another device since `copies` is deleted unseen, so the app reads
       the copies again right before, and starts over if they differ.
    4. `link_file(Merge)`: it uploads the local file, or merges with one another device uploaded in the
       meantime (`KeepLocal` would write over it).

    SyncKit never merges or deletes the copies by itself.

    For a per-device file of class B or C the app parses each of `copies` with the dataset's format and merges
    the records, as they are, with this device's own. Another device's name: it writes its own file, then
    `delete(path, None)`; that device writes its file again when it has something to say. Its own name: it
    keeps the merged records, deletes, then writes its own file.
- **A read costs a call more** on Google Drive and OneDrive: the revision after the download, as the download
  does not name it. Every read pays it, per-device files too: one kind of read is simpler than two, and the
  call is small next to the download. A file that keeps changing through three downloads is `Changed`.
- **Names:** a Drive search quotes `\` and `'`; OneDrive's refused characters become `_`; Dropbox's
  arguments are sent as ASCII JSON.

Rebuilding the clouds on OpenDAL is a separate, optional step, taken only for a reason (a fix OpenDAL already
has, less code), with its conditional writes confirmed per cloud first.

SMB from Android is not supported (no SMB service in OpenDAL 0.59): the phone reaches the same NAS folder
through WebDAV.

### 4.3 Errors

One error type for every store; each kind has one handling in the engine (§5.3).

| Kind | Meaning | Engine |
|---|---|---|
| `NotConnected` | no login kept | the store is skipped, not failed |
| `Offline` | no answer (network, timeout, refused connection) | retry with back-off |
| `SignIn` | the login was turned down (a revoked token, or one turned down again after a renewal; a wrong password), or a document's access was withdrawn | stop for that store; status asks to sign in again |
| `Forbidden` | the login was accepted, but may not do this here (a read-only share, a folder the account may not write to; HTTP 403) | retry with back-off; status shows the failure; the store is not stopped and the login is kept |
| `Changed` | a condition failed: someone else wrote first | start the job again from its decision |
| `Busy` | the file is in use (a folder replace refused), or a cloud's login kept changing through a few renewals | retry soon: 25 ms steps for up to 1 s, then back-off |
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
  `drive.appdata` (the app's choice, by the constructor, §4.2), OneDrive `Files.ReadWrite.AppFolder`. The
  scope is part of the grant: moving a store from one Drive scope to the other takes a new sign-in or a
  new credential key.
- The newest refresh token of the login still kept is always the one kept: a renewal that ends after a
  disconnect or a new sign-in keeps neither its refresh token nor its access token, and starts over from
  what is kept now. An access token lives in memory only.
- **Shape.** The app gives each cloud a `CloudSetup { client_id, client_secret, redirect, credential_key }`,
  `redirect` one of `Loopback { port, path }` or `Scheme { uri, pending_key }`. A cloud (`trait Cloud: Store`)
  has a `Login`: `connected`; `begin`, which gives the address to open; `finish`, which waits on the
  loopback address; `finish_answer`, which takes the address a scheme sign-in came back to (its waiting
  state is kept under `pending_key`, so the app may be ended while the browser is open); `disconnect`.
- **The code trade** on Android keeps trying for up to 5 minutes while the network is out of reach (the
  phone blocks the app's network while the browser is in front); a desktop fails at once.

### 4.5 WebDAV and folder: login and transport

- **WebDAV:** address, user name, password. The password is kept through the platform's credential store
  (§7.2), never in `synckit.json`.
- **Plain `http://`** is allowed only to private addresses, single-label names, `.local` / `.lan` and
  Tailscale (`100.64.0.0/10`, `*.ts.net`); anything else is refused for `http`. Basic auth over `http`
  sends the password in the clear, so the setup says so once.
- **TLS:** rustls with the **ring** provider (SyncKit installs it for OpenDAL's HTTP
  transport on start, as `opendal-http-transport-reqwest` with `rustls-no-provider` requires, and gives it to
  its own client, ureq, which would otherwise fall back to aws-lc-rs). A NAS with a
  self-signed certificate (QNAP's default) is refused by normal validation; the store may instead **pin the
  certificate's SHA-256 fingerprint**, shown to the person once when the store is set up (not implemented
  yet, §10). A real certificate (`tailscale cert`, Let's Encrypt) needs no pin.
- **Folder:** a path the app's file dialog returned. No login.

### 4.6 The platform document

Some platforms give an app a file only by reference, such as a document the person picked (Android SAF):
it can be read whole and replaced in place, but not renamed over, and nothing can be written beside it.
Its times and sizes cannot always tell an edit apart, so the content is its revision. The app implements:

```rust
trait Document: Send + Sync {
    fn read(&self) -> Result<Vec<u8>, StoreError>;      // NotFound when the document is gone
    fn replace(&self, bytes: &[u8]) -> Result<(), StoreError>;
}
```

`DocumentStore::new(document, name)` wraps it as a store (id `document`) of one file, `name`, for class A:

- **Reads.** `get(name)` gives the content and its `Hash`; any other path is `NotFound`. A document gone,
  or empty (a document a picker just made), is no file: `NotFound`, and class A's first pass links it by
  uploading (`IfAbsent`); an empty file is never written, `Unsupported`. `list` gives the one file in its
  folder, `revision` nothing (a hash costs a read either way).
  A document bigger than a file may be (§8) is `Data`.
- **Writes.** `put(name)` reads the content and replaces it only when the condition holds on it; a write to
  another path, and `IfMatch` on a tag, are `Unsupported`. After the replace the store reads the content
  back: a replace a provider cut short (what is there is the start of what was written) is made once more,
  and is `Data` ("did not read back as written") if it is short again; anything else read back is another
  program's write, `Changed`, and is not replaced again. `delete` is `Unsupported`: the document is the
  person's.
- **Errors** are the app's to pick, without a kind of their own: the document gone is `NotFound` (class A:
  `Missing`); access withdrawn, so the person must pick it again, is `SignIn`; a document that may be read
  but not written is `Forbidden`; a provider out of reach or a passing I/O failure is `Offline`; no space is
  `Full`; anything else `StoreError::other`.
- **Limits.** The check is a read right before the replace, as on a folder, so another program's write in
  that moment is not caught, and a reader in the moment of the replace may see part of it. The second
  replace after a short read-back goes over whatever is there in that moment, as does the first over a
  write that happens to be the start of what is written. A replace that is `Data` leaves the cut-short
  content, which the next pass reads as a change in the store (the app's `verify` may refuse it). Outside
  those moments nothing is written over unseen.

## 5. Engine

### 5.1 Jobs and the outbox

- Work is a **job**: *(dataset, action, key, store, payload)*, action one of push, pull, upload, download,
  remove, reconcile. `key` and `store` may be absent: a job without a store is the app's to spread over its
  stores (one upload of a blob to every store that lacks it). `payload` is the app's JSON
  (the value to push); it is kept in the outbox and handed back to the app's `run`.
- The **outbox** is persisted in `synckit.json` (written atomically, temp file + rename) on every change, so
  it survives a restart and a crash.
- **Coalescing:** a new job for the same *(dataset, key, store, action)* replaces the waiting one (a newer
  value replaces the older one waiting for the same store); its tries start over. A reconcile queues
  only work that is not waiting yet, so a failing job keeps its wait.
- **Per store:** a job exists per store; one store failing never holds another.

### 5.2 Triggers

| Trigger | What runs |
|---|---|
| `changed(dataset, key)` from the app | after the dataset's **settle time** (no further change for that long; the app sets it, 2 s suits most), push jobs for every connected store |
| the app comes to the front / starts | pull for every dataset (once per start: a silent startup pull), then due jobs |
| the network comes back, or becomes unmetered | due jobs |
| `sync_now()` from the app | every dataset, every store, back-off and blocks ignored once; class A files `verify` refused are checked again on their next pass |
| `wake()` from the app (a window came to the front) | due jobs |
| `request_reconcile(dataset)` from the app (a scan found new files) | that dataset's reconcile |
| `run_now(pick)` from the app | the jobs `pick` chooses, at once and in the caller's thread |
| `drain(pick, deadline)` from the app (the last window closing) | the jobs `pick` chooses, in the caller's thread, waiting for the worker where it holds their dataset and store, until none of them may run now or the deadline passes; returns those still owed |
| reconcile timer (per dataset, `reconcile_every`, off when unset) | compares local and remote state (class C / D) and queues what is missing |
| the worker's minute | due jobs (a metered network turning unmetered is noticed here) |
| poll timer (per store) | not built (§10) |

Nothing starts while a job is running for the same dataset and store; such a job waits in the outbox for the
next round (§5.3), which is the dataset's one more pass.

### 5.3 Retries

- A failed job waits 30 s, doubling up to 30 min; `RateLimited` at least 5 min or what the store asked;
  `Full` 30 min without counting; `Busy` short steps first (§4.3).
- After **12** failed tries a job is dropped until the same work is queued again; the store's status keeps
  the last failure. An `Unsupported` job is dropped at once.
- A 401 is `SignIn`, and so is a 403 that names missing OAuth scopes, since signing in again asks for them,
  and any refusal from a cloud's token endpoint. A 403 that says the store is full is `Full`, one that says
  to slow down `RateLimited`, and any other 403 is `Forbidden`: it is about a path, not the login (some
  servers answer it for a locked file), so it does not stop the store, the clouds keep their access token,
  and the store's status is `Error` until a job succeeds once the server's permissions change (on a later
  try, or when the same work is queued again after the tries ran out). It has no state of its own: the
  message says the login may not do this here.
- `SignIn` and `Certificate` stop every job for that store until the person acts (the app calls `unblock`
  when the store is connected again, or `sync_now`); the jobs stay. The stop takes effect within the round
  (the store's next job is not tried) and is kept in `synckit.json`, so a restart does not spend the jobs'
  tries again. A job without a store is the app's to keep away from a stopped store (`store_state`).
- Once a store says it is `Full`, the round's other file jobs for it wait too, so a full store is asked once.
  This holds for jobs that name the store; for a job spread over the stores, only the app knows which one
  was full.
- The worker's round and a round the app runs itself (`run_now`) never wait for each other: while one of
  them runs a job, the other leaves out every job of the same dataset and store, whatever its action or key
  (a job without a store counts for every store of its dataset); those stay for its next round. A round
  records each job's outcome as it ends and lets its dataset and store go then, not at the round's end.
- `drain` is the one call that waits: it runs rounds of its own, and between them waits for the worker to let
  go of a dataset and store it needs (or for work queued meanwhile), until none of the jobs it picked may run now (done, waiting for a
  retry, a stopped store, files on a metered network) or its deadline passes. No job starts after the
  deadline; one started runs to its end. What is left stays in the outbox for the next start, and the call
  returns it.
- `NotConnected` is done, not failed: there is nothing to sync with.

### 5.4 Network policy

- The app says whether files may move now (`Handler::files_allowed`): it weighs the network the platform
  reports (§7.2) with the person's own choice, such as allowing mobile data; the engine never reads the
  network itself. A dataset marked `wifi_only` (blobs, by default) waits while the app says no, without
  counting a failure. On the desktop every network counts as unmetered;
  on the phone a network that cannot be checked counts as metered.

### 5.5 Status

Per store, one state, which the app shows (a row in settings, a status line, a tray tooltip):

| State | Meaning |
|---|---|
| `Unknown` | nothing ran for it yet, or its last job had nothing to do (no login) |
| `Idle { last_ok }` | synced at that time |
| `Waiting { reason }` | offline, the store is full, it asks to slow down — work is kept |
| `SignIn { message }` | the login is needed again |
| `Certificate { message }` | the certificate changed or is not trusted |
| `Error { message, since }` | the last failure, until a sync succeeds (a `Forbidden` failure's message says the login may not do this here) |

A change of state reaches the app's `Handler::event` as `Event::Store { id, state }`; `store_state(id)`
reads it. After each round the app's `Handler::ran` gets the jobs that ran and how (to report the
files that arrived, for example). The app never polls SyncKit in a loop. A `Syncing` state and per-dataset
results for class A are not built.

### 5.6 Device id and the state file

- A **device id** is made once per installation (random, 128 bits, hex) and kept in `synckit.json`; the app
  may pass its own existing id instead.
- `synckit.json` lives in the folder the app names (its data folder). Deleting it loses nothing of the
  app's: the next pass starts from comparing local and remote state (§6). It is written to a temporary
  file, flushed to the disk and renamed over the old one, so a crash or a power cut leaves one or the other.
  `queue` says when it could not be written, so an app can keep the work itself.
- The file has a `version`; fields are added, never renamed or reshaped; older versions keep reading.

## 6. Data classes

An app declares each **dataset**: a name (unique in the app, `[a-z0-9-]+`), a class, and the hooks the class
needs. Every dataset lives under the app's root in a store (`Apps/<App>` in a cloud, a folder the person
picked on a NAS).

### 6.1 Class A — one file with a merge of its own

For data that is one file with a format-defined merge.

- **Layout:** `<file name>` the person chose, anywhere under the root (an existing file can be linked).
- **SyncKit remembers:** the remote file's content hash at the last sync, the app's mark of the local file
  then (so whether it changed since), and the store's strong tag of the remote file then (never a weak one,
  which can name two versions). When the last sync left both sides equal, the local file has not changed
  and the store's `revision(path)` is the kept tag, a pass is `Nothing` without reading the file. Anything
  else reads the file whole and tells versions apart by content; uploads are `IfMatch` the revision just
  read. A local change is not uploaded on the tag alone: a strong tag made of a time to the second and the
  size can miss another device's write, and the read is what catches it. For the same reason the first pass
  for a file after the engine starts, and after `sync_now`, always reads it whole: the tag is kept in memory
  only, never in `synckit.json`, and `sync_now` forgets it.
- **Decision**, at every pass:

  | Remote since the last sync | Local since the last sync | Action |
  |---|---|---|
  | unchanged | unchanged | nothing |
  | unchanged | changed | upload, `IfMatch(the revision read)` |
  | changed | unchanged | download; the app's `verify` must accept it before it replaces the local file |
  | changed | changed | download, the app's `merge(local, remote)` → result saved locally by the app, then uploaded `IfMatch(the downloaded revision)` |

  `Changed` on the upload starts again from the decision. A remote file `verify` refuses is never taken
  (or checked) again until its content changes or the person asks for it with `sync_now`, and is never
  overwritten by a pass. A refusal can come from the app's state rather than the file (it opens only with a
  secret the person has not given yet), so, like a blocked store, it waits for the person: `sync_now` has
  every refused file checked again, and one `verify` still refuses is refused again. A refusal fails the job
  as `Data`, so the pass that checks it again is the one the app's `changed` or reconcile queues next. Every
  linked file's pass that meets a refusal fails with its reason, the app's words from `Refuse(reason)`, which
  `synckit.json` keeps (so a reason never carries a secret or the file's content). While the store names the refused file by the strong tag it had when a pass read
  it, a pass fails after a stat and reads nothing, whatever the local file did (a refused file is never
  written over); like the tag of the last sync, that tag lives in memory only, so the first pass after a
  start or `sync_now` reads the file.
- **Several files of the name** (Google Drive allows them, §4.2): a pass that has read the remote file asks the
  store's `several(path)` before it links, downloads, merges or uploads, and `link_file` does the same
  whatever the choice, since the person chose without seeing the other file. When there are several, it fails
  as `Data`, naming the store and the file: nothing is written on either side, and what SyncKit remembers of
  the file stays. Every pass that reads the file fails so until one file is left (§4.2 says how to get there).
  A pass that ends on an unchanged strong tag does not ask: the device that wrote a younger file finds out on
  its own next pass, as the store names the oldest one. In a visible folder, where each device may have made a
  folder of its own at first, it can take until the app's folders are looked up again (a local change, a
  listing, `sync_now`, a start); until then it only does nothing. A search that lags can hide a duplicate; the next pass
  that reads the file catches it.
- **Hooks** (`trait FileHooks`): `read_local() -> Local { bytes, mark }`, `local_changed_since(mark)`,
  `verify(bytes) -> Verdict`, where `Verdict` is `Accept`, `Refuse(reason)` or **`Defer`** (the app cannot
  check the file now — its data is locked: the pass ends as `Deferred`, nothing is recorded against the
  file, and it waits until the app calls `changed` or `sync_now`), `merge(local, remote) -> Merge`, where `Merge` is `Done(bytes, report)` or **`Defer`** (the app
  cannot merge now: the job waits until the app calls `changed` or `sync_now`), and `replace_local(bytes, mark) -> Option<mark>`, which saves a verified download or a merge
  only while the local file is still at `mark`; `None` (the person saved meanwhile) makes the pass decide
  again, so a local save is never replaced unseen. The pass then reads the local file back: an app may save
  other bytes than it was given (re-encoded with a newer key, with changes it held in memory), and what it
  saved goes up in the same pass, `IfMatch` the revision the pass read; so does a save by the person in that
  moment, since what goes up is what the local file holds. A download that went up so still reports
  `Downloaded`, and a write by another device in between leads to a merge. A local file that could not be
  read back is uploaded by the next pass. A mark is the app's string for a version of its local
  file (a hash, a time, a counter). Uploading the local file when nothing needs merging does not call `merge`
  (an app that locks its data can still upload on lock and quit).
- **Linking** an existing remote file to a local one that differs is the app's question (Merge / use remote /
  keep local); SyncKit gives the three actions (keep local writes over a file `verify` refused, as the person
  chose). A first pass links by itself when there is no remote file
  (it uploads, `IfAbsent`) or both are equal; otherwise it reports `Differs`. A linked file the store no
  longer has is reported as `Missing`, the same question.
- **Shape.** `engine.sync_file(dataset, store, path, hooks) -> Synced` runs one pass (`Nothing`, `Uploaded`,
  `Downloaded`, `Merged(report)`, `Deferred`, `Differs`, `Missing`); `engine.link_file(…, Link)` answers the
  question; `engine.forget_file(dataset, store)` unlinks. The app calls them from its `run(job)`, or
  directly; calls for one dataset and store run one at a time, each from what the last one kept, so a hook
  must not call them for its own file. What
  SyncKit remembers is kept per dataset and store in `synckit.json`, after every pass whatever it returned,
  and written only when it changed. A pass starts again from its decision on `Changed`, up to 5 times. A
  refused remote file fails as `Data`. A store without conditional writes (`Conditional::None`) answers
  `Unsupported` before anything is read. On a folder and a platform document (`ContentOnly`) and on Google
  Drive (`CheckThenWrite`) the condition is a check right before the write, so a write by another device in
  that moment is not caught.
- **What the app shows.** `Deferred`, a refused file and several files of the name (both `Data`) are the app's to
  show: the store's state does not tell them (§5.5). Its `run` may return `Ok` for `Deferred`, so the job is not retried.

### 6.2 Class B — registers by key, newest wins

For values by key where the newest is right (per-key settings, the last place in a document).

- **Layout:** `<dataset>-<device id>.json` — **each device writes only its own file**, so two devices never
  write the same file and no conditional write is needed.
- **Record:** `{ "key": …, "value": …, "time": <ms since epoch, the saving device's clock>, "device": <id> }`;
  a value another device saved keeps that device's id and time.
- **Merge:** read every `<dataset>-*.json`; per key, the record with the newest `time` wins; equal times —
  the greater device id. A broken file of another device is passed over (`Data`), the rest merges.
- **Functions:** `registers(store, layout, format)` merges every device's file; `write_own(store, layout,
  device, format, records)` writes this device's. The app decides what a newer remote value does
  (offer it to the person, or apply it silently).
- **Whether the read is complete:** `registers` gives `None` both when no file of the dataset is listed and
  when none could be read. `read_registers`, over the same single listing, gives a `DatasetRead`: `records`,
  what `registers` gives, and `passed_over`, the listed files that gave no records, with why (`Data`: broken,
  too big, or not read as another file has its name; `NotFound`: gone after the listing).
  - No `records`, nothing passed over: the listing showed no file, and the app may start the dataset here.
  - No `records`, files passed over: files were listed, so the store is not taken for empty. `write_own` reads
    nothing first, and an app that started over could write over its own broken file. A `NotFound` is settled
    by the next read.
  - `records` and files passed over: the merge can be used, but a key missing from it may be in one of those
    files.

  It speaks for one listing: one that lags may leave a new file out, and a WebDAV folder that does not exist
  lists nothing, so no file listed does not prove that no device ever wrote one. Of several files with one
  name (Google Drive, §4.2) only the one `get` reads is read. The name is in `passed_over` once for all the
  others, also when that one gave records, and a second time when it did not; `several` says there are others.
- **Clock:** the device's own clock. A device far off can misorder records; that is accepted for one person
  (§10).

### 6.3 Class C — a set with removals

For membership (the files in a collection, bookmarks, tags).

- **Layout:** `<dataset>-<device id>.json`, as class B.
- **Record:** `{ "key": …, "added": <ms>, "removed": <ms or null>, "device": <id> }` plus optional
  app data per element (a name, a size).
- **Merge:** an element is in the set when its newest `added` across all devices is later than its newest
  `removed`. Adding again after a removal brings it back. Per key the record of the latest event is kept;
  at the same time a removal wins over an adding, then the greater device id, so any order of the same
  records merges alike.
- **Removal records** go after `KEEP_MS` (§6.6).
- **Safety:** a local scan that finds nothing (an unreachable folder looks the same) adds no removals; the
  app passes `scan_empty_is_suspicious` (true by default).
- **Functions:** `members(store, layout, format)` merges every device's file (removed elements stay in the
  map, `present()` false); `read_members` also says which files were passed over, as `read_registers` does
  (§6.2); `own_members` reads this device's back; `record_member` replaces one element in
  it. `record_member`, `tidy_removals` and `forget_*` read the own file, change it and write it whole, so
  in one process they run one at a time per store and own file: none of them writes over an element another
  of them just added. `write_own` reads nothing and takes no turn, so an app that also writes the same own
  file whole keeps those writes apart itself. A broken own file is `Data` and is never written over; an app that would rather start it over handles
  that itself. The comparison with local elements, and the scan's safety, are the app's reconcile (§7.3).
- **A set the app keeps itself, in several stores:** `merge_set(stores, layout, device, format, mine, usable,
  now)` merges the app's own members, removals included, with every device's file in every store, and
  writes nothing.
  - `members` is the result, without the old removals that can be forgotten (§6.6). A present member `usable`
    refuses (one this version of the app cannot use) never displaces one it accepts; it is in `unusable`
    instead, unless a later event in `members` beats it. A key can be in both.
  - `stores` says, per store, why it could not be read, or how this device's own file there compares with
    `members` and `unusable`, as the format keeps them: `UpToDate`, `Behind` or `Broken`. One store that
    cannot be read does not stop the others, and the other files beside a broken own file still merge. Only
    `Broken` lets the app start its own file over; a store's error says nothing about that file.
  - The app's state may change while the stores are read, so the app takes a member only where its own record
    is not newer, and drops a removal it gave that is not in `members` only if it has not changed since (left
    in the state, it would go back into the file). A present record of its own that is not in `members` stays:
    it is newer, or in `unusable`.
  - Then the app writes its own file from the state after that, followed by `unusable` (an element only the
    own file holds would be lost otherwise), to each store where it is `Behind`. The format has to hold two
    records of one key.

### 6.4 Class D — blobs addressed by content

For big files that do not change (documents, attachments).

- **Layout:** `<prefix>-<sha256 or the app's fingerprint>-<name>`; membership and metadata through a class C
  dataset the app pairs it with.
- **Upload** when a store lacks the blob; **download** verifies the hash (or the app's `verify`) before the
  file lands; a failed check tries the next store.
- **Order:** the app's `priority(key)` (what is in use first, then newest); `Full` stores keep the blob
  waiting (§5.3); `wifi_only` by default.
- **Large first downloads:** above a limit the app sets (a number of files, a size) the app's
  reconcile queues no downloads and asks the person first; SyncKit has no part in it.
- **Functions:** `download_blob(store, name, verify)` checks the bytes before they are handed over (`Data`
  when `verify` refuses, so the caller tries the next store). The upload order, landing and naming are the
  app's, in its `run`. A per-device file the app reads whole, in a format of its own, is found with
  `Layout::files`.

### 6.5 Compatibility with layouts already in stores

An app's existing files keep working. A dataset's **layout** (`Layout { prefix, suffix, legacy }`,
`<prefix><device id><suffix>` per device; SyncKit's own is `<dataset>-<device id>.json`) and **format**
(`trait Format<R> { parse, render }`; SyncKit's own is `Json`, `{ "version": 1, "records": [ … ] }`) come
from the app. Per-device files released before the app used SyncKit keep their names and shapes through the
app's own layout and format over registers and members; blobs named `<prefix>-<fingerprint>-<name>` match
class D. A legacy file (one all devices shared) is the layout's `legacy`: read after every device's file,
never written. SyncKit never renames or reshapes a file an app has already released. No other file in the
folder may fit a dataset's prefix and suffix (`books` and `books-tags` as SyncKit's own layouts do): it would
be read as one more device's file.

### 6.6 Devices that are gone, and old removals

Every device that ever synced leaves its files in every store. A reinstalled app or a retired device gets a
new id, and its files are read on every merge from then on.

- **When a device last wrote:** the newest time in its file of a dataset — a register's `time`, a member's
  latest event (`last_written`). There is no separate heartbeat file: a device that only reads looks quiet,
  and forgetting it loses nothing (below), it writes its file again the next time it has something to say.
- **Quiet devices are shown, never removed by themselves.** The app takes the newest time across its
  datasets and stores and lists the devices quiet for `KEEP_MS` (180 days) with that date; the person
  forgets them with a button.
- **Forgetting keeps the merge the same.** `forget_members` moves the records only the forgotten devices hold,
  and that win, into this device's own file, then deletes their files. `forget_registers` does the same and
  returns the records it moved: an app that writes its own registers file whole keeps
  them in its own state too, or its next write would drop them. Where the store holds several files with a
  forgotten device's name (Google Drive), they stay, as a delete takes them all and only one was read, until the
  app has brought them together (§4.2); one the listing did not show yet goes unseen. A forgotten device that comes back
  writes its files again; what it held meanwhile lives on in this device's file.
- **Old removals go silently.** `tidy_removals` forgets, in this device's own file, an element whose latest
  event is a removal older than `KEEP_MS`: its addings at once, the removal once every other file of
  the dataset, the legacy one included, was read and none still adds the element (or it would come back).
  Every device does it, so the element leaves every file. A file that is broken, too big or gone after the
  listing is passed over, but then no removal is forgotten: it may still add the element. The same goes for
  several files with one name, of which only one is read.
  A device away longer than `KEEP_MS` that still holds an adding brings the element back; that is accepted.
  An app that writes its own file whole from its state uses `merge_set` (§6.3) instead, or its next write
  puts the removal back. `merge_set` leaves an old removal out of its result only when at least one store was
  given, every file of the dataset in every store given was read, and nothing still adds the element: no
  file, this device's own included, not the app's state, and no member the app cannot use.
- The legacy file (§6.5) is never deleted: no device writes it.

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

- `network()` is for the app's own `files_allowed` (§5.4) and its screens; SyncKit does not read it.
- Credential keys are the app's: each store is given its key (`CloudSetup.credential_key`), and SyncKit
  enforces nothing. A new app namespaces them, `<app>:synckit:<store>:<account>`, so two apps under one
  Windows user never meet; apps that already keep tokens under their own names keep those, so no one signs in
  again.
- Android background work (WorkManager) is the app's: it calls the engine's `run_now` from its worker, or
  `drain` with a deadline that fits the worker's time.

### 7.3 API (shape)

```rust
let engine = Engine::start(data_dir, Some(device_id), datasets, handler)?;  // spawns the worker
engine.changed("settings", Some(key), payload);        // a push for every store `stores` names; returns at once
engine.queue(jobs);                                    // the app's own jobs
engine.sync_now();
engine.unblock("webdav");                              // a store connected again
engine.store_state("webdav");
engine.run_now(|job| job.action == Action::Push);      // push what may go now; never waits
let owed = engine.drain(|job| job.action == Action::Push, deadline);  // the last window closing
engine.stop();

let synced = engine.sync_file("notes", &store, "notes.dat", &hooks)?;  // class A, in the app's run(job)

let cloud = Dropbox::new(platform, setup);             // a store; WebDav::new(&config)?, Folder::new(path)?
let login = cloud.login().begin()?;                    // open login.url in the browser
cloud.login().finish(login)?;                          // waits on the loopback address, keeps the login
```

`Dataset { name, settle, wifi_only, reconcile_every }` declares a dataset. The app's `Handler` does the
work: `run(job)`, `stores(dataset)`, `reconcile(dataset) -> jobs`, `start()` (the startup pull),
`files_allowed()`, `ran(results)`, `event(event)`. Connecting a store is the app's: it builds the store
and keeps it, and SyncKit's engine names stores by id only.

### 7.4 Turning it off

- **Compiled out:** the app builds without its `sync` feature; none of SyncKit's stores (or their network
  code) are linked. The engine and the classes may stay, when the app's own transport runs on them.
- **Turned off at runtime** (the app's module switch): `stop()`, then no worker. `stop` does not wait for
  the round in progress; `drain` first when the queued work should go. The app's data is
  untouched; `synckit.json` stays; turning it on again continues from there.
- **A store disconnected:** its login is deleted, and a renewal in flight through any store on that key in
  the app's process does not bring it back; its files in the store stay; its jobs are dropped.
- **Files left in a store stay readable without SyncKit:** a class A file is the app's own format,
  untouched, a blob keeps its name, JSON records are plain JSON.

## 8. Security

- **What SyncKit sees:** the bytes the app hands over (already encrypted where the app needs it), file
  names, logins and tokens. It never parses an app's file except class B/C records it writes itself.
- **Secrets:** passwords and tokens are held in `zeroize`-on-drop types, kept only through the platform's
  credential store, never in `synckit.json`, logs or error messages. An access token lives in memory.
- **What leaves the device:** only requests to the configured stores. No telemetry, no other host. A request
  of SyncKit's own that carries a login, or is more than a `GET`, follows a redirect only to the same origin
  (scheme, host, port), checked before it is sent again, so a redirect never takes a login or a file to
  another host or to plain http. It is repeated as it is (`307`, `308`; a `GET` on any redirect) or fails: a
  `301`, `302` or `303` to a write is never followed with a `GET`, whose success would pass for the write's. A
  listing's next page (OneDrive) is taken only from the API's own host. A WebDAV address carrying a user name
  or password is refused: the login has its own fields and never shows up in a message.
- **Inputs from a store are untrusted:** sizes are bounded (a records file 16 MiB, passed over unread when
  its listing says it is bigger; an API answer 16 MiB, a file 300 MiB, both cut off while reading; a listing
  100,000 entries, paging stops there); a broken record is `Data`; a blob is verified before it lands.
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
- **Compatibility:** files already in stores (§6.5) are read and written byte-for-byte as before (fixtures of
  released layouts).
- **CI:** Windows x64 and ARM64 build and test; Android arm64 build (the NDK's clang for ring); `cargo
  clippy`, `cargo audit`, Dependabot. A build with only `folder` is tested on its own, and its dependency
  tree is checked to hold no HTTP or TLS crate (`ring`, `rustls`, `reqwest`, `hyper`).

Built so far: the fake store is `src/fake.rs` (a fault answers the next call of its kind; a file can vanish
right after a listing, or be one of several of its name), and the classes' matrix runs against it (`classes::matrix`), with the engine's
offline-and-back case. The property tests draw records from fixed seeds, so a failure names the seed that
shows it. CI is `.github/workflows/ci.yml`, on every pull request against `main` and every push to it;
`cargo clippy` fails on a warning. `cargo audit` is in `audit.yml`, which also runs weekly. Class A's tests
(`file::tests`) meet the matrix's cases only it reaches: another device's write between decision and upload,
a weak tag right after a write, and several files of the name. Not built yet: the compatibility fixtures.

## 10. Open questions

- **Clock** for classes B and C: the device's clock (now), the store's time from its metadata, or a hybrid
  logical clock. The store's time would not be `modified`, which is for showing only (§4.1).
- **WebDAV conditional write:** keep SyncKit's own `PUT`, or use the conditional writes OpenDAL's webdav
  service has since 0.60.
- **A NAS over https:** pinning (§4.5) as the default, or a real certificate as a setup step.
- **HTTP stack:** OpenDAL's reqwest (+1.2 MB, a second stack next to SyncKit's own ureq) or an `HttpTransport`
  over ureq.
- **Notifications** instead of the poll timer: Dropbox longpoll, Drive changes, Graph delta; none for WebDAV.
- **SMB from Android**, once OpenDAL has an SMB service.
