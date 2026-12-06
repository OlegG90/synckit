//! What the stores built on Apache OpenDAL share: its errors sorted into the
//! store error kinds.

use crate::error::{Kind, StoreError};
use opendal::ErrorKind;

/// An OpenDAL failure as a store failure: "<label> <what> failed: <why>".
/// `denied` is what a refused permission means for this store: a login turned
/// down for a server, a file in use for a folder.
pub(crate) fn error(e: opendal::Error, label: &str, what: &str, denied: Kind) -> StoreError {
    let said = e.to_string();
    let kind = match e.kind() {
        ErrorKind::NotFound => Kind::NotFound,
        ErrorKind::PermissionDenied => denied,
        ErrorKind::RateLimited => Kind::RateLimited { after: None },
        ErrorKind::ConditionNotMatch | ErrorKind::AlreadyExists => Kind::Changed,
        ErrorKind::Unsupported | ErrorKind::ConfigInvalid => Kind::Unsupported,
        _ if said.contains("certificate") || said.contains("UnknownIssuer") => Kind::Certificate,
        // Windows' sharing violation: another program has the file open.
        _ if said.contains("os error 32") || said.contains("os error 33") => Kind::Busy,
        _ if e.is_temporary() => Kind::Offline,
        _ => Kind::Http { status: 0 },
    };
    StoreError::new(kind, format!("{label} {what} failed: {said}"))
}
