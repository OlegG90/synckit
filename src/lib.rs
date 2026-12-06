//! SyncKit: synchronisation between one person's devices, as an add-on for an
//! app (see docs/spec.md). This version gives the stores: a WebDAV server and
//! a folder, behind one interface and one kind of error.

mod error;
mod secret;
mod store;

#[cfg(any(feature = "webdav", feature = "folder"))]
mod dal;
#[cfg(feature = "webdav")]
mod http;
#[cfg(any(feature = "webdav", feature = "folder"))]
mod runtime;
#[cfg(feature = "folder")]
mod folder;
#[cfg(feature = "webdav")]
mod webdav;

pub use error::{Kind, StoreError};
pub use secret::Secret;
pub use store::{sha256_hex, Caps, Conditional, Entry, Precondition, Quota, Revision, Store};

#[cfg(feature = "folder")]
pub use folder::Folder;
#[cfg(feature = "webdav")]
pub use webdav::{WebDav, WebDavConfig};
