//! Graceful shutdown on `SIGTERM` or `SIGINT` (`Ctrl+C`/`Ctrl+Break` on
//! Windows).
//!
//! When a shutdown signal arrives, Encore stops Pub/Sub intake, waits for
//! in-flight message handlers to complete, flushes metrics and telemetry, and
//! exits with status `0` if cleanup finished within the shutdown deadline (or
//! `1` otherwise).
//!
//! An application serving requests should drain them before Encore cleans up:
//! pass [`signal`] to your server's graceful shutdown hook, then await
//! [`drained`]. Encore starts cleanup as soon as the application finishes
//! draining or the shutdown deadline passes, whichever comes first.
//!
//! ```ignore
//! axum::serve(listener, app)
//!     .with_graceful_shutdown(encore::shutdown::signal())
//!     .await?;
//! std::process::exit(encore::shutdown::drained().await.code());
//! ```

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Once, OnceLock};

use encore_sdk_core::Runtime as CoreRuntime;
use tokio::sync::watch;

pub use encore_sdk_core::shutdown::ShutdownResult;

/// Set by [`signal`]: on the signal, cleanup waits for [`drained`].
static COOPERATIVE: AtomicBool = AtomicBool::new(false);
/// Set by [`drained`]: the app exits once cleanup completes.
static DRAINED: AtomicBool = AtomicBool::new(false);
/// Ensures signal watchers are installed at most once.
static WATCHED: Once = Once::new();

/// True once a shutdown signal has begun the shutdown.
fn signalled() -> &'static watch::Sender<bool> {
    static SIGNALLED: OnceLock<watch::Sender<bool>> = OnceLock::new();
    SIGNALLED.get_or_init(|| watch::channel(false).0)
}

/// Installs Encore's `SIGTERM`/`SIGINT` (and Windows stop-request) shutdown
/// signal watchers.
///
/// Calling this opts in to Encore-managed shutdown signals when bringing your
/// own server instead of using [`crate::run`]. Subsequent calls are no-ops,
/// and no watchers are installed in test environments.
pub fn watch_signals() {
    let core = crate::runtime::core();
    WATCHED.call_once(|| watch(core));
}

/// Starts graceful shutdown programmatically without waiting for an OS signal.
///
/// When `cooperative` is `true`, Encore waits for [`drained`] / [`finish`]
/// before closing infrastructure (up to the shutdown deadline).
pub fn begin(cooperative: bool) {
    if cooperative {
        COOPERATIVE.store(true, Ordering::SeqCst);
    }
    let core = crate::runtime::core();
    begin_core(core, cooperative);
    signalled().send_replace(true);
}

/// Resolves when a shutdown signal is received (or [`begin`] is called).
///
/// Calling this function installs Encore's signal watchers and defers Encore's
/// cleanup until [`drained`] / [`finish`] is awaited or the shutdown deadline
/// passes.
pub fn signal() -> impl Future<Output = ()> + Send + 'static {
    COOPERATIVE.store(true, Ordering::SeqCst);
    watch_signals();
    wait_for_begin()
}

/// Resolves when shutdown begins via [`begin`] or an already-installed signal
/// watcher, without installing OS signal handlers itself.
pub(crate) fn wait_for_begin() -> impl Future<Output = ()> + Send + 'static {
    COOPERATIVE.store(true, Ordering::SeqCst);
    let mut rx = signalled().subscribe();
    async move {
        _ = rx.wait_for(|signalled| *signalled).await;
    }
}

/// Marks the application as drained (starting shutdown if it has not begun
/// yet) and waits for Encore's cleanup to complete.
///
/// Equivalent to [`drained`].
pub async fn finish() -> ShutdownResult {
    drained().await
}

/// Notifies Encore that the application has finished draining its work, and
/// waits for Encore's cleanup to complete.
///
/// If no shutdown signal has been received yet, this initiates shutdown. Once
/// this function returns, the application should exit with the returned
/// [`ShutdownResult::code`].
pub async fn drained() -> ShutdownResult {
    DRAINED.store(true, Ordering::SeqCst);
    let core = crate::runtime::core();
    begin_core(core, false);
    core.shutdown_controller().mark_application_drained();
    completed(core).await
}

fn begin_core(core: &CoreRuntime, cooperative: bool) {
    let _guard = core.tokio_handle().enter();
    core.shutdown_controller().begin(cooperative);
}

async fn completed(core: &CoreRuntime) -> ShutdownResult {
    let result = core
        .shutdown_controller()
        .completed()
        .await
        .unwrap_or_else(|err| {
            tracing::error!("failed to await shutdown completion: {err}");
            ShutdownResult::Failed
        });
    crate::console_log::flush();
    result
}

/// Shuts down on SIGTERM or SIGINT, exiting once cleanup completes unless the
/// app has drained, in which case the app exits. Not in tests, as in Go.
pub(crate) fn watch(core: &'static CoreRuntime) {
    use encore_sdk_core::encore::runtime::v1::environment::Type;
    let testing = core
        .config_proto()
        .environment
        .as_ref()
        .is_some_and(|env| env.env_type() == Type::Test);
    if testing {
        return;
    }
    let _guard = core.tokio_handle().enter();
    let handle = match encore_sdk_core::shutdown::watch(core.shutdown_config().clone()) {
        Ok(handle) => handle,
        Err(err) => {
            tracing::error!("not listening for shutdown signals: {err}");
            return;
        }
    };
    core.tokio_handle().spawn(async move {
        handle.cancelled().await;
        begin_core(core, COOPERATIVE.load(Ordering::SeqCst));
        signalled().send_replace(true);
        let result = completed(core).await;
        if !DRAINED.load(Ordering::SeqCst) {
            std::process::exit(result.code());
        }
    });
}
