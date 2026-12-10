//! What SyncKit needs from the platform it runs on (spec §7.2), given by the
//! app: the credential store where logins are kept, the network's state, and
//! the browser for a sign-in.

use crate::secret::Secret;

/// The network as the platform sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    Offline,
    /// A network that may cost (mobile data): book files wait.
    Metered,
    Unmetered,
}

/// The platform under SyncKit. Credential keys are the ones the app names in
/// a store's setup, so the logins an app already keeps stay where they are.
pub trait Platform: Send + Sync {
    /// A secret kept under `key` (Windows Credential Manager, Android Keystore).
    fn credential_get(&self, key: &str) -> Option<Secret>;
    /// Keeps a secret under `key`.
    fn credential_set(&self, key: &str, value: &Secret) -> Result<(), String>;
    /// Forgets the secret under `key`.
    fn credential_delete(&self, key: &str);
    /// The network's state now. SyncKit does not read it itself: the engine
    /// asks the app's `Handler::files_allowed`, which weighs it with the
    /// person's own choice about mobile data.
    fn network(&self) -> Network;
    /// Opens an address in the system browser.
    fn open_browser(&self, url: &str) -> Result<(), String>;
}
