//! SyncKit's own async runtime, for the stores built on OpenDAL. The app's
//! threads call the stores synchronously; each call hands its future to this
//! runtime and waits for the answer, so it works the same from a plain
//! thread and from a thread of the app's own runtime (a Tauri command).

use crate::error::StoreError;
use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::runtime::Runtime;

/// The runtime, made on first use: one worker thread is plenty for a few
/// requests at a time.
fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        install_tls();
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("synckit")
            .enable_all()
            .build()
            .expect("SyncKit's runtime")
    })
}

/// Installs rustls on ring (the apps' TLS) and OpenDAL's HTTP transport, which
/// the provider-less transport feature leaves to the caller. An app that
/// installed a provider already keeps its own.
// ring's provider is deprecated for lacking post-quantum key exchange; the
// apps' TLS is ring, so SyncKit keeps to it until they move together.
#[allow(deprecated)]
fn install_tls() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    #[cfg(feature = "webdav")]
    opendal_http_transport_reqwest::install_default();
}

/// The longest a call may take in all, a last guard behind the stores' own
/// time limits: a caller never waits for good.
const CALL_LIMIT: Duration = Duration::from_secs(30 * 60);

/// Runs a future on SyncKit's runtime and waits for its answer. A future that
/// panics is a failure of the call, never of the caller; one that outlives
/// `CALL_LIMIT` is dropped and fails as offline.
pub(crate) fn run<T: Send + 'static>(future: impl Future<Output = Result<T, StoreError>> + Send + 'static) -> Result<T, StoreError> {
    run_within(future, CALL_LIMIT)
}

/// `run`, with the limit given.
fn run_within<T: Send + 'static>(future: impl Future<Output = Result<T, StoreError>> + Send + 'static, limit: Duration) -> Result<T, StoreError> {
    let (answer, wait) = std::sync::mpsc::channel();
    runtime().spawn(async move {
        let answered = tokio::time::timeout(limit, future).await.unwrap_or_else(|_| Err(StoreError::offline("The store took too long to answer.")));
        let _ = answer.send(answered);
    });
    wait.recv().unwrap_or_else(|_| Err(StoreError::new(crate::Kind::Http { status: 0 }, "The store's request broke off.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_from_a_plain_thread_and_from_inside_another_runtime() {
        assert_eq!(run(async { Ok(1) }), Ok(1));
        let outer = tokio::runtime::Builder::new_current_thread().build().unwrap();
        assert_eq!(outer.block_on(async { run(async { Ok(2) }) }), Ok(2));
    }

    #[test]
    fn a_call_that_never_ends_fails_as_offline() {
        let stuck = run_within::<()>(std::future::pending(), Duration::from_millis(50));
        assert_eq!(stuck.unwrap_err().kind, crate::Kind::Offline);
    }

    #[test]
    fn a_panic_is_a_failed_call() {
        let failed = run::<()>(async { panic!("boom") });
        assert!(failed.is_err());
        assert_eq!(run(async { Ok(3) }), Ok(3), "the runtime goes on");
    }
}
