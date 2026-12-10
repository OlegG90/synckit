# Apps that use SyncKit

Every change to SyncKit is weighed against each app below, not only the app that asked for it. Keep this
list current: an app that moves to a new tag, takes a new feature or starts using another part of the API
updates its row in the same PR that does it here, or in a follow-up PR right after.

| App | Repository | Tag | Features | Adoption step (spec §10) |
|---|---|---|---|---|
| Book Reader | [OlegG90/book-reader](https://github.com/OlegG90/book-reader) | v0.5.1 | `webdav`, `folder`, `dropbox`, `gdrive`, `onedrive` (behind the app's own `sync` feature) | 2 — done |
| PswManager | [OlegG90/pswmanager](https://github.com/OlegG90/pswmanager) | v0.4.1 | `folder`, `webdav` (`default-features = false`) | 3 — done; 4 (its clouds) not started |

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
  `Link`, `Verdict`, `Store::revision`, `Store`, `StoreError` and `Kind` (`Kind::Forbidden`); the stores
  `WebDav` and `Folder`.
- **Still its own (step 4):** a database synced with a cloud, and Android's documents.
- **What SyncKit must not assume:** that every change fans out to every store (one store per database),
  or that the app can always read its data (a locked database answers `Defer`).
