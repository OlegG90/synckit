# Apps that use SyncKit

Every change to SyncKit is weighed against each app below, not only the app that asked for it. Keep this
list current: an app that moves to a new tag, takes a new feature or starts using another part of the API
updates its row in the same PR that does it here, or in a follow-up PR right after.

CI builds and tests each app that depends on SyncKit at its `main` against every PR (the *App* jobs in
`.github/workflows/ci.yml`). An app joins that matrix in the PR that adds it here.

| App | Repository | Tag | Features | Adoption step (spec §10) |
|---|---|---|---|---|
| Book Reader | [OlegG90/book-reader](https://github.com/OlegG90/book-reader) | v0.2.1 | `webdav`, `folder`, `dropbox`, `gdrive`, `onedrive` (behind the app's own `sync` feature) | 2 — done |
| PswManager | [OlegG90/pswmanager](https://github.com/OlegG90/pswmanager) | — | — | 3 — next: WebDAV and a folder, class A |

## Book Reader

- **Glue:** `src-tauri/src/kit_stores.rs` (the stores), `cloud.rs`, `sync_cmds.rs`, `sync_cmds/engine.rs`,
  `sync_cmds/devices.rs`, `sync_error.rs`.
- **Datasets:** positions (class B), books and catalogs (class C, with `reconcile_every`), book files
  (class D, `wifi_only`).
- **API it relies on:** `Store`, `StoreError` and `Kind`, `Job`, `Action`, `Dataset`, `Layout`,
  `Format`, `Register`, `Member`, `Revision`, `Precondition`, `Quota`; the class B / C helpers (`registers`,
  `members`, `record_member`, `own_members`, `write_own`, `last_written`, `forget_registers`,
  `forget_members`, `tidy_removals`, `KEEP_MS`); `Platform`, `Network`, `StoreState`; the stores `WebDav`,
  `Folder`, `Cloud`, `OneDrive` with `Login`, `Secret`, `Redirect`, `CloudSetup`.
- **Own store outside SyncKit:** KOSync's client; to the engine it is one more store id.
- **Contract:** its released layouts in stores and its credential keys (spec §6.5, §7.2).

## PswManager

- **Today:** its own sync in `crates/core`, one remote file per database.
- **Planned (step 3):** WebDAV and a folder through SyncKit; class A with the KeePass merge as the app's
  hook. A database synced with a cloud keeps the app's code until step 4.
- **What SyncKit must not assume:** that every change fans out to every store (one store per database),
  or that the app can always read its data (a locked database answers `Defer`).
- **CI:** not built yet, since it does not depend on SyncKit; the *App* matrix in `ci.yml` holds its row
  commented out, to fill in with step 3.
