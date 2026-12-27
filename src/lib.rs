//! SyncKit: synchronisation between one person's devices, as an add-on for an
//! app (see docs/spec.md). This version gives the stores: a WebDAV server, a
//! folder, a document the app reaches through its platform, and the clouds
//! (Dropbox, Google Drive, OneDrive) with their sign-in, behind one interface
//! and one kind of error; the engine; and the data classes A–D.

mod classes;
mod engine;
mod error;
mod file;
mod lock;
mod platform;
mod secret;
mod store;

#[cfg(test)]
mod fake;

#[cfg(any(feature = "dropbox", feature = "gdrive", feature = "onedrive"))]
mod cloud;
#[cfg(feature = "dal")]
mod dal;
#[cfg(feature = "document")]
mod document;
#[cfg(feature = "dropbox")]
mod dropbox;
#[cfg(feature = "folder")]
mod folder;
#[cfg(feature = "gdrive")]
mod gdrive;
#[cfg(feature = "http")]
mod http;
#[cfg(any(feature = "dropbox", feature = "gdrive", feature = "onedrive"))]
mod oauth;
#[cfg(feature = "onedrive")]
mod onedrive;
#[cfg(feature = "dal")]
mod runtime;
#[cfg(feature = "webdav")]
mod webdav;

pub use classes::{
    download_blob, forget_members, forget_registers, last_written, members, merge_set, own_members, read_members, read_registers, record_member, registers, tidy_removals, write_own,
    DatasetRead, Format, Json, Layout, Member, MergedSet, OwnFile, Register, Timed, KEEP_MS, MAX_RECORDS_BYTES,
};
pub use engine::{now_ms, Action, Dataset, Engine, Event, Handler, Job, Pending, StoreState, MAX_ATTEMPTS, STATE_FILE};
pub use error::{Kind, StoreError};
pub use file::{FileHooks, Link, Local, Merge, Synced, Verdict};
pub use platform::{Network, Platform};
pub use secret::Secret;
pub use store::{sha256_hex, Caps, MAX_LISTING, Conditional, Entry, Precondition, Quota, Revision, Store};

#[cfg(any(feature = "dropbox", feature = "gdrive", feature = "onedrive"))]
pub use cloud::{Cloud, CloudSetup, Login};
#[cfg(feature = "document")]
pub use document::{Document, DocumentStore};
#[cfg(feature = "dropbox")]
pub use dropbox::Dropbox;
#[cfg(feature = "folder")]
pub use folder::Folder;
#[cfg(feature = "gdrive")]
pub use gdrive::GoogleDrive;
#[cfg(any(feature = "dropbox", feature = "gdrive", feature = "onedrive"))]
pub use oauth::{PendingLogin, Redirect};
#[cfg(feature = "onedrive")]
pub use onedrive::OneDrive;
#[cfg(feature = "webdav")]
pub use webdav::{WebDav, WebDavConfig};
