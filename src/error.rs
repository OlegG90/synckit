//! One error type for every store (spec §4.3): each kind gets one handling in
//! the engine, and the message is the sentence the app shows.

use std::fmt;
use std::time::Duration;

/// The kind of a store failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// No login is kept: the store is skipped, not failed.
    NotConnected,
    /// No answer: the network, a timeout, a refused connection.
    Offline,
    /// The login was turned down (an expired or revoked token, a wrong password).
    SignIn,
    /// The login was accepted, but it may not do this here (a read-only share,
    /// a folder the account may not write to).
    Forbidden,
    /// A condition failed: someone else wrote first.
    Changed,
    /// The file is in use (a folder's replace was refused).
    Busy,
    /// The store asks to slow down, for at least `after` when it says.
    RateLimited { after: Option<Duration> },
    /// No space left.
    Full,
    /// No such file.
    NotFound,
    /// The answer is not what SyncKit wrote (a foreign or broken file).
    Data,
    /// TLS refused the server's certificate.
    Certificate,
    /// Any other answer, by its HTTP status.
    Http { status: u16 },
    /// The store cannot do what was asked: a programming error.
    Unsupported,
}

impl Kind {
    /// What a failure of this kind says first, before the store's own words:
    /// the store's words alone would not tell a refused permission from a
    /// refused login.
    #[cfg(any(feature = "dal", feature = "http"))]
    pub(crate) fn preface(self) -> &'static str {
        match self {
            Kind::Forbidden => "the login is accepted, but it may not do this here. ",
            _ => "",
        }
    }
}

/// A store failure: its kind and the sentence shown for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError {
    pub kind: Kind,
    pub message: String,
}

impl StoreError {
    /// A failure of `kind` saying `message`.
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        StoreError { kind, message: message.into() }
    }

    /// A request that got no answer; `message` says why.
    pub fn offline(message: impl Into<String>) -> Self {
        StoreError::new(Kind::Offline, message)
    }

    /// A file that is not what SyncKit or the app wrote.
    pub fn data(message: impl Into<String>) -> Self {
        StoreError::new(Kind::Data, message)
    }

    /// A file that is not there.
    pub fn not_found(message: impl Into<String>) -> Self {
        StoreError::new(Kind::NotFound, message)
    }

    /// Any other failure, with no HTTP status of its own.
    pub fn other(message: impl Into<String>) -> Self {
        StoreError::new(Kind::Http { status: 0 }, message)
    }

    /// Something the store cannot do.
    pub fn unsupported(message: impl Into<String>) -> Self {
        StoreError::new(Kind::Unsupported, message)
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StoreError {}

/// Commands report failures as sentences.
impl From<StoreError> for String {
    fn from(e: StoreError) -> String {
        e.message
    }
}
