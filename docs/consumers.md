# Apps that use SyncKit

Every change to SyncKit is weighed against each app below, not only the app that asked for it. Keep this
list current: an app that moves to a new tag, takes a new feature or starts using another part of the API
updates its row in the same PR that does it here, or in a follow-up PR right after.

| App | Repository | Tag | Features | Adoption step (spec §10) |
|---|---|---|---|---|
| Book Reader | [OlegG90/book-reader](https://github.com/OlegG90/book-reader) | v0.6.0 | `webdav`, `folder`, `dropbox`, `gdrive`, `onedrive` (behind the app's own `sync` feature) | 2 — done |
| PswManager | [OlegG90/pswmanager](https://github.com/OlegG90/pswmanager) | v0.6.0 | `folder`, `webdav`, `document`, `dropbox`, `gdrive`, `onedrive` (`default-features = false`) | 3 — done; 4 (its clouds) — done |

## Book Reader

- **Glue:** `src-tauri/src/kit_stores.rs` (the stores), `cloud.rs`, `sync_cmds.rs`, `sync_cmds/engine.rs`,
  `sync_cmds/devices.rs`, `sync_error.rs`.
- **Datasets:** positions (class B), books and catalogs (class C, with `reconcile_every`), book files
  (class D, `wifi_only`).
- **API it relies on:** `Store`, `StoreError` and `Kind` (`Kind::Forbidden` is an HTTP failure to it,
  so the login stays), `Job`, `Action`, `Dataset`, `Layout`, `Format`, `Register`, `Member`, `Revision`,
  `Precondition`, `Quota`; the class B / C helpers (`registers`, `members`, `record_member`, `own_members`,
  `write_own`, `last_written`, `forget_registers`, `forget_members`, `tidy_removals`, `KEEP_MS`); `Engine`
  with `Handler` and `Event` (`drain` when the last window closes); `Platform`, `Network`, `StoreState`;
  the stores `WebDav`, `Folder`, `Dropbox`, `GoogleDrive` (the hidden app-data folder), `OneDrive`, through
  `Cloud` with `Login`, `Secret`, `Redirect`, `CloudSetup`.
- **Its own cloud adapter:** it wraps the clouds in a `Store` of its own that reports `Conditional::None`
  and takes revisions from the content (`Caps`, `Entry`), so the clouds' own revisions never reach it.
- **Own store outside SyncKit:** KOSync's client; to the engine it is one more store id.
- **Contract:** its released layouts in stores and its credential keys (spec §6.5, §7.2).

## PswManager

- **Through SyncKit (step 3):** a database in a folder or on a WebDAV server syncs as class A
  (`Engine::sync_file`, `link_file`, `forget_file` with `FileHooks`); the KeePass merge, key handling and
  the backup of the remote copy (`.remote.bak`) are the app's hooks. `verify` answers `Refuse` for a file
  no key opens (with a fixed reason the app maps back to its own error) or that cannot be opened, and
  `Defer` while the database is locked; the app keeps the datasets that deferred and runs no pass for
  them until the unlock.
- **Through SyncKit (step 4):** a database in Dropbox, Google Drive or OneDrive syncs the same way, as
  class A, through the stores `Dropbox::new`, `GoogleDrive::in_folder` (a visible folder of the app's own,
  scope `drive.file`) and `OneDrive::new`, built from `CloudSetup` with `Redirect::Loopback`; their store
  ids are `dropbox`, `gdrive` and `onedrive`. It also lists a cloud's files with `Store::list` to offer
  the databases there.
- **Through SyncKit (Android's documents):** a database linked with a document picked through the system's
  document picker syncs the same way, as class A, through `DocumentStore::new` over the app's `Document`
  (`crates/core/src/documents.rs` there); its store id is `document`.
- **Sign-in:** the app signs in with its own OAuth; SyncKit's `Login` only renews the access token from
  the refresh token it reads through `Platform::credential_get` / `credential_set` / `credential_delete`,
  under the app's existing credential keys. `Kind::SignIn` and `Kind::NotConnected` become the app's
  "sign in again" state.
- **Relies on the clouds' own revisions:** uploads go with `Precondition::IfAbsent` / `IfMatch`, and the
  clouds give strong revisions (from v0.5.0). Links made before the move still match, because the
  revisions the app stored are the clouds' own (Dropbox's `rev`, OneDrive's eTag, Drive's
  `headRevisionId`).
- **Checks a refused file again** by calling `Engine::sync_now` when the person gives another key and on
  the app's *Sync now*.
- **Relies on the read-back after `replace_local`:** a download the app saves otherwise goes up in the
  same pass.
- **How it runs the engine:** one `Engine` per data folder in the process, shared by the window and
  Android's background upload. The app runs each pass itself, so its `Handler` queues no jobs and
  declares no `Dataset`s. One dataset per database, named from the working copy's path and the location.
- **Migration:** existing links move over by the app answering `Differs` / `Missing` with a `Link` chosen
  from its own old sync state.
- **API it relies on:** `Engine::sync_file` / `link_file` / `forget_file` / `sync_now`, `FileHooks`,
  `Link`, `Verdict`, `Store::revision` / `get` / `put` / `list`, `Store`, `StoreError` and `Kind`
  (`Kind::Forbidden`, `Kind::SignIn`, `Kind::NotConnected`), `Precondition`, `Revision`; `Platform`,
  `Network`, `Secret`; `Document`; the stores `WebDav`, `Folder`, `DocumentStore`, `Dropbox`, `GoogleDrive`
  (`in_folder`), `OneDrive`, the clouds through `CloudSetup` and `Redirect` (`Login` renews the token).
- **What SyncKit must not assume:** that every change fans out to every store (one store per database),
  or that the app can always read its data (a locked database answers `Defer`).
