# Working on SyncKit

Instructions for coding agents (and people) changing this repository. `CLAUDE.md` adds what is specific
to Claude Code.

## The project

SyncKit ([github.com/OlegG90/synckit](https://github.com/OlegG90/synckit), public, MIT) is a Rust
library that gives a Tauri app synchronisation between one person's devices **as an add-on**: stores
(WebDAV and a network folder first, clouds as extras), sign-in, a background engine and merge rules for
common kinds of data. The source of truth is [docs/spec.md](docs/spec.md). The library is one crate,
`synckit`, at the repository root, with a cargo feature per store (spec §3); `spikes/` holds the probes
the spec relies on, with results in [spikes/RESULTS.md](spikes/RESULTS.md).

| Path | What |
|---|---|
| `docs/spec.md` | The specification (behaviour, interfaces, open questions) |
| `.github/ISSUE_TEMPLATE/feature-request.md` | The form a request for new functionality comes in |
| `src/store.rs`, `error.rs` | The `Store` interface and its one error type |
| `src/webdav.rs`, `folder.rs`, `dal.rs` | WebDAV and a folder, over OpenDAL |
| `src/cloud.rs`, `dropbox.rs`, `gdrive.rs`, `onedrive.rs`, `oauth.rs`, `http.rs` | The clouds and their sign-in |
| `src/engine.rs`, `classes.rs`, `file.rs`, `lock.rs` | The background engine; the data classes' files and merge rules (B, C, D in `classes.rs`, A in `file.rs`); work on shared state that must not overlap (`lock.rs`) |
| `src/platform.rs`, `runtime.rs`, `secret.rs` | What the app gives (credentials, network, browser), the async runtime, secrets |
| `src/fake.rs` | A store in memory with faults on demand, for tests |
| `.github/workflows/ci.yml` | CI: Windows x64 and ARM64 tests, clippy, an Android build, `npm run clean` |
| `.github/workflows/audit.yml` | `cargo audit`, also weekly |
| `spikes/opendal-probe` | Probes a store: `webdav-local`, `webdav <url>`, `fs <dir>` |
| `spikes/size-probe` | What OpenDAL adds to a release binary |
| `spikes/android-check` | `cargo check` of OpenDAL for `aarch64-linux-android` without the NDK |
| `spikes/RESULTS.md` | What the spikes found |
| `.cargo/config.toml` | clang for ring on Windows ARM64 |

## Principles that decide design questions

- **An app is complete without SyncKit.** SyncKit only adds sync: it never takes over a main function or
  the app's own data, and an app must build and work with it compiled out (spec §1, §7.4).
- **SyncKit knows the shape of the data, not what the app does** — datasets and classes A–D (spec §6).
- **NAS first, clouds as extras.** New stores are written only here, never inside an app.
- **Nothing is silently lost:** no write over another device's unseen write, no overwrite of a file that
  cannot be read, deletions are records.

## Requests for new functionality

SyncKit stands on its own: it answers for its API, its layouts and its versions. Which apps use it, on
which version, and when they move is not tracked or weighed here.

- **Work on SyncKit happens in this repository,** in a session or by an agent started here. Work on an
  app does not edit SyncKit (its checkout, a path dependency or Cargo's git cache); what is missing is
  asked for with an issue (the *Feature request* form).
- **Restate the request as a capability** in SyncKit's own terms (stores, datasets, classes, the engine,
  the platform) before designing it. If it cannot be said without the words of one app's domain, the
  answer is a hook or a setting the app fills in, not a feature here.
- **Decide on the principles** (*Principles that decide design questions*) **and the spec,** not on who
  asks. A feature goes in when it is part of synchronisation and makes sense to an app of any domain.
- **Take the smallest form that does it:** the API as it is, then an extension point (a hook, a trait
  method with a default, a field in `Dataset` or the platform), then a feature.
- **Names test:** code, doc comments and the spec carry no app's terms. Tests may use made-up app-like
  data.
- Record design decisions that change what SyncKit promises in the spec, in the same branch; the
  maintainer's decisions log (see `CLAUDE.md`) gets one line per decision.

## Rules

- **English** for everything in the repository: code, comments, docs, commit messages.
- **The repository is public** ([OlegG90/synckit](https://github.com/OlegG90/synckit), MIT). Before every
  commit and push, check each changed file for private data: no real databases, passwords, tokens, host
  names or addresses of the maintainer's network (write `nas`, `\\nas\share`), personal paths or e-mail
  addresses in code, tests, docs, logs, issues or PRs. Tests use made-up data and local servers.
- **The spec changes with the code.** A change in behaviour or interface updates `docs/spec.md` in the
  same branch; a finding from a probe goes into `spikes/RESULTS.md`.
- **Released layouts are a contract.** File names and formats already in stores (spec §6.5) and the keys
  credentials are kept under (spec §7.2) are the users' data: never renamed or reshaped without a
  migration.
- **Write like the surrounding code:** its naming, comment density and style. Doc comments say what a
  function does for its caller in plain sentences.
- **No formatters.** Neither `rustfmt` / `cargo fmt` nor Prettier. Keep each file's line endings.
- **Dependencies:** rustls on **ring** (never aws-lc-rs); a new dependency is named in the change's
  summary with why it is needed.
- Delete or overwrite files, branches, tags or data only after the maintainer confirms. Probes against
  real servers work only inside a `synckit-spike-<millis>` folder they create and remove.

## Workflow

Every change goes through a branch and a pull request; nothing is committed to `main` directly.

0. **Record first, then do.** The task has a ticket on the board before the first edit: `todo`, with a
   description and acceptance criteria. Set it to `progress` before starting. No ticket, no work; a small
   fix needs one line. Work found on the way gets a ticket of its own. An issue gets a ticket that links to
   it: the issue is the request, the ticket is where the work stands.
1. **Sync:** `git fetch`, switch to `main`, `git pull --ff-only`. Uncommitted changes in the checkout:
   stop and ask; never stash or discard them silently.
2. **Branch** from the updated `main`: `feat/…`, `fix/…`, `docs/…`, `spike/…`, `chore/…`, `ci/…`.
3. **Implement** on that branch, with tests where logic changes, and the spec updated.
4. **Review** the branch diff for bugs against the spec, and fix what the review confirms.
5. **Simplify:** a quality pass over the diff, with no change in behaviour.
6. **Pull request** against `main`: what changed and why, how it was verified (tests, probes against
   which servers), the request's issue if there is one (`Closes #n`), and a *Compatibility* section:
   what changes in the public API, the layouts and the credential keys, and what of it is breaking
   (or "nothing").
7. **Merging is the maintainer's call.** Before anything that depends on a merge (a tag, deleting a
   branch), check that `gh pr view <n> --json state` says `MERGED`. After the merge: sync `main` and
   delete the branch, locally and on GitHub, and set the ticket to `done`.

The checks must be green before a merge; a red one is fixed, not bypassed. Dependabot's pull requests need
no ticket unless they need changes in the code.

Spike branches (`spike/…`) hold throwaway probes: steps 4–5 are skipped for them, and the PR says so.

### Board

The tickets are in the maintainer's vault, in Ukrainian: `40 Проєкти/ArchResearch/SyncKit/Board`. They track
the work; behaviour is in the spec. Without access to the vault, say in the pull request which ticket it
needs.

## Versions

SyncKit is used by git tag (`synckit = { git = "https://github.com/OlegG90/synckit", tag =
"vX.Y.Z" }`). Tags are cut from `main` only, after the merge, and when the maintainer asks. A breaking
change to the API comes with a new minor version (0.x).

## Building and testing

```
npm run clean                                 # removes the crate's and each spike's target dirs
cargo test                                    # the library, every store feature on
cargo clippy --all-targets
cargo test --no-default-features              # the engine and the classes alone
cargo test --lib on_a_real_server -- --nocapture
                                              # WebDAV writes on a real server: SYNCKIT_DAV_URL (a folder
                                              # that is there) / SYNCKIT_DAV_USER / SYNCKIT_DAV_PASS

cd spikes/opendal-probe
cargo build
cargo run -- webdav-local                     # an in-process WebDAV server, no setup
cargo run -- fs <dir>                         # a folder; a UNC path reaches the NAS over SMB
cargo run -- webdav <url>                     # a real server: SYNCKIT_DAV_USER / SYNCKIT_DAV_PASS
```

- **Toolchain:** Rust (MSVC) and Visual Studio Build Tools with the C++ workload. For ARM64, also LLVM
  (`winget install LLVM.LLVM`): ring compiles C with clang, and `.cargo/config.toml` points at
  `C:/Program Files/LLVM`.
- **UNC paths:** run probes with `\\host\share` paths from PowerShell. Git Bash turns `\\host\share` into
  `\host\share`, which lands on the current drive.
- **Android:** the NDK has no Windows-on-ARM64 build and ring needs its clang, so a full Android build
  belongs in CI; locally, `cargo check --target aarch64-linux-android` works for code without ring
  (`spikes/android-check`).
- **Real servers are opt-in.** The maintainer sets the credentials in their own terminal and runs the
  probe there; tests that need a server skip without its environment variables.
