# Spike: Apache OpenDAL as SyncKit's store layer — results

29.11.2026, OpenDAL 0.59.5, Rust 1.99.1, Windows 11 on ARM64.

| Probe | How to run |
|---|---|
| `opendal-probe` | `opendal-probe webdav-local` · `opendal-probe webdav <url>` (`SYNCKIT_DAV_USER`, `SYNCKIT_DAV_PASS`) · `opendal-probe fs <dir>` — from PowerShell: Git Bash turns `\\host\share` into `\host\share` |
| `size-probe` | `cargo build --release --target <t>` with and without `--features opendal` |
| `android-check` | `cargo check --target aarch64-linux-android` |

## Verdict

OpenDAL fits as the base of the store layer, **with SyncKit doing the conditional write for WebDAV
itself**. Nothing found blocks it; two things have to be done around it (TLS provider, WebDAV `If-Match`).

## WebDAV (local dav-server; the NAS is still to do)

- OpenDAL's `webdav` service advertises **no conditional write**: `write_with_if_match`,
  `write_with_if_none_match` and `write_with_if_not_exists` are all `false`, and such a write returns
  `Unsupported` — it is refused, never sent without the condition. Reading with `If-Match` is supported.
- The **server enforces** them: a raw `PUT` with a stale `If-Match` gets `412`, `If-None-Match: *` on an
  existing file gets `412`, `If-Match` with the current ETag gets `204`.
- `stat` returns an ETag and a time; write, list, delete work.
- So SyncKit sends the conditional `PUT` itself (one request: URL, auth, `If-Match` / `If-None-Match: *`,
  `412` → `Changed`) and uses OpenDAL for the rest — or contributes `write_with_if_match` to OpenDAL's
  webdav service upstream (the server side is plain RFC 7232).
- **Still open:** the same probe against the NAS's own WebDAV (QNAP), once it is turned on.

## A folder over UNC (`\\corn\Public\test`, SMB to the NAS) and on local NTFS

- No ETag: a folder's revision has to be the content hash (as PswManager already does for a LAN file).
- `write_with_if_not_exists` **is** supported (`ConditionNotMatch` on an existing file) — enough to create
  without overwriting; `if_match` is `Unsupported`.
- Atomic replace (`atomic_write_dir`, temp file + rename): 10 rewrites of 16 MiB under a reader that
  keeps reading — **no torn reads** on SMB or NTFS.
- **But Windows refuses the rename while another handle has the file open** (`PermissionDenied`,
  os error 5): on SMB every one of the 10 replaces was refused at least once and succeeded on retry
  (25 ms back-off); on local NTFS it did not happen in this run. The engine has to treat
  `PermissionDenied` on replace as "busy, retry", not as a permission problem.
- The spike folder was removed afterwards, on both.

## Builds and size

- **TLS:** OpenDAL's default features use rustls on **aws-lc-rs** (a C build needing cmake/clang). The apps
  use rustls on **ring**, so SyncKit takes `http-transport-reqwest-rustls-no-provider`, installs ring
  (`rustls::crypto::ring::default_provider().install_default()`) and the transport
  (`opendal_http_transport_reqwest::install_default()`, because that feature does not install it).
  On Windows ARM64 ring needs LLVM's clang, as in Book Reader (`.cargo/config.toml`).
- **Windows ARM64 and x64:** build. **Android:** OpenDAL with webdav + fs passes
  `cargo check --target aarch64-linux-android`; ring itself needs the NDK's clang, as in both apps, so the
  full Android build is a CI matter, same as today.
- **Size** (apps' release profile: `lto`, `opt-level = "s"`, `strip`): a binary with ureq + rustls/ring +
  tokio grows from 1.17 MB to 2.41 MB on ARM64 and from 1.35 MB to 2.64 MB on x64 — **about +1.2–1.3 MB**.
- **Dependencies:** 32 → 122 crates. The new stack is **reqwest + hyper** next to the apps' ureq; tokio is
  already there through Tauri. Duplicates are minor (`getrandom` 0.2/0.4, `windows-sys` 0.52/0.61).
- OpenDAL's HTTP transport is a public trait (`HttpTransport`). A transport over ureq would drop reqwest
  and most of the size; worth it only if the +1.2 MB or the second HTTP stack becomes a problem.

## What the spike does not answer

- The NAS's WebDAV (QNAP) — conditional headers, ETags, behaviour over Tailscale.
- Dropbox / Google Drive / OneDrive through OpenDAL (conditional writes, OAuth) — step 4 of the plan.
- SMB from Android — no SMB service in OpenDAL 0.59.5.
