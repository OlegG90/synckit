# Spike: Apache OpenDAL as SyncKit's store layer — results

29.11.2026, OpenDAL 0.59.5, Rust 1.99.1, Windows 11 on ARM64.

| Probe | How to run |
|---|---|
| `opendal-probe` | `opendal-probe webdav-local` · `opendal-probe webdav <url>` (`SYNCKIT_DAV_USER`, `SYNCKIT_DAV_PASS`) · `opendal-probe fs <dir>` — from PowerShell: Git Bash turns `\\host\share` into `\host\share` |
| `size-probe` | `cargo build --release --target <t>` with and without `--features opendal` |
| `android-check` | `cargo check --target aarch64-linux-android` |

## Verdict

OpenDAL fits as the base of the store layer, **with SyncKit doing the conditional write for WebDAV
itself**. Nothing found blocks it; three things have to be done around it: the TLS provider, the WebDAV
`If-Match`, and the NAS's weak ETags and certificate (below).

## WebDAV (a local dav-server, then the NAS)

- OpenDAL's `webdav` service advertises **no conditional write**: `write_with_if_match`,
  `write_with_if_none_match` and `write_with_if_not_exists` are all `false`, and such a write returns
  `Unsupported` — it is refused, never sent without the condition. Reading with `If-Match` is supported.
- The **server enforces** them: a raw `PUT` with a stale `If-Match` gets `412`, `If-None-Match: *` on an
  existing file gets `412`, `If-Match` with the current ETag gets `204`.
- `stat` returns an ETag and a time; write, list, delete work.
- So SyncKit sends the conditional `PUT` itself (one request: URL, auth, `If-Match` / `If-None-Match: *`,
  `412` → `Changed`) and uses OpenDAL for the rest — or contributes `write_with_if_match` to OpenDAL's
  webdav service upstream (the server side is plain RFC 7232).

### The NAS (QNAP, Apache `mod_dav`, Basic auth)

- **http (port 5000):** write, stat, list, delete work through OpenDAL; the same `Unsupported` for
  conditional writes; the server enforces `If-Match` and `If-None-Match: *` (stale tag → `412`).
- **Weak ETags right after a write.** Apache hands out a weak ETag (`W/"…"`) while a file is less than a
  second old, and `If-Match` compares strongly, so a `PUT` with the **current** but weak tag gets `412`
  as well. 2.5 s later the same file has a strong tag and `If-Match` with it gets `204`. So SyncKit must
  not keep a weak tag as the revision it will write against: stat again once the file has settled (the
  engine's next sync moment is seconds away anyway), or a `412` on a weak tag is checked by content
  before it is treated as `Changed` — otherwise every quick second write would look like a conflict.
- **https (port 5001) is refused:** the NAS serves QNAP's default self-signed certificate
  (`CN=QNAP NAS`, not the NAS's host name), which no validating client accepts. Options: a real certificate
  (`tailscale cert` for the `ts.net` name, or Let's Encrypt on the NAS), or SyncKit pinning the NAS
  certificate's fingerprint for that store. Until then a NAS over plain http sends the Basic login in the
  clear — acceptable inside the home network or Tailscale only.
- **`Expect: 100-continue` (12.12.2026, http, SyncKit's own `PUT` in `src/webdav.rs`'s tests):** taken. A
  small `PUT` ended in 0.1 s in one run and in 1.07 s in another, so the 1 s wait for the go-ahead may run
  out now and then; the file is written all the same. With a 16 MiB file every refusal is heard: a missing
  folder (`409`), a file already there and an old revision (`412`, in under 0.1 s), a wrong password (`401`,
  after 2 s).
- The spike's folders on the NAS were removed afterwards.

## A folder over UNC (`\\nas\share\test`, SMB to the NAS) and on local NTFS

- No ETag: a folder's revision has to be the content hash.
- `write_with_if_not_exists` **is** supported (`ConditionNotMatch` on an existing file) — enough to create
  without overwriting; `if_match` is `Unsupported`.
- Atomic replace (`atomic_write_dir`, temp file + rename): 10 rewrites of 16 MiB under a reader that
  keeps reading — **no torn reads** on SMB or NTFS.
- **But Windows refuses the rename while another handle has the file open** (`PermissionDenied`,
  os error 5): on SMB every one of the 10 replaces was refused at least once and succeeded on retry
  (25 ms back-off); on local NTFS it did not happen in this run. The engine has to treat
  `PermissionDenied` on replace as "busy, retry", not as a permission problem.
- **A temporary folder shared by the devices is lost now and then (12.12.2026, SMB and NTFS):** another
  device that tidies it away between its making and the opening of a file in it makes that open fail (os
  error 3, on NTFS rarely 5). With the folder removed every 1 ms, it was lost 4–9 times in 100 writes
  over SMB. So each write has a temporary folder of its own.
- **A handle on the file to be replaced** refuses the rename with os error 5: over SMB even when it was
  opened with every kind of sharing, on NTFS only without `FILE_SHARE_DELETE`.
- The spike folder was removed afterwards, on both.

## Builds and size

- **TLS:** OpenDAL's default features use rustls on **aws-lc-rs** (a C build needing cmake/clang). SyncKit
  uses rustls on **ring**, so it takes `http-transport-reqwest-rustls-no-provider`, installs ring
  (`rustls::crypto::ring::default_provider().install_default()`) and the transport
  (`opendal_http_transport_reqwest::install_default()`, because that feature does not install it).
  On Windows ARM64 ring needs LLVM's clang (`.cargo/config.toml`).
- **Windows ARM64 and x64:** build. **Android:** OpenDAL with webdav + fs passes
  `cargo check --target aarch64-linux-android`; ring itself needs the NDK's clang, so the full
  Android build is a CI matter.
- **Size** (release profile: `lto`, `opt-level = "s"`, `strip`): a binary with ureq + rustls/ring +
  tokio grows from 1.17 MB to 2.41 MB on ARM64 and from 1.35 MB to 2.64 MB on x64 — **about +1.2–1.3 MB**.
- **Dependencies:** 32 → 122 crates. The new stack is **reqwest + hyper** next to ureq; tokio is
  already there through Tauri. Duplicates are minor (`getrandom` 0.2/0.4, `windows-sys` 0.52/0.61).
- OpenDAL's HTTP transport is a public trait (`HttpTransport`). A transport over ureq would drop reqwest
  and most of the size; worth it only if the +1.2 MB or the second HTTP stack becomes a problem.

## OpenDAL 0.60.0: conditional WebDAV writes (`cond60`, 22.12.2026)

OpenDAL 0.60.0 adds the conditional writes 0.59.5 refused: `write_with_if_match`,
`write_with_if_none_match`, `write_with_if_not_exists`, `delete_with_if_match`. The probe's `cond60`
mode asks the same questions SyncKit's own `PUT`/`DELETE` answer today, against a local dav-server
(0.12) and raw fake servers for what dav-server cannot stage. The probe now builds on 0.60.0;
`Capability`'s fields became methods, which SyncKit does not read.

- **The conditional core works on dav-server:** a current-tag `if_match` write is accepted, a stale
  one, `if_not_exists` and `if_none_match(*)` on an existing file are `ConditionNotMatch` and the
  content is unchanged. A stale-tag conditional delete is refused and the file stays; the current
  tag deletes it. A write into a folder nobody made (`deep/nested/file.txt`) succeeds as it stands,
  so the make-parents-and-retry path is not needed against this server.
- **A refusal sent without reading the body** (412 from the headers alone, connection closed) comes
  back as `ConditionNotMatch`, not as a lost connection.
- **401** now arrives as `PermissionDenied` (0.59.5: `Unexpected`); the message still carries
  `status: 401`, so the sorting in `webdav.rs` keeps working.
- **A weak tag does not match:** `W/"…"` of the current tag gets a 412 from dav-server, as upstream's
  own server table says. Apache's weak-ETag settle in SyncKit is still needed; OpenDAL does not
  replace it.

**One case blocks delegating the delete to OpenDAL.** Under a 302 redirect whose target answers 204,
a conditional-less delete returned `Ok` — nothing was deleted, yet it counted as done. That is the
case spec §8 and PR #70 rule out for SyncKit's own client (a redirected write never counts as done).
The same delete under a 302 to a 200 or a 207 target failed, and a write under a 302 failed in every
variant tried (200 text, 204, Multistatus) — no false success, but as an `Unexpected` with a parse
error rather than a named redirect. A cross-origin 302 is followed (as a GET, without the body);
it never counted as done in these runs, but following it at all is against §8.

So the verdict of 29.11.2026 stands, narrowed: the conditional `PUT` may be delegable (minus
`put_once`, the condition header and the missing-folder retry), while SyncKit keeps its own
`DELETE`, its redirect rules and its weak-tag settle. Not run here: a real NAS (Apache `mod_dav`
weak ETags and concurrent `If-None-Match: *`, per upstream's table) and a 307/308 redirect to a real
file. Both belong before any delegation.

## What the spike does not answer

- The NAS over Tailscale, and https with a real or pinned certificate.
- Dropbox / Google Drive / OneDrive through OpenDAL (conditional writes, OAuth) — an optional step (spec §4.2);
  the clouds use SyncKit's own clients.
- SMB from Android — no SMB service in OpenDAL 0.59.5.
