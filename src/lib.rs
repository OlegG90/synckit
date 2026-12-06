//! SyncKit: synchronisation between one person's devices, as an add-on for an
//! app (see docs/spec.md). This version gives the stores: a WebDAV server, a
//! folder, and the clouds (Dropbox, Google Drive, OneDrive) with their
//! sign-in, behind one interface and one kind of error.

mod classes;
mod engine;
mod error;
mod platform;
mod secret;
mod store;

#[cfg(any(feature = "dropbox", feature = "gdrive", feature = "onedrive"))]
mod cloud;
#[cfg(any(feature = "webdav", feature = "folder"))]
mod dal;
#[cfg(feature = "dropbox")]
mod dropbox;
#[cfg(feature = "folder")]
mod folder;
#[cfg(feature = "gdrive")]
mod gdrive;
#[cfg(any(feature = "webdav", feature = "dropbox", feature = "gdrive", feature = "onedrive"))]
mod http;
#[cfg(any(feature = "dropbox", feature = "gdrive", feature = "onedrive"))]
mod oauth;
#[cfg(feature = "onedrive")]
mod onedrive;
#[cfg(any(feature = "webdav", feature = "folder"))]
mod runtime;
#[cfg(feature = "webdav")]
mod webdav;

pub use classes::{download_blob, members, own_members, record_member, registers, write_own, Format, Json, Layout, Member, Register};
pub use engine::{now_ms, Action, Dataset, Engine, Event, Handler, Job, Pending, StoreState, MAX_ATTEMPTS, STATE_FILE};
pub use error::{Kind, StoreError};
pub use platform::{Network, Platform};
pub use secret::Secret;
pub use store::{sha256_hex, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};

#[cfg(any(feature = "dropbox", feature = "gdrive", feature = "onedrive"))]
pub use cloud::{Cloud, CloudSetup, Login};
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
