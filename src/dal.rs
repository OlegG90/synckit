//! What the stores built on Apache OpenDAL share: time limits, so a store
//! that stops answering never holds a round for good, and its errors sorted
//! into the store error kinds.

use crate::error::{Kind, StoreError};
use opendal::layers::TimeoutLayer;
use opendal::{ErrorKind, Operator};
use std::time::Duration;

/// How long a call that moves no file (a listing, a stat, a delete) may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a file's transfer may go without moving a byte.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// An operator that gives up on a store that stopped answering: the failure
/// is temporary, so the job is tried again later.
pub(crate) fn limited(op: Operator) -> Operator {
    op.layer(TimeoutLayer::new().with_timeout(CALL_TIMEOUT).with_io_timeout(STALL_TIMEOUT))
}

/// An OpenDAL failure as a store failure: "<label> <what> failed: <why>".
/// `denied` is what a refused permission means for this store: a login that
/// may not do this for a server, a file in use for a folder.
pub(crate) fn error(e: opendal::Error, label: &str, what: &str, denied: Kind) -> StoreError {
    let said = e.to_string();
    let kind = match e.kind() {
        ErrorKind::NotFound => Kind::NotFound,
        ErrorKind::PermissionDenied => denied,
        // OpenDAL gives a 401 as an unexpected answer; its status is in the
        // response it keeps in the error's context.
        _ if said.contains("status: 401") => Kind::SignIn,
        ErrorKind::RateLimited => Kind::RateLimited { after: None },
        ErrorKind::ConditionNotMatch | ErrorKind::AlreadyExists => Kind::Changed,
        ErrorKind::Unsupported | ErrorKind::ConfigInvalid => Kind::Unsupported,
        _ if said.contains("certificate") || said.contains("UnknownIssuer") => Kind::Certificate,
        // Windows' sharing violation: another program has the file open.
        _ if said.contains("os error 32") || said.contains("os error 33") => Kind::Busy,
        _ if e.is_temporary() => Kind::Offline,
        _ => Kind::Http { status: 0 },
    };
    let why = if kind == Kind::Forbidden { crate::error::FORBIDDEN } else { "" };
    StoreError::new(kind, format!("{label} {what} failed: {why}{said}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(e: opendal::Error, denied: Kind) -> Kind {
        error(e, "The store", "read", denied).kind
    }

    #[test]
    fn failures_are_sorted_into_the_store_kinds() {
        assert_eq!(kind(opendal::Error::new(ErrorKind::NotFound, "gone"), Kind::SignIn), Kind::NotFound);
        assert_eq!(kind(opendal::Error::new(ErrorKind::PermissionDenied, "403"), Kind::Forbidden), Kind::Forbidden);
        let refused = opendal::Error::new(ErrorKind::Unexpected, "").with_context("response", "Parts { status: 401, version: HTTP/1.1 }");
        assert_eq!(kind(refused, Kind::Forbidden), Kind::SignIn, "a login turned down");
        assert_eq!(kind(opendal::Error::new(ErrorKind::PermissionDenied, "403"), Kind::Busy), Kind::Busy, "a folder's file in use");
        assert_eq!(kind(opendal::Error::new(ErrorKind::RateLimited, "429"), Kind::SignIn), Kind::RateLimited { after: None });
        assert_eq!(kind(opendal::Error::new(ErrorKind::ConditionNotMatch, "412"), Kind::SignIn), Kind::Changed);
        assert_eq!(kind(opendal::Error::new(ErrorKind::AlreadyExists, "exists"), Kind::SignIn), Kind::Changed);
        assert_eq!(kind(opendal::Error::new(ErrorKind::Unsupported, "no"), Kind::SignIn), Kind::Unsupported);
        assert_eq!(kind(opendal::Error::new(ErrorKind::Unexpected, "invalid peer certificate: UnknownIssuer"), Kind::SignIn), Kind::Certificate);
        assert_eq!(kind(opendal::Error::new(ErrorKind::Unexpected, "rename failed (os error 32)"), Kind::SignIn), Kind::Busy);
        assert_eq!(kind(opendal::Error::new(ErrorKind::Unexpected, "connection reset").set_temporary(), Kind::SignIn), Kind::Offline);
        assert_eq!(kind(opendal::Error::new(ErrorKind::Unexpected, "500"), Kind::SignIn), Kind::Http { status: 0 });
    }

    #[test]
    fn the_message_names_the_store_and_what_failed() {
        let e = error(opendal::Error::new(ErrorKind::NotFound, "gone"), "WebDAV", "read", Kind::SignIn);
        assert!(e.message.starts_with("WebDAV read failed: "), "{}", e.message);
    }
}
