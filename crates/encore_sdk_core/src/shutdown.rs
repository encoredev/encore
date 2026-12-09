use std::panic::AssertUnwindSafe;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::FutureExt;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::encore::runtime::v1 as runtimepb;

pub use crate::Resources;
/// The stop the daemon asks of a process on Windows, through an event rather
/// than a signal, for the SDK hosts that handle their signals themselves to
/// take as SIGTERM. [`watch`] takes it already.
pub use encore_os::signal::{listen_stop_request, wait_stop_request};

/// Current cleanup progress. A timeout does not stop phase updates.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub enum ShutdownPhase {
    NotStarted,
    Started,
    Cleanup,
    Completed,
}

/// The latest cleanup phase and the outcome reported to shutdown callers.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct ShutdownState {
    pub phase: ShutdownPhase,
    /// Once reported, this outcome does not change even if cleanup continues.
    pub result: Option<ShutdownResult>,
}

impl Default for ShutdownState {
    fn default() -> Self {
        Self {
            phase: ShutdownPhase::NotStarted,
            result: None,
        }
    }
}

/// `ShutdownResult` reports whether the shutdown was successful during the grace period or not.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
#[must_use]
pub enum ShutdownResult {
    Success,
    /// The deadline elapsed; cleanup continues while the executor remains alive.
    Timeout,
    /// The cleanup task panicked or was cancelled before a timeout was recorded.
    Failed,
}

impl ShutdownResult {
    /// The process exit code: 0 for [`Self::Success`], else 1.
    pub fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::Timeout | Self::Failed => 1,
        }
    }
}

/// Errors encountered while waiting for shutdown progress.
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum ShutdownError {
    #[error("shutdown has not started; call begin first")]
    NotStarted,

    #[error("shutdown stopped before reaching {0:?}")]
    Interrupted(ShutdownPhase),
}

/// The servers the runtime runs on the host's behalf — a gateway program's
/// gateway — which the shutdown stops and drains as it does Pub/Sub's
/// subscriptions: when it begins, they stop taking requests, and cleanup
/// waits for them to finish what they took, or for the deadline.
///
/// A server is a task [`Self::spawn`]ed here that returns once
/// [`Self::stopping`] is cancelled and its work is done.
///
/// A server that is the container's way in — a gateway program owning the
/// external port — drains first, as the container's gateway process did:
/// while load balancers see its healthz fail, it keeps serving, and the
/// services behind it with it. It takes a [`Hold`], which holds the shutdown
/// back, its deadline included, until the server drops it: nothing is
/// stopped or closed while it drains.
#[derive(Default)]
pub struct Serving {
    stop: CancellationToken,
    tasks: TaskTracker,
    /// Cancelled when the shutdown begins, before anything is stopped.
    begun: CancellationToken,
    /// A token for each [`Hold`] still held.
    holds: TaskTracker,
    /// Cancelled when the host stops waiting for the drains held.
    hurried: CancellationToken,
}

/// Holds the shutdown back while a server drains first, until dropped. See
/// [`Serving`].
pub struct Hold {
    begun: CancellationToken,
    hurried: CancellationToken,
    _held: tokio_util::task::task_tracker::TaskTrackerToken,
}

impl Hold {
    /// Cancelled when the shutdown begins: the server's cue to start its
    /// drain.
    pub fn begun(&self) -> CancellationToken {
        self.begun.clone()
    }

    /// Cancelled when the host stops waiting for the drain, as on a second
    /// signal ([`ShutdownController::force_cleanup`]): the server's cue to
    /// end it, and drop the hold.
    pub fn hurried(&self) -> CancellationToken {
        self.hurried.clone()
    }
}

impl Serving {
    /// Cancelled when the shutdown begins, or once no [`Hold`] holds it
    /// back: a server's cue to stop taking requests.
    pub fn stopping(&self) -> CancellationToken {
        self.stop.clone()
    }

    /// Runs `server` on `handle`, and has cleanup wait for it.
    pub fn spawn<F>(&self, handle: &tokio::runtime::Handle, server: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.tasks.spawn_on(server, handle);
    }

    /// Holds the shutdown back, once it begins, until the returned [`Hold`]
    /// is dropped: for a server that drains first.
    pub fn hold(&self) -> Hold {
        Hold {
            begun: self.begun.clone(),
            hurried: self.hurried.clone(),
            _held: self.holds.token(),
        }
    }

    /// Tells the servers that drain first to start: the shutdown calls it
    /// as it begins.
    pub(crate) fn begin(&self) {
        self.begun.cancel();
        self.holds.close();
    }

    /// Once every [`Hold`] has been dropped, after [`Self::begin`]: the
    /// shutdown proper, and its deadline, wait for it.
    pub(crate) fn held(&self) -> impl std::future::Future<Output = ()> + Send + 'static + use<> {
        let holds = self.holds.clone();
        async move { holds.wait().await }
    }

    /// Tells the servers draining first to end their drains, if any still
    /// holds the shutdown back and has not been told: then `true`.
    pub(crate) fn hurry(&self) -> bool {
        if self.holds.is_empty() || self.hurried.is_cancelled() {
            return false;
        }
        self.hurried.cancel();
        true
    }

    /// Tells the servers to stop: the shutdown calls it as it begins, once
    /// no [`Hold`] holds it back.
    pub fn stop(&self) {
        self.stop.cancel();
        self.tasks.close();
    }

    /// Once every server has returned, after [`Self::stop`]: cleanup waits
    /// for it.
    pub async fn drained(&self) {
        self.tasks.wait().await;
    }
}

/// Coordinates resource cleanup within a deadline without exiting the host process.
///
/// A shutdown can either be cooperative with an application or not
/// - Cooperative shutdown means that the Encore runtime should await the application cleanup.
/// - Uncooperative means that the Encore runtime can just go ahead and shutdown once shutdown
///   shutdown signal arrives.
///
/// The graceful shutdown sequence for the Encore runtime is:
///
/// Close & Drain Pub/Sub, and stop & drain the servers (see [`Serving`])
///     ↓
/// If cooperative: Await application cleanup
///     ↓
/// Close SQL, Redis, and object storage concurrently
///     ↓
/// Collect & export final Metrics
///     ↓
/// Send buffered trace events and stop reporting
///
/// The default cleanup deadline is five seconds. The host decides how to handle a timeout.
pub struct ShutdownController {
    config: ShutdownConfig,
    resources: Arc<Resources>,
    state: OnceLock<watch::Receiver<ShutdownState>>,
    application_drained: CancellationToken,
    force_cleanup: CancellationToken,
}

impl ShutdownController {
    pub fn new(config: ShutdownConfig, resources: Arc<Resources>) -> Self {
        Self {
            config,
            resources,
            state: OnceLock::new(),
            application_drained: CancellationToken::new(),
            force_cleanup: CancellationToken::new(),
        }
    }

    /// Start cleanup once and return immediately.
    /// The first caller chooses whether to await application cleanup.
    /// Call this within the runtime's Tokio context; cleanup runs independently
    /// of callers waiting on [`Self::completed`].
    ///
    /// A server that drains first holds the shutdown back until it has
    /// ([`Serving`]): its deadline starts once the server drops its hold, or
    /// cleanup is forced.
    pub fn begin(&self, cooperative: bool) {
        self.state.get_or_init(|| {
            let resources = Arc::clone(&self.resources);
            let application_drained = self.application_drained.clone();
            let force_cleanup = self.force_cleanup.clone();
            resources.serving().begin();
            let held = {
                let held = resources.serving().held();
                let forced = self.force_cleanup.clone();
                async move {
                    tokio::select! {
                        _ = held => {}
                        _ = forced.cancelled() => {}
                    }
                }
            };
            spawn_cleanup(self.config.total, held, move |state| {
                Self::graceful_shutdown(
                    resources,
                    application_drained,
                    force_cleanup,
                    cooperative,
                    state,
                )
            })
        });
    }

    // Gets the current `ShutdownPhase`
    pub fn phase(&self) -> ShutdownPhase {
        self.state().phase
    }

    async fn wait_for_phase(&self, phase: ShutdownPhase) -> Result<ShutdownState, ShutdownError> {
        let mut receiver = self.state.get().ok_or(ShutdownError::NotStarted)?.clone();

        let snapshot = *receiver
            .wait_for(|state| state.phase >= phase)
            .await
            .map_err(|_| ShutdownError::Interrupted(phase))?;

        Ok(snapshot)
    }

    /// Wait until shutdown has reached or passed [`ShutdownPhase::Started`].
    /// Returns [`ShutdownError::NotStarted`] if [`Self::begin`] has not been called.
    pub async fn started(&self) -> Result<ShutdownState, ShutdownError> {
        self.wait_for_phase(ShutdownPhase::Started).await
    }

    /// Wait until shutdown has reached or passed [`ShutdownPhase::Cleanup`].
    /// Returns [`ShutdownError::NotStarted`] if [`Self::begin`] has not been called.
    pub async fn cleanup(&self) -> Result<ShutdownState, ShutdownError> {
        self.wait_for_phase(ShutdownPhase::Cleanup).await
    }

    /// Wait for actual cleanup completion, even after the deadline has elapsed.
    /// A recorded timeout remains the result when cleanup eventually finishes.
    /// Cancelling this wait does not cancel cleanup.
    /// Returns [`ShutdownError::NotStarted`] if [`Self::begin`] has not been called.
    pub async fn completed(&self) -> Result<ShutdownResult, ShutdownError> {
        let state = self.wait_for_phase(ShutdownPhase::Completed).await?;
        // Completed and its result are published together by finish().
        Ok(state.result.expect("completed shutdown has a result"))
    }

    /// Read the latest phase and reported outcome, including before shutdown starts.
    pub fn state(&self) -> ShutdownState {
        self.state
            .get()
            .map(|receiver| *receiver.borrow())
            .unwrap_or_default()
    }

    /// Request cleanup without waiting for active work to drain.
    ///
    /// Returns [`ShutdownError::NotStarted`] if [`Self::begin`] has not been called.
    /// Await [`Self::cleanup`] to observe the transition. Repeated calls are harmless.
    /// This does not terminate active handlers or change the reported result by itself.
    ///
    /// While a server that drains first holds the shutdown back ([`Serving`]),
    /// the first call only ends its drain, as a second signal stopped the
    /// container's gateway process: the shutdown then proceeds as begun,
    /// waiting for the requests the server took. A later call forces cleanup.
    pub fn force_cleanup(&self) -> Result<(), ShutdownError> {
        self.state.get().ok_or(ShutdownError::NotStarted)?;
        if self.resources.serving().hurry() {
            return Ok(());
        }
        self.force_cleanup.cancel();
        Ok(())
    }

    fn set_phase(state: &watch::Sender<ShutdownState>, phase: ShutdownPhase) {
        state.send_modify(|state| state.phase = phase);
    }

    fn mark_timeout(state: &watch::Sender<ShutdownState>) {
        state.send_modify(|state| state.result = Some(ShutdownResult::Timeout));
    }

    fn finish(state: &watch::Sender<ShutdownState>, phase: ShutdownPhase, result: ShutdownResult) {
        state.send_modify(|state| {
            state.phase = phase;
            // Preserve a timeout already reported while cleanup was still running.
            state.result.get_or_insert(result);
        });
    }

    /// Drain Pub/Sub and flush metrics and traces without exiting the process.
    async fn graceful_shutdown(
        resources: Arc<Resources>,
        application_drained: CancellationToken,
        force_cleanup: CancellationToken,
        cooperative: bool,
        state: watch::Sender<ShutdownState>,
    ) {
        // Stop pubsub subscriptions from fetching new messages,
        // then wait for in-flight message handlers to finish inside the drain block.
        resources.pubsub().cancel_token().cancel();
        // And the servers from taking requests, as a server the app runs
        // itself stops when its drain begins. One that drains first has
        // drained by now.
        resources.serving().stop();
        Self::set_phase(&state, ShutdownPhase::Started);

        // Both of these are tasks which are potentially cooperative
        //
        // PubSub handler cancellation requires cooperation from the host application runtime, if it
        // doesn't cooperate then the Encore runtime should proceed no matter what.
        //
        // Application cleanup requires that the application signals that it is done by calling mark
        // application drained from the language runtime. If the application doesn't cooperate then
        // the Encore runtime should proceed no matter.
        let drain = async {
            tokio::join!(resources.pubsub().drain(), resources.serving().drained());

            // Cooperative shutdown waits for the host to finish application cleanup.
            if cooperative {
                application_drained.cancelled().await;
            }
        };

        let mut receiver = state.subscribe();

        tokio::select! {
            // Happy path: drain finishes first, and the cleanup phase begins.
            _ = drain => {}

            _ = force_cleanup.cancelled() => {}

            // Sad path: deadline is exceeded, the cleanup phase forcefully begins.
            result = receiver.wait_for(|state| {
                state.result == Some(ShutdownResult::Timeout)
            }) => {
                result.expect("shutdown state channel closed during draining");
        }

          }

        Self::set_phase(&state, ShutdownPhase::Cleanup);
        // Managers own their handles and background tasks; keeping an SDK
        // handle alive must not keep its connections alive after cleanup.
        tokio::join!(
            resources.postgres().shutdown(),
            resources.clickhouse().shutdown(),
            resources.cache().shutdown(),
            resources.objects().shutdown(),
        );

        // Flush buffered telemetry, spans and a last metrics collection
        // together. Bounded: an unreachable destination must not hold
        // shutdown for the exporter's retry budget.
        let metrics = async {
            if let Some(provider) = resources.meter_provider() {
                provider.shutdown().await;
            }
        };
        let flush = futures::future::join(resources.telemetry().shutdown(), metrics);
        if tokio::time::timeout(TELEMETRY_FLUSH, flush).await.is_err() {
            tracing::warn!("telemetry flush timed out; dropping pending spans and metrics");
        }
    }

    // Host application signals that it's cleanup is finished.
    // Encore runtime cleanup may proceed.
    pub fn mark_application_drained(&self) {
        self.application_drained.cancel();
    }
}

/// Publishes a terminal state even if the cleanup task is dropped before its first poll.
struct CleanupCompletionGuard(watch::Sender<ShutdownState>);

impl Drop for CleanupCompletionGuard {
    fn drop(&mut self) {
        // finish preserves any success, failure, or timeout already recorded.
        ShutdownController::finish(&self.0, ShutdownPhase::Completed, ShutdownResult::Failed);
    }
}

/// Cleanup continues in this task after the deadline or cancellation of a caller.
/// It starts once `held` is ready, and its deadline, `total`, with it.
fn spawn_cleanup<H, F, Fut>(total: Duration, held: H, cleanup: F) -> watch::Receiver<ShutdownState>
where
    H: std::future::Future<Output = ()> + Send + 'static,
    F: FnOnce(watch::Sender<ShutdownState>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (sender, receiver) = watch::channel(ShutdownState::default());
    // Construct outside the future so cancellation before its first poll is covered.
    let completion_guard = CleanupCompletionGuard(sender);
    tokio::spawn(async move {
        held.await;
        let deadline = tokio::time::Instant::now() + total;
        let sender = &completion_guard.0;
        let progress = sender.clone();

        // Catch panics so they can be logged; the guard also covers task cancellation.
        let cleanup = AssertUnwindSafe(async move { cleanup(progress).await }).catch_unwind();
        tokio::pin!(cleanup);

        let completion = tokio::select! {
            biased;

            // This branch times out when deadline is exceeded
            _ = tokio::time::sleep_until(deadline) => {
                tracing::warn!("graceful shutdown deadline exceeded; cleanup continues");
                ShutdownController::mark_timeout(sender);
                // Continue cleanup and phase updates after reporting the timeout.
                cleanup.await
            }

            // This branch runs cleanup no matter if deadline is exceeded
            // Happy path: this finishes before the deadline arm above
            // Sad path: this finishes after the deadline arm above
            result = &mut cleanup => result,
        };

        let (phase, result) = match completion {
            Ok(()) => (ShutdownPhase::Completed, ShutdownResult::Success),
            Err(_) => {
                tracing::error!("shutdown cleanup panicked");
                (ShutdownPhase::Completed, ShutdownResult::Failed)
            }
        };
        ShutdownController::finish(sender, phase, result);
    });
    receiver
}

/// Default total shutdown time.
const DEFAULT_TOTAL: Duration = Duration::from_secs(5);

/// How long cleanup waits for buffered telemetry, after the deadline too.
const TELEMETRY_FLUSH: Duration = Duration::from_secs(5);

/// How long after cleanup's last bound, the telemetry flush, the host has to
/// exit (writing its queued log lines) before the process is forced out.
const FORCE_EXIT_GRACE: Duration = Duration::from_secs(2);

/// Configuration for graceful shutdown timings.
#[derive(Debug, Clone)]
pub struct ShutdownConfig {
    /// Total time allowed for the entire shutdown process.
    pub total: Duration,

    /// How long to keep accepting requests after the shutdown signal,
    /// giving load balancers time to observe the 503 healthz and stop routing.
    /// Controlled by the `ENCORE_K8S_GRACE_TERMINATION_SECONDS` env var.
    pub keep_accepting: Duration,
}

impl ShutdownConfig {
    pub fn from_proto(gs: Option<runtimepb::GracefulShutdown>) -> Self {
        let gs = match gs {
            Some(gs) => gs,
            None => return Self::default(),
        };

        let total = gs
            .total
            .and_then(|d| Duration::try_from(d).ok())
            .unwrap_or(DEFAULT_TOTAL);

        // Note: the proto also defines `shutdown_hooks` and `handlers` for cancelling
        // user-defined shutdown hooks and in-flight handler contexts respectively.
        // The Rust runtime doesn't support these yet — JS handlers don't receive a
        // cancellation token/AbortSignal, so there's no way to cooperatively cancel them.
        // These fields are intentionally ignored until that mechanism exists.

        let keep_accepting = parse_k8s_grace_period(total);

        Self {
            total,
            keep_accepting,
        }
    }
}

impl Default for ShutdownConfig {
    fn default() -> Self {
        Self {
            total: DEFAULT_TOTAL,
            keep_accepting: Duration::ZERO,
        }
    }
}

/// Parses the `ENCORE_K8S_GRACE_TERMINATION_SECONDS` environment variable.
/// Returns how long to keep accepting requests after receiving a SIGTERM,
/// giving load balancers time to detect the unhealthy status.
fn parse_k8s_grace_period(total: Duration) -> Duration {
    let Ok(val) = std::env::var("ENCORE_K8S_GRACE_TERMINATION_SECONDS") else {
        return Duration::ZERO;
    };
    let Ok(secs) = val.parse::<u64>() else {
        return Duration::ZERO;
    };
    let k8s_grace = Duration::from_secs(secs);

    // The keep-accepting period is the K8s grace period minus our total
    // shutdown time, so we have enough time to drain after accepting stops.
    k8s_grace.saturating_sub(total)
}

/// Handle used by components to observe when shutdown has been initiated.
///
/// When a SIGINT/SIGTERM signal is received, the handle fires, signaling
/// components to stop accepting new work. Health checks return 503.
#[derive(Clone)]
pub struct ShutdownHandle {
    initiated: CancellationToken,
}

impl ShutdownHandle {
    /// Returns a future that completes when shutdown is initiated.
    pub async fn cancelled(&self) {
        self.initiated.cancelled().await;
    }
}

/// Runs the graceful shutdown sequence.
///
/// This function:
/// 1. Waits for a shutdown signal (SIGINT/SIGTERM) in a background task
/// 2. Initiates graceful shutdown (components stop accepting new work)
/// 3. Force-exits the process if the total deadline is exceeded
///
/// The force exit is a safety net — normally `run_blocking` returns before
/// the deadline, and the process exits cleanly when the tokio runtime drops.
pub async fn run(config: ShutdownConfig) -> ShutdownHandle {
    watch(config).expect("failed to listen for shutdown signals")
}

/// [`run`], registering for the signals before it returns, so none sent
/// after it returns is missed. Call within the runtime's Tokio context.
pub fn watch(config: ShutdownConfig) -> std::io::Result<ShutdownHandle> {
    let signal = encore_os::signal::listen_shutdown_signal()?;
    let initiated = CancellationToken::new();
    let handle = ShutdownHandle {
        initiated: initiated.clone(),
    };

    tokio::spawn(async move {
        signal.await;
        tracing::info!("received shutdown signal, initiating graceful shutdown");

        // Initiate shutdown — components stop accepting new work.
        initiated.cancel();

        force_exit(&config).await;
    });

    Ok(handle)
}

/// Safety net for a host that watches the shutdown signals itself: exits the
/// process if it is still running once a shutdown begun now should long have
/// completed, as [`watch`] does after a signal. Its time starts once no
/// server that drains first holds the shutdown back, as the shutdown's
/// deadline does ([`Serving`]). Call within the runtime's Tokio context.
pub fn arm_force_exit(config: ShutdownConfig, serving: &Serving) {
    let held = serving.held();
    tokio::spawn(async move {
        held.await;
        force_exit(&config).await
    });
}

/// Force-exits the process if shutdown takes too long. The deadline includes
/// the keep_accepting grace period (K8s LB propagation) plus the total
/// drain/flush time; the telemetry flush, which may start at the deadline,
/// then completes or times out on its own.
async fn force_exit(config: &ShutdownConfig) -> ! {
    tokio::time::sleep(config.keep_accepting + config.total).await;
    tracing::warn!("graceful shutdown deadline reached, forcing exit after the telemetry flush");
    tokio::time::sleep(TELEMETRY_FLUSH + FORCE_EXIT_GRACE).await;
    tracing::error!("force shutdown grace period exceeded, exiting");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_before_first_poll_reports_failed() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let state = {
            let _entered = runtime.enter();
            spawn_cleanup(Duration::from_secs(5), async {}, |_| {
                std::future::pending::<()>()
            })
        };
        drop(runtime);
        assert_eq!(
            *state.borrow(),
            ShutdownState {
                phase: ShutdownPhase::Completed,
                result: Some(ShutdownResult::Failed),
            }
        );
    }

    #[test]
    fn cancellation_during_cleanup_reports_failed() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let state = runtime.block_on(async {
            let mut state = spawn_cleanup(Duration::from_secs(5), async {}, |state| async move {
                ShutdownController::set_phase(&state, ShutdownPhase::Cleanup);
                std::future::pending::<()>().await;
            });
            state
                .wait_for(|state| state.phase == ShutdownPhase::Cleanup)
                .await
                .unwrap();
            state
        });
        drop(runtime);
        assert_eq!(state.borrow().phase, ShutdownPhase::Completed);
        assert_eq!(state.borrow().result, Some(ShutdownResult::Failed));
    }

    #[tokio::test]
    async fn successful_cleanup_preserves_success() {
        let mut state = spawn_cleanup(Duration::from_secs(5), async {}, |_| async {});
        let completed = state
            .wait_for(|state| state.phase == ShutdownPhase::Completed)
            .await
            .unwrap();
        assert_eq!(completed.result, Some(ShutdownResult::Success));
    }

    #[test]
    fn cancellation_after_timeout_preserves_timeout() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let state = runtime.block_on(async {
            let mut state =
                spawn_cleanup(Duration::ZERO, async {}, |_| std::future::pending::<()>());
            state
                .wait_for(|state| state.result == Some(ShutdownResult::Timeout))
                .await
                .unwrap();
            state
        });
        drop(runtime);
        assert_eq!(state.borrow().phase, ShutdownPhase::Completed);
        assert_eq!(state.borrow().result, Some(ShutdownResult::Timeout));
    }

    #[tokio::test]
    async fn servers_stop_when_told_and_drain_before_cleanup() {
        let serving = Serving::default();
        let (done_tx, mut done) = tokio::sync::oneshot::channel();
        let stopping = serving.stopping();
        serving.spawn(&tokio::runtime::Handle::current(), async move {
            stopping.cancelled().await;
            // Finishing the requests it took.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = done_tx.send(());
        });
        // Not drained while serving.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), serving.drained())
                .await
                .is_err()
        );
        serving.stop();
        serving.drained().await;
        assert!(done.try_recv().is_ok());
    }

    #[tokio::test]
    async fn no_servers_drain_at_once() {
        let serving = Serving::default();
        serving.stop();
        serving.drained().await;
    }

    /// A runtime with nothing configured but its shutdown's deadline,
    /// `total`.
    fn runtime(total: Duration) -> crate::Runtime {
        crate::Runtime::builder()
            .with_runtime_config(runtimepb::RuntimeConfig {
                deployment: Some(runtimepb::Deployment {
                    graceful_shutdown: Some(runtimepb::GracefulShutdown {
                        total: Some(total.try_into().unwrap()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .build()
            .unwrap()
    }

    #[test]
    fn a_server_draining_first_holds_the_shutdown_and_its_deadline_back() {
        let total = Duration::from_secs(1);
        let rt = runtime(total);
        let resources = rt.resources();
        let controller = rt.shutdown_controller();
        let hold = resources.serving().hold();
        let stopping = resources.serving().stopping();
        rt.tokio_handle().block_on(async {
            controller.begin(false);
            // Its drain starts, and nothing is stopped while it drains, for
            // longer than the deadline.
            tokio::time::timeout(Duration::from_secs(5), hold.begun().cancelled())
                .await
                .expect("the server is told to drain");
            tokio::time::sleep(total + total / 2).await;
            assert_eq!(controller.phase(), ShutdownPhase::NotStarted);
            assert!(!stopping.is_cancelled());
            assert!(!resources.pubsub().cancel_token().is_cancelled());

            // The host's second signal ends the drain, rather than forcing
            // cleanup.
            controller.force_cleanup().unwrap();
            assert!(hold.hurried().is_cancelled());
            assert_eq!(controller.phase(), ShutdownPhase::NotStarted);

            // Released, the shutdown proceeds, its deadline from now.
            drop(hold);
            let result = tokio::time::timeout(Duration::from_secs(10), controller.completed())
                .await
                .expect("the shutdown completes")
                .unwrap();
            assert_eq!(result, ShutdownResult::Success);
            assert!(stopping.is_cancelled());
            assert!(resources.pubsub().cancel_token().is_cancelled());
        });
    }

    #[test]
    fn once_a_drain_is_ended_force_cleanup_forces_cleanup() {
        let rt = runtime(Duration::from_secs(30));
        let controller = rt.shutdown_controller();
        // Held to the end: a server that does not let go.
        let _hold = rt.resources().serving().hold();
        rt.tokio_handle().block_on(async {
            // Cooperative, and never marked drained.
            controller.begin(true);
            controller.force_cleanup().unwrap();
            assert_eq!(controller.phase(), ShutdownPhase::NotStarted);
            controller.force_cleanup().unwrap();
            let forced = tokio::time::timeout(Duration::from_secs(10), controller.completed())
                .await
                .expect("cleanup is forced");
            assert!(forced.is_ok(), "{forced:?}");
        });
    }

    #[test]
    fn without_a_server_draining_first_force_cleanup_forces_cleanup() {
        let rt = runtime(Duration::from_secs(30));
        let controller = rt.shutdown_controller();
        rt.tokio_handle().block_on(async {
            controller.begin(true);
            tokio::time::timeout(Duration::from_secs(5), controller.started())
                .await
                .expect("the shutdown starts at once")
                .unwrap();
            controller.force_cleanup().unwrap();
            let forced = tokio::time::timeout(Duration::from_secs(10), controller.completed())
                .await
                .expect("cleanup is forced");
            assert!(forced.is_ok(), "{forced:?}");
        });
    }
}
