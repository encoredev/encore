//! The local-run orchestrator.
//!
//! This module is the public face of a local run. [`start`] spawns a run and
//! returns a [`RunHandle`], which owns the output [`RunStream`] and lets callers
//! query the run's [`State`] or stop it. The state machine that actually drives
//! the run lives in [`state`]; the handle talks to it over a control channel.

mod app_port;
pub(crate) mod cors;
mod front;
mod frontend;
mod hooks;
pub(crate) mod logs;
mod migrations;
pub mod namespace;
pub(crate) mod ports;
mod proc;
pub(crate) mod resources;
pub(crate) mod runtime_config;
mod state;
mod stats;
mod strategy;
mod stub;
pub(crate) mod telemetry;
mod traceview;
pub(crate) use traceview::trace_view;

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

use crate::daemon::infra::InfraManager;
use crate::daemon::pb::RunMessage;

use state::Control;
pub use state::State;
pub(crate) use state::invalid_remapped_topic;
pub use stub::serve_stub;

/// Unlike a gateway, the app port routes to every service.
pub(crate) fn app_port_warning(addr: std::net::SocketAddr) -> Option<String> {
    encore_lib::settings::listen::is_externally_reachable(addr).then(|| {
        format!(
            "warning: the app port on {addr} is reachable from your network — \
             it serves every service, and local runs require no authentication"
        )
    })
}

/// A run's output stream. `Sync` so that a [`RunHandle`] (which owns one) can
/// be borrowed across awaits inside a handler's `Send` future.
pub type RunStream = Pin<Box<dyn Stream<Item = Result<RunMessage, Status>> + Send + Sync>>;

/// A handle to a running local run.
///
/// It bundles the output [`RunStream`] with a [`RunControl`] for driving the
/// run. The convenience control methods delegate to the [`RunControl`]; a caller
/// that needs to own the control channel separately from the output can
/// [`split`](Self::split) the two apart.
pub struct RunHandle {
    stream: RunStream,
    control: RunControl,
}

impl RunHandle {
    /// Parses the application, updating the run's stored metadata. Returns once
    /// the parse completes. It is a no-op if the run has already ended.
    pub async fn parse(&self) {
        self.control.parse().await;
    }

    /// Returns the current phase of the run, or `None` if it has already ended.
    pub async fn state(&self) -> Option<State> {
        self.control.state().await
    }

    /// Requests that the run stop, returning once it has been torn down. It is a
    /// no-op if the run has already ended.
    pub async fn stop(&self) {
        self.control.stop().await;
    }

    /// Consumes the handle, yielding the underlying output stream and dropping
    /// the control channel. Use this when only the streamed output is needed.
    /// Dropping the control channel stops the run, so the stream just drains the
    /// remaining output and ends.
    pub fn into_stream(self) -> RunStream {
        self.stream
    }

    /// Splits the handle into its output stream and a [`RunControl`].
    ///
    /// This lets a driver own the control channel on its own task — sending it
    /// messages — while forwarding output elsewhere. The control half is
    /// `Send + Sync`, unlike the whole handle (the boxed stream is not `Sync`).
    /// The run stays alive until the returned [`RunControl`] is dropped.
    pub fn split(self) -> (RunStream, RunControl) {
        (self.stream, self.control)
    }
}

/// A control handle to a running local run.
///
/// It owns the channel to the driver task and drives the run by sending it
/// messages, awaiting each reply. Dropping it closes the channel, which the
/// driver treats as a stop. The control methods are no-ops once the run has
/// ended (the channel is closed).
pub struct RunControl {
    ctrl: mpsc::Sender<Control>,
    kept_up: KeptUp,
}

/// What each attached client keeps up, by client id, as the run last worked
/// it out: on attaching, and again whenever a change adds or removes services
/// the client's service set selects.
pub type KeptUp = Arc<std::sync::Mutex<std::collections::BTreeMap<u64, Vec<String>>>>;

impl RunControl {
    /// The services client `client` keeps up, if the run knows the client.
    pub fn kept_up(&self, client: u64) -> Option<Vec<String>> {
        self.kept_up
            .lock()
            .expect("kept_up poisoned")
            .get(&client)
            .cloned()
    }

    /// Takes the application's parse and serves it: [`open`](Self::open),
    /// then [`serve`](Self::serve).
    pub async fn parse(&self) {
        self.request(Control::Parse).await;
    }

    /// Opens the application: follows its checkout's parse and takes the
    /// revision it is at, and serves nothing yet. An app with errors stays
    /// open with them.
    pub async fn open(&self) {
        self.request(Control::Open).await;
    }

    /// Serves the application: enters its namespace, and brings up its
    /// proxies, listeners and emulators. A no-op once serving. Returns
    /// whether it serves: while the app, caught up with its source, does not
    /// parse, a run that watches it serves once an edit fixes it, and one
    /// that doesn't ends.
    pub async fn serve(&self) -> bool {
        let (tx, rx) = oneshot::channel();
        if self.ctrl.send(Control::Serve(tx)).await.is_err() {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Returns the current phase of the run, or `None` if it has already ended.
    pub async fn state(&self) -> Option<State> {
        let (tx, rx) = oneshot::channel();
        self.ctrl.send(Control::State(tx)).await.ok()?;
        rx.await.ok()
    }

    /// Hold all command slots so a test can cancel a caller before its
    /// command has reached the driver, without racing the driver.
    #[cfg(test)]
    pub(crate) async fn hold_commands(&self) -> impl Drop + '_ {
        self.ctrl
            .reserve_many(self.ctrl.max_capacity())
            .await
            .unwrap()
    }

    /// Requests that the run stop, returning once it has been torn down.
    pub async fn stop(&self) {
        self.request(Control::Stop).await;
    }

    /// Stops the run, which first tells its clients `why`. Returns once the
    /// run has been torn down.
    pub async fn stop_because(&self, why: String) {
        self.request(|reply| Control::StopBecause(why, reply)).await;
    }

    /// Passes on something the attached client asked of the run. Returns once
    /// the run has taken it, not once it is done: what comes of it arrives on
    /// the output stream. A no-op if the run has already ended.
    pub async fn command(&self, command: crate::daemon::pb::RunCommand) {
        let _ = self.ctrl.send(Control::Command(command)).await;
    }

    /// Attaches a client to the run, returning once what it asked to have kept
    /// up is on its way. `None` if the run has already ended.
    pub async fn attach(&self, attach: Attach) -> Option<Attached> {
        let (tx, rx) = oneshot::channel();
        self.ctrl.send(Control::Attach(attach, tx)).await.ok()?;
        rx.await.ok()
    }

    /// Detaches a client: what only it kept up is stopped. Returns once the
    /// run has been told, not once anything has stopped.
    pub async fn detach(&self, client: u64) {
        let _ = self.ctrl.send(Control::Detach(client)).await;
    }

    /// Stops every service and frontend and starts what the attached clients
    /// keep up again, in `env`, redacting Sensitive Values as `redact` says
    /// (none keeps the run's setting). Returns once the restarts are on
    /// their way.
    pub async fn reset(
        &self,
        env: Option<Arc<std::collections::BTreeMap<String, String>>>,
        redact: Option<bool>,
    ) {
        self.request(|reply| Control::Reset(env, redact, reply))
            .await;
    }

    /// Replaces stale services with a build of the source as it is now (every
    /// stale one if `services` is empty). Returns once the new builds are on
    /// their way, with how to hear what comes of them. `None` if the run has
    /// ended.
    pub async fn rebuild(&self, services: Vec<String>) -> Option<Rebuilding> {
        // Include edits made just before this request, even if the watcher has not delivered them.
        self.sync().await;
        let (tx, rx) = oneshot::channel();
        self.ctrl.send(Control::Rebuild(services, tx)).await.ok()?;
        rx.await.ok()
    }

    /// Has the parse take in whatever changed before this was asked — while
    /// no client was attached, or a moment ago and not yet reported by the
    /// file watcher — returning once the run has taken that: its metadata
    /// current, and what is stale known.
    ///
    /// What the run reported in taking it is in its output, and in the state
    /// read from that a moment later: returned is the [`fence`] the run put
    /// in its output after it, which says when the reader has it all (0 if
    /// the run has ended).
    pub async fn sync(&self) -> u64 {
        let (tx, rx) = oneshot::channel();
        if self.ctrl.send(Control::Sync(tx)).await.is_err() {
            return 0;
        }
        rx.await.unwrap_or(0)
    }

    /// The app's metadata as last parsed, or `None` before the first parse (or
    /// once the run has ended).
    pub async fn meta(&self) -> Option<encore_parser::AppProto> {
        let (tx, rx) = oneshot::channel();
        self.ctrl.send(Control::Meta(tx)).await.ok()?;
        rx.await.ok().flatten()
    }

    /// Why the source doesn't parse as it is now, rendered without color, or
    /// `None` if it does (or the run has ended). While it doesn't, [`meta`]
    /// is of the last version that did.
    ///
    /// [`meta`]: Self::meta
    pub async fn parse_error(&self) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        self.ctrl.send(Control::ParseError(tx)).await.ok()?;
        rx.await.ok().flatten()
    }

    /// What the app's policies made of the latest parse: what `encore run`
    /// reported last. Empty before the first parse, when the app has no
    /// policies or they all hold, or once the run has ended.
    pub async fn policy_report(&self) -> crate::daemon::pb::RunPolicyReport {
        let (tx, rx) = oneshot::channel();
        if self.ctrl.send(Control::PolicyReport(tx)).await.is_err() {
            return Default::default();
        }
        rx.await.unwrap_or_default()
    }

    /// What the run's infrastructure units published, or `None` once the run
    /// has ended.
    pub async fn outputs(&self) -> Option<resources::SharedOutputs> {
        let (tx, rx) = oneshot::channel();
        self.ctrl.send(Control::Outputs(tx)).await.ok()?;
        rx.await.ok()
    }

    /// Starts the database `name` as a service connecting to it would — its
    /// cluster, the database, its migrations — and returns once it is up. The
    /// run reports the start, and stops the database with the rest of
    /// Postgres when it is idle.
    pub async fn ensure_database(
        &self,
        name: &str,
    ) -> Result<(), crate::daemon::infra::postgres::proxy::DbResolveError> {
        use crate::daemon::infra::postgres::proxy::DbResolveError;
        let (tx, rx) = oneshot::channel();
        self.ctrl
            .send(Control::EnsureDatabase(name.to_string(), None, tx))
            .await
            .map_err(|_| DbResolveError::Shutdown)?;
        rx.await.map_err(|_| DbResolveError::Shutdown)?.map(|_| ())
    }

    /// Starts ClickHouse database `name` as a request to it would — the
    /// server, the database, its roles and migrations — and returns where the
    /// server is once it is up.
    pub async fn ensure_clickhouse(
        &self,
        name: &str,
    ) -> Result<
        crate::daemon::infra::clickhouse::proxy::Upstream,
        crate::daemon::infra::postgres::proxy::DbResolveError,
    > {
        use crate::daemon::infra::postgres::proxy::DbResolveError;
        let (tx, rx) = oneshot::channel();
        self.ctrl
            .send(Control::EnsureClickHouse(Some(name.to_string()), tx))
            .await
            .map_err(|_| DbResolveError::Shutdown)?;
        rx.await.map_err(|_| DbResolveError::Shutdown)?
    }

    /// Applies ClickHouse database `name`'s pending migrations, returning
    /// once it is up again.
    pub async fn migrate_clickhouse(
        &self,
        name: &str,
    ) -> Result<(), crate::daemon::infra::postgres::proxy::DbResolveError> {
        use crate::daemon::infra::postgres::proxy::DbResolveError;
        let (tx, rx) = oneshot::channel();
        self.ctrl
            .send(Control::MigrateClickHouse(name.to_string(), tx))
            .await
            .map_err(|_| DbResolveError::Shutdown)?;
        rx.await.map_err(|_| DbResolveError::Shutdown)?.map(|_| ())
    }

    /// The URL of the session's ClickHouse proxy, once it listens.
    pub async fn clickhouse_proxy(&self) -> Option<String> {
        let outputs = self.outputs().await?;

        outputs.lock().unwrap().clickhouse_proxy.clone()
    }

    /// Starts service `name` now, as a request to it would, and returns once
    /// it accepts connections, or with why it did not start. One already up
    /// is left as it is. Kept up by no client, it is stopped once idle, as
    /// what a request started is; `why` is the cause its start is reported
    /// with.
    pub async fn start_service(&self, name: &str, why: &str) -> Result<(), String> {
        let ended = || "the session has ended".to_string();
        let (tx, rx) = oneshot::channel();
        let cause = state::StartCause::Other(why.to_string());
        self.ctrl
            .send(Control::EnsureService(name.to_string(), cause, tx))
            .await
            .map_err(|_| ended())?;
        match rx.await.map_err(|_| ended())? {
            Ok(_) => Ok(()),
            Err(err) => Err(err.to_string()),
        }
    }

    /// Starts frontend `name`'s dev server now, as a connection to its origin
    /// would, and returns once it listens, or with why it did not start.
    pub async fn start_frontend(&self, name: &str) -> Result<(), String> {
        let ended = || "the session has ended".to_string();
        let (tx, rx) = oneshot::channel();
        self.ctrl
            .send(Control::EnsureFrontend(name.to_string(), None, "warm", tx))
            .await
            .map_err(|_| ended())?;
        rx.await.map_err(|_| ended())?.map(|_| ())
    }

    /// Waits until every service the run itself keeps up (the service set it
    /// was started with) is up or has failed to start, and every database one
    /// of those uses likewise, starting any that is neither: what lets a
    /// caller know the app is up rather than that its gateways are. `None` if
    /// the run has ended.
    pub async fn ready(&self) -> Option<Readiness> {
        let (tx, rx) = oneshot::channel();
        self.ctrl.send(Control::Ready(tx)).await.ok()?;
        rx.await.ok()
    }

    /// Applies database `name`'s pending migrations, returning once it is up
    /// again. The run starts it again to, and reports that like any start.
    pub async fn migrate_database(
        &self,
        name: &str,
    ) -> Result<(), crate::daemon::infra::postgres::proxy::DbResolveError> {
        use crate::daemon::infra::postgres::proxy::DbResolveError;
        let (tx, rx) = oneshot::channel();
        self.ctrl
            .send(Control::MigrateDatabase(name.to_string(), tx))
            .await
            .map_err(|_| DbResolveError::Shutdown)?;
        rx.await.map_err(|_| DbResolveError::Shutdown)?.map(|_| ())
    }

    /// Tells the run its databases' migrations were moved from outside it, so
    /// that it reads again which are pending.
    pub async fn migrations_moved(&self) {
        let _ = self.ctrl.send(Control::CheckMigrations).await;
    }

    /// Whether the run has ended.
    pub fn is_closed(&self) -> bool {
        self.ctrl.is_closed()
    }

    /// Signals the run to stop without waiting for teardown to finish. Returns
    /// as soon as the message is sent, so the caller can keep relaying output
    /// (including the final `==> stopped` and exit code) as the run shuts down.
    /// A no-op if the run has already ended.
    pub async fn request_stop(&self) {
        let (tx, _rx) = oneshot::channel();
        let _ = self.ctrl.send(Control::Stop(tx)).await;
    }

    /// Sends a request that carries a unit reply channel and waits for the driver
    /// to handle it. A no-op if the run has already ended.
    async fn request(&self, make: impl FnOnce(oneshot::Sender<()>) -> Control) {
        let (tx, rx) = oneshot::channel();
        if self.ctrl.send(make(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }
}

/// A client attaching to a run, and what it keeps up while it stays.
pub struct Attach {
    /// The client's id, unique among the run's clients. [`RunControl::detach`]
    /// takes it back.
    pub client: u64,
    /// The services to start now and keep up. `None` keeps none up.
    pub service_set: Option<encore_lib::svcset::Expr>,
    /// Whether to keep the frontends up. Nothing routes to a frontend on
    /// demand — a browser hits its origin directly — so they are up only for
    /// a client that says it wants them.
    pub frontends: bool,
    /// The client's environment. Used if nothing is running; see
    /// [`Attached::env_differs`] for when something is.
    pub env: Option<Arc<std::collections::BTreeMap<String, String>>>,
    /// Stop whatever is running first, so that it starts again in `env`.
    pub reset: bool,
    /// Whether to redact Sensitive Values, as deployed environments do.
    /// Applied as `env` is; `None` keeps the run's setting.
    pub redact: Option<bool>,
}

/// What attaching came to.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Attached {
    /// The services the client's service set selected.
    pub services: Vec<String>,
    /// The variables on which the client's environment differs from the one
    /// the app is running in. Non-empty only when something was already
    /// running and the client did not ask for a reset: the app keeps the
    /// environment that started it.
    pub env_differs: Vec<String>,
    /// Whether the run redacts Sensitive Values otherwise than the client
    /// asked, it being already running and the client not resetting it.
    pub redaction_differs: bool,
}

/// How what a run keeps up itself came up (see [`RunControl::ready`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Readiness {
    /// Each service of the run's service set, with why it failed to start if
    /// it did.
    pub services: Vec<(String, Result<(), String>)>,
    /// Each database one of those services uses, likewise.
    pub databases: Vec<(String, Result<(), String>)>,
    /// Each Worker of those services, as `<service>.<worker>`, likewise.
    pub workers: Vec<(String, Result<(), String>)>,
}

/// A rebuild that has been started.
pub struct Rebuilding {
    /// The services a new build was started for by this request, and the
    /// frontends a new dev server was, for the environment the app's `.env`
    /// files set. A service whose build was already on its way, or had
    /// already failed from the same source, is not among them.
    pub started: Vec<String>,
    /// Resolves once every build in flight of the services asked about, and
    /// every dev server it started, has taken over or failed, with the ones
    /// that failed — which are still serving, on the build from before.
    pub outcome: oneshot::Receiver<Vec<String>>,
}

/// Which of a checkout's runs a run is: the one clients attach to, with the
/// namespace's data, or its test session, which system tests run against.
///
/// A test session runs the app as a run does — services started on demand,
/// each as itself — in test mode: the `test` environment, test secrets and
/// configs, the namespace's test cluster for Postgres, and stores of its own
/// for everything else, which end with it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Mode {
    #[default]
    Run,
    Test,
}

impl Mode {
    pub fn is_test(self) -> bool {
        self == Mode::Test
    }

    /// The Postgres cluster of the namespace the run's databases are in.
    pub fn cluster_type(self) -> crate::daemon::infra::postgres::ClusterType {
        use crate::daemon::infra::postgres::ClusterType;
        match self {
            Mode::Run => ClusterType::Run,
            Mode::Test => ClusterType::Test,
        }
    }

    /// What the run resolves the app's configs for.
    pub fn config_target(self) -> encore_appconfig::files::Target {
        match self {
            Mode::Run => crate::daemon::config::run_target(),
            Mode::Test => crate::daemon::config::test_target(),
        }
    }

    /// Which of `bindings`, the app's `[resources.*]` remaps, the run
    /// follows: all of them, or none in a test session, whose databases and
    /// buckets are its own. A test then never writes to the server or bucket
    /// a resource is remapped to, which may well be production's.
    pub fn resource_bindings(
        self,
        bindings: encore_lib::settings::ResourceBindings,
    ) -> encore_lib::settings::ResourceBindings {
        match self {
            Mode::Run => bindings,
            Mode::Test => Default::default(),
        }
    }
}

/// Inputs for starting an application run.
pub struct StartParams {
    pub infra: InfraManager,
    pub app_root: PathBuf,
    /// Which of the checkout's runs this is.
    pub mode: Mode,
    pub dashboard: Option<crate::daemon::dash::Dashboard>,
    pub service_set: Option<encore_lib::svcset::Expr>,
    pub color: bool,
    pub watch: bool,
    pub listen_plan: encore_lib::settings::listen::ListenPlan,
    pub resource_bindings: Arc<encore_lib::settings::ResourceBindings>,
    /// Head sampling, from `[run.telemetry.sampling]`.
    pub sampling: telemetry::RunSampling,
    pub frontend_ports: Arc<dyn ports::FrontendPortStore>,
    pub env: Option<Arc<std::collections::BTreeMap<String, String>>>,
    pub secrets: Arc<crate::daemon::secrets::SecretManager>,
    /// Whether the run itself keeps the frontends up for as long as it lasts.
    pub frontends: bool,
    /// How long a service nothing has needed, and no client keeps up, is left
    /// running before it is stopped. `None` never stops one.
    pub idle: Option<std::time::Duration>,
    /// The checkout's parse, which the run follows (workspace ADR 0010): the
    /// registry's, shared with every other run and read of the checkout.
    /// `None` starts one of the run's own as it opens, watching the source
    /// if `watch` says so.
    pub parse: Option<Arc<crate::daemon::parser::Parse>>,
    /// The app port, bound already at `listen_plan`'s address: the session's
    /// own, which it chose when it opened (workspace ADR 0009). `None` binds
    /// `listen_plan`'s address as the run starts.
    pub app_port: Option<std::net::TcpListener>,
}

/// Starts a new run and returns a handle to it. The handle exposes the run's
/// output stream and lets callers query its state or stop it. `app_root` is the
/// application directory parsed by [`RunHandle::parse`].
///
/// The run's reverse proxy starts immediately, listening on the plan's base
/// address, where it doubles as the user-facing app port; if it cannot be
/// started the run fails (see [`state`]).
///
/// `service_set`, when set, is a parsed svcset expression whose matching
/// services are started eagerly once the application has been parsed, and
/// `frontends` says whether the frontends are too. Both are what the run keeps
/// up *itself*, for as long as it lasts — right for a throwaway run with one
/// owner (`encore check`). A run opened for clients to attach to passes
/// neither: each client says what it wants to keep up
/// ([`RunControl::attach`]), and it is stopped when the last client wanting
/// it detaches.
///
/// `color` selects ANSI-colored diagnostic output (set by the client from its
/// own terminal, since the daemon renders the diagnostics).
///
/// `watch`, when set, makes the run watch its source tree. A change is
/// re-parsed and the running services it affects are marked stale; nothing is
/// rebuilt until a client asks ([`RunControl::rebuild`]), and with no client
/// attached the change is only noted until one is.
///
/// `listen_plan` says where the app port binds, folded from the app's
/// `run.listen` config and the `--listen` / `--port` flags (see
/// [`encore_lib::settings::listen`]), unless `app_port` is that listener
/// already; the frontends' fallback ports are on its interface, above its
/// port — or where the OS puts them, for a port the OS picked. A wildcard
/// interface exposes the app beyond this machine; URLs given to clients use
/// the loopback substitution.
///
/// `resource_bindings` re-maps individual infrastructure resources to external
/// providers (from the app's `[resources.*]` config); resources not listed keep
/// using the local emulators.
///
/// `frontend_ports` resolves the app's frontends to their stable local ports
/// (see [`ports`]); pass [`ports::NoopFrontendPorts`] when the daemon has no
/// management database.
///
/// `env` is the environment every process the run starts begins from — the
/// requesting CLI's, not the daemon's, which is whatever shell started the
/// daemon and may be arbitrarily stale. `None` inherits the daemon's.
///
/// `dashboard`, when set, is the dev dashboard: the run registers itself with
/// it so it appears there. It is `None` only in tests.
///
/// `secrets` supplies the values Encore Cloud shares for local use, which
/// `secrets.user.toml` then overrides. The run fetches them before starting
/// any service and reports whatever the developer should know about them on its
/// own stream — see [`crate::daemon::secrets`].
pub fn start(params: StartParams) -> RunHandle {
    let kept_up = KeptUp::default();
    let (out_rx, ctrl) = state::spawn(params, kept_up.clone());
    RunHandle {
        stream: Box::pin(ReceiverStream::new(out_rx)),
        control: RunControl { ctrl, kept_up },
    }
}

/// Like [`start`], but hands back the run's output as the channel it is rather
/// than as a stream — for a reader that takes what has arrived in batches, as
/// the app's hub does (see [`crate::daemon::workspace`]).
pub fn start_channel(
    params: StartParams,
) -> (mpsc::Receiver<Result<RunMessage, Status>>, RunControl) {
    let kept_up = KeptUp::default();
    let (out_rx, ctrl) = state::spawn(params, kept_up.clone());
    (out_rx, RunControl { ctrl, kept_up })
}

/// A message of a run's output that reports nothing: it marks how far the
/// output had got, so that its reader can say when it has read that far (see
/// [`RunControl::sync`]). It is known by having no message in it, which a
/// reader that renders the output skips as it does one it doesn't know.
pub(crate) fn fence() -> RunMessage {
    RunMessage {
        msg: None,
        ts_unix_ms: proc::unix_ms(std::time::SystemTime::now()),
    }
}

/// Whether `msg` is a [`fence`].
pub fn is_fence(msg: &RunMessage) -> bool {
    msg.msg.is_none()
}

/// Like [`start`], but with a stand-in proxy so tests don't bind a real server.
#[cfg(test)]
fn start_for_test(infra: InfraManager, app_root: PathBuf) -> RunHandle {
    let (out_rx, ctrl) = state::spawn_for_test(infra, app_root);
    RunHandle {
        stream: Box::pin(ReceiverStream::new(out_rx)),
        control: RunControl {
            ctrl,
            kept_up: KeptUp::default(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::infra::postgres::ExternalDriver;
    use crate::daemon::pb::run_message::Msg;
    use std::sync::Arc;
    use tokio_stream::StreamExt;

    #[tokio::test]
    async fn stopping_the_run_exits_zero() {
        // ExternalDriver needs no Docker.
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let mut handle = start_for_test(infra, PathBuf::new());

        handle.stop().await;

        let mut output = String::new();
        let mut exit_code = None;
        while let Some(item) = handle.stream.next().await {
            match item.expect("stream item ok").msg {
                Some(Msg::Output(out)) => {
                    output.push_str(&String::from_utf8_lossy(&out.stdout));
                    output.push_str(&String::from_utf8_lossy(&out.stderr));
                }
                Some(Msg::Exit(exit)) => exit_code = Some(exit.code),
                _ => {}
            }
        }

        assert_eq!(exit_code, Some(0));

        // The run stops on request. Never asked to serve, it never said it
        // was running.
        assert!(output.contains("==> stopped"), "not stopped:\n{output}");
        assert!(!output.contains("==> running"), "never served:\n{output}");
    }

    #[tokio::test]
    async fn parses_the_application_on_request() {
        // Write a tiny app with one resource for the parser to discover.
        let dir = std::env::temp_dir().join(format!("encore_run_parse_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("topic.ts"),
            "import { Topic } from \"@encore.dev/sdk/pubsub\";\n\
             export const orders = new Topic(\"orders\", {});\n",
        )
        .unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let mut handle = start_for_test(infra, dir.clone());

        handle.parse().await;
        handle.stop().await;

        let mut output = String::new();
        while let Some(item) = handle.stream.next().await {
            if let Some(Msg::Output(out)) = item.expect("stream item ok").msg {
                output.push_str(&String::from_utf8_lossy(&out.stdout));
            }
        }

        // The parser finds the single topic; services aren't discovered yet.
        assert!(
            output.contains("parsed application: 0 service(s), 1 resource(s)"),
            "missing parse summary:\n{output}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn split_control_drives_parse_and_keeps_the_run_alive() {
        // Write a tiny app with one resource for the parser to discover.
        let dir = std::env::temp_dir().join(format!("encore_run_split_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("topic.ts"),
            "import { Topic } from \"@encore.dev/sdk/pubsub\";\n\
             export const orders = new Topic(\"orders\", {});\n",
        )
        .unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        // Split as the daemon does: own the control channel, drive via it.
        let (mut stream, control) = start_for_test(infra, dir.clone()).split();

        // Parsing via the control handle keeps the run alive — the old wiring
        // (dropping the control channel) stopped it before parsing.
        control.parse().await;

        let mut output = String::new();
        while let Some(item) = stream.next().await {
            if let Some(Msg::Output(out)) = item.expect("stream item ok").msg {
                output.push_str(&String::from_utf8_lossy(&out.stdout));
            }
            assert!(
                !output.contains("==> stopped"),
                "run stopped before it was told to:\n{output}"
            );
            if output.contains("parsed application") {
                break;
            }
        }
        assert!(
            output.contains("parsed application: 0 service(s), 1 resource(s)"),
            "missing parse summary:\n{output}"
        );

        // Stopping via the control handle ends the run; the stream then drains
        // the stop notice and closes.
        control.stop().await;
        let mut tail = String::new();
        while let Some(item) = stream.next().await {
            if let Some(Msg::Output(out)) = item.expect("stream item ok").msg {
                tail.push_str(&String::from_utf8_lossy(&out.stdout));
            }
        }
        assert!(tail.contains("==> stopped"), "missing stop notice:\n{tail}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dropping_the_handle_stops_the_run() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let handle = start_for_test(infra, PathBuf::new());

        // Drop the control channel (keeping only the output stream); the run
        // should treat that as a stop, tear down, and exit cleanly.
        let mut stream = handle.into_stream();

        let mut output = String::new();
        let mut exit_code = None;
        while let Some(item) = stream.next().await {
            match item.expect("stream item ok").msg {
                Some(Msg::Output(out)) => {
                    output.push_str(&String::from_utf8_lossy(&out.stdout));
                }
                Some(Msg::Exit(exit)) => exit_code = Some(exit.code),
                _ => {}
            }
        }

        assert_eq!(exit_code, Some(0));
        assert!(
            output.contains("==> stopped"),
            "missing stop marker:\n{output}"
        );
    }

    #[tokio::test]
    async fn handle_reports_state_and_stops_the_run() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let mut handle = start_for_test(infra, PathBuf::new());

        // The run is active, so a state query reports `Running`.
        assert_eq!(handle.state().await, Some(State::Running));

        // Stopping returns once the run has been torn down.
        handle.stop().await;

        // The output stream reports the stop and ends with an exit message.
        let mut output = String::new();
        let mut saw_exit = false;
        while let Some(item) = handle.stream.next().await {
            match item.expect("stream item ok").msg {
                Some(Msg::Output(out)) => {
                    output.push_str(&String::from_utf8_lossy(&out.stdout));
                }
                Some(Msg::Exit(_)) => saw_exit = true,
                _ => {}
            }
        }
        assert!(saw_exit, "expected an exit message after stopping");
        assert!(
            output.contains("==> stopped"),
            "missing stop marker:\n{output}"
        );

        // Once the run has ended the control channel is closed, so state
        // queries report `None`.
        assert_eq!(handle.state().await, None);
    }
}
