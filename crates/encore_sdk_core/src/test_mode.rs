//! `encore test` / `encore exec` orchestration (client side).
//!
//! When `ENCORE_TEST` is set, [`bootstrap`] connects to the daemon over the
//! `TestOrchestration` unix-socket stream, sends a `TestInit`, and awaits the
//! daemon's `Initialized` reply (a base `RuntimeConfig` with no
//! infrastructure). When `ENCORE_EXEC` is set, [`exec_bootstrap`] does the same
//! over the `ExecOrchestration` stream — against the checkout's run (`encore
//! run`'s session), whose services and resources the command uses, instead of
//! per-test instances. The returned
//! [`OrchestrationSession`] keeps the stream open for the lifetime of the
//! process; ending it (dropping the session) tells the daemon to release
//! everything it provisioned for this stream.
//!
//! Infrastructure is provisioned lazily: a [`SessionResolver`] (implementing
//! [`ResourceResolver`]) is handed to the postgres/objects/pubsub/cache managers,
//! which call it on a miss to provision a resource and learn how to reach it.
//! The two streams share the resource messages (`CreateInstanceRequest`,
//! `ReleaseInstanceRequest`, `InstanceReady`), so the session machinery is
//! RPC-agnostic; only the stream envelopes differ.
//!
//! ## Sync → async bridge
//! The managers (and the FFI) call the resolver synchronously, but the stream is
//! async. The session owns a dedicated Tokio runtime running a *pump* task that
//! forwards outbound requests into the gRPC request stream and routes responses
//! back. A synchronous `create_instance` registers a one-shot reply channel,
//! sends the request, and blocks the calling thread on a `std::sync::mpsc`
//! receiver until the pump delivers the matching `InstanceReady`. This avoids
//! needing a Tokio context on the calling thread.

#![cfg(feature = "test-orchestration")]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, anyhow};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::transport::{Channel, Endpoint};

use encore_os::ipc::UnixStream;

use crate::daemon_pb::daemon_client::DaemonClient;
use crate::daemon_pb::{
    AcquireFixtureRequest, CreateInstanceRequest, ExecInit, ExecOrchestrationRequest,
    ExecOrchestrationResponse, FailFixtureRequest, ReleaseInstanceRequest, SaveFixtureRequest,
    TestInit, TestOrchestrationRequest, TestOrchestrationResponse, exec_orchestration_request,
    exec_orchestration_response, test_orchestration_request, test_orchestration_response,
};
use crate::encore::parser::meta::v2::PubSubFilter;
use crate::encore::runtime::v1 as runtimepb;
use crate::resolver::{FixtureAcquired, ResourceKind, ResourceResolver};

/// What `ENCORE_TEST` asks of the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestModeEnv {
    /// Unset or blank: test mode if the SDK finds it is under a test runner.
    Unset,
    /// `0`, `false` or `off`: no test mode, whatever runs the process.
    Off,
    /// `1`, `true` or `on`: test mode, in the app the process runs in. For a
    /// test runner its SDK does not recognize.
    Discover,
    /// Test mode in this app: `encore test` names it.
    App(String),
}

/// Reads `ENCORE_TEST`.
pub fn test_mode_env() -> TestModeEnv {
    TestModeEnv::parse(&std::env::var("ENCORE_TEST").unwrap_or_default())
}

impl TestModeEnv {
    fn parse(value: &str) -> Self {
        match value.trim() {
            "" => TestModeEnv::Unset,
            "0" | "false" | "off" => TestModeEnv::Off,
            "1" | "true" | "on" => TestModeEnv::Discover,
            _ => TestModeEnv::App(value.to_string()),
        }
    }
}

/// Returns the `ENCORE_TEST` app reference, or `None` if `ENCORE_TEST` names
/// no app.
pub fn test_mode_app_ref() -> Option<String> {
    match test_mode_env() {
        TestModeEnv::App(app_ref) => Some(app_ref),
        _ => None,
    }
}

/// Returns the `ENCORE_EXEC` app reference, or `None` if unset/blank.
pub fn exec_mode_app_ref() -> Option<String> {
    match std::env::var("ENCORE_EXEC") {
        Ok(v) if !v.is_empty() => Some(v),
        _ => None,
    }
}

/// Whether `encore test` or `encore exec` was asked to `--redact`: the
/// `ENCORE_REDACT` env var is set, not empty or `0`.
fn redact_mode() -> bool {
    std::env::var("ENCORE_REDACT").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// The daemon's unix socket, mirroring the CLI's `daemon::default_socket_path`
/// and the `encore_lib::paths::cache_dir` it is in, which this crate, built
/// into apps, doesn't depend on: `$ENCORE_HOME/cache` when `ENCORE_HOME` is
/// set and not empty, and otherwise `encore` in the user's cache directory,
/// or where [`encore_os::ipc::socket_path`] moves a path too long for a socket.
fn default_socket_path() -> std::io::Result<PathBuf> {
    let cache = match std::env::var_os("ENCORE_HOME").filter(|home| !home.is_empty()) {
        Some(home) => PathBuf::from(home).join("cache"),
        None => dirs::cache_dir()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "could not determine user cache dir",
                )
            })?
            .join("encore"),
    };
    encore_os::ipc::socket_path(cache.join("encore.sock"))
}

/// Reply channel for a pending `create_instance`, keyed by (kind, name, instance).
type Pending = Arc<
    Mutex<
        HashMap<
            (i32, String, String),
            std::sync::mpsc::Sender<anyhow::Result<runtimepb::RuntimeConfig>>,
        >,
    >,
>;

/// Reply channel for a pending fixture request (acquire or save), keyed by the
/// fixture's name: the fixture is ready (`Ok`) — or, for an acquire, the caller
/// is to build it — or it failed.
type PendingFixtures =
    Arc<Mutex<HashMap<String, std::sync::mpsc::Sender<anyhow::Result<FixtureAcquired>>>>>;

/// Reply channel for a pending [`SystemLink::ask`], by the request's id.
type PendingSystem = Arc<
    Mutex<
        HashMap<
            u64,
            std::sync::mpsc::Sender<anyhow::Result<crate::daemon_pb::system_response::Resp>>,
        >,
    >,
>;

/// A system test process's line to the test session it runs against: what
/// it tells the session, and what it asks of it. Cheap to clone.
#[derive(Clone)]
pub(crate) struct SystemLink {
    outbound: tokio::sync::mpsc::UnboundedSender<OutboundMsg>,
    pending: PendingSystem,
    /// Numbers the requests that are asked; 0 is one that is told.
    next: Arc<std::sync::atomic::AtomicU64>,
}

impl SystemLink {
    /// Tells the session `req`: no answer comes.
    pub(crate) fn tell(&self, req: crate::daemon_pb::system_request::Req) {
        let _ = self
            .outbound
            .send(OutboundMsg::System(crate::daemon_pb::SystemRequest {
                id: 0,
                req: Some(req),
            }));
    }

    /// Asks the session `req` and blocks until it answers, or `timeout` has
    /// passed.
    pub(crate) fn ask(
        &self,
        req: crate::daemon_pb::system_request::Req,
        timeout: std::time::Duration,
    ) -> anyhow::Result<crate::daemon_pb::system_response::Resp> {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let sent = self
            .outbound
            .send(OutboundMsg::System(crate::daemon_pb::SystemRequest {
                id,
                req: Some(req),
            }));
        if sent.is_err() {
            self.pending.lock().unwrap().remove(&id);
            anyhow::bail!("the connection to the test session is closed");
        }
        match rx.recv_timeout(timeout) {
            Ok(answer) => answer,
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                anyhow::bail!("the test session did not answer in {timeout:?}")
            }
        }
    }
}

/// The session's end of a [`SystemLink`] in a test: what the process told and
/// asked it, and the answers it gives.
#[cfg(test)]
pub(crate) struct FakeSession {
    outbound: tokio::sync::mpsc::UnboundedReceiver<OutboundMsg>,
    pending: PendingSystem,
}

#[cfg(test)]
impl FakeSession {
    /// A link to a session that is this test's to play.
    pub(crate) fn link() -> (SystemLink, FakeSession) {
        let (outbound, rx) = tokio::sync::mpsc::unbounded_channel();
        let pending = PendingSystem::default();
        let link = SystemLink {
            outbound,
            pending: pending.clone(),
            next: Arc::default(),
        };
        (
            link,
            FakeSession {
                outbound: rx,
                pending,
            },
        )
    }

    /// What the process has sent since last asked, in order.
    pub(crate) fn sent(&mut self) -> Vec<crate::daemon_pb::SystemRequest> {
        let mut sent = Vec::new();
        while let Ok(msg) = self.outbound.try_recv() {
            if let OutboundMsg::System(request) = msg {
                sent.push(request);
            }
        }
        sent
    }

    /// Answers the request `id`.
    pub(crate) fn answer(&self, id: u64, resp: crate::daemon_pb::system_response::Resp) {
        if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
            let _ = tx.send(Ok(resp));
        }
    }
}

/// An outbound request, in the RPC-agnostic shape shared by both streams; the
/// pump wraps it into the stream's envelope type.
enum OutboundMsg {
    Init {
        app_ref: String,
        working_dir: String,
        pid: i32,
        redact: bool,
        /// The process's environment: on the test stream only.
        environ: Vec<String>,
        /// The service the process is, when it is one of a test session:
        /// on the test stream only.
        service: String,
    },
    /// On a system test's stream only.
    System(crate::daemon_pb::SystemRequest),
    Create(CreateInstanceRequest),
    Release(ReleaseInstanceRequest),
    /// Test mode only: the exec stream has no fixtures.
    AcquireFixture(AcquireFixtureRequest),
    SaveFixture(SaveFixtureRequest),
    FailFixture(FailFixtureRequest),
}

/// What the daemon's `Initialized` reply gives the process.
struct Initialized {
    cfg: runtimepb::RuntimeConfig,
    /// The filters of the app's subscriptions: on the test stream only.
    subscription_filters: Vec<crate::daemon_pb::SubscriptionFilter>,
    /// What to tell whoever runs the tests, or the command `encore exec`
    /// runs.
    warnings: Vec<String>,
    /// What the app's .env files set for the process: on the test stream only.
    env: Vec<(String, String)>,
    /// The test session the process runs against, when it is a system
    /// test's: on the test stream only.
    system: Option<Box<crate::daemon_pb::SystemTest>>,
}

/// An inbound response, translated out of the stream's envelope type.
enum InboundEvent {
    Initialized(Initialized),
    System(crate::daemon_pb::SystemResponse),
    InstanceReady {
        kind: i32,
        encore_name: String,
        instance_id: String,
        delta: runtimepb::RuntimeConfig,
    },
    Fixture {
        name: String,
        outcome: anyhow::Result<FixtureAcquired>,
    },
    /// A failure: of the create it names, or — naming none — of the stream,
    /// and so of everything outstanding.
    Error {
        message: String,
        instance: Option<(i32, String, String)>,
    },
}

/// A live orchestration session (test or exec): a dedicated runtime, the
/// outbound request channel, and the pump task. Dropping it ends the stream
/// (daemon-side release/teardown).
pub struct OrchestrationSession {
    // Kept alive for the session; dropped (from a non-async thread, on Runtime
    // free) to shut the pump and stream down.
    _rt: tokio::runtime::Runtime,
    outbound: tokio::sync::mpsc::UnboundedSender<OutboundMsg>,
    pending: Pending,
    /// `None` on a stream that has no fixtures (exec).
    fixtures: Option<PendingFixtures>,
    /// The filters of the app's subscriptions, as the daemon gave them.
    subscription_filters: Vec<crate::daemon_pb::SubscriptionFilter>,
    /// What the app's .env files set for the process, as the daemon gave it.
    env: Vec<(String, String)>,
    /// The test session a system test's process runs against, and its line
    /// to it. `None` for any other process.
    system: Option<(crate::daemon_pb::SystemTest, SystemLink)>,
    pump: tokio::task::JoinHandle<()>,
}

impl OrchestrationSession {
    /// A resolver bound to this session, for the infrastructure managers.
    pub fn resolver(&self) -> Arc<dyn ResourceResolver> {
        Arc::new(SessionResolver {
            outbound: self.outbound.clone(),
            pending: self.pending.clone(),
            fixtures: self.fixtures.clone(),
        })
    }

    /// What the app's .env files set for the process: the app root's, and
    /// those of the service the process runs in. Empty on the exec stream,
    /// whose command `encore exec` started with them.
    pub fn dotenv(&self) -> &[(String, String)] {
        &self.env
    }

    /// The test session the process runs against, and its line to it, when
    /// the process is a system test's.
    pub(crate) fn system(&self) -> Option<&(crate::daemon_pb::SystemTest, SystemLink)> {
        self.system.as_ref()
    }

    /// The filters of the app's subscriptions, as `(topic, subscription,
    /// filter)`: empty on the exec stream. The filter is `None` from a daemon
    /// that sends only its source.
    pub(crate) fn subscription_filters(
        &self,
    ) -> impl Iterator<Item = (&str, &str, Option<&PubSubFilter>)> {
        self.subscription_filters
            .iter()
            .map(|f| (f.topic.as_str(), f.subscription.as_str(), f.filter.as_ref()))
    }
}

impl Drop for OrchestrationSession {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

/// Connects to the daemon, opens the `TestOrchestration` stream, sends the init
/// message, and blocks until the daemon returns the base config.
///
/// An empty `app_ref` is a process its test runner started, not `encore
/// test`: the daemon finds the app it runs in, the daemon is started if it is
/// not running, and what `encore test` would have said first, such as why the
/// app's shared secrets could not be fetched, goes to the process's stderr.
pub fn bootstrap(
    app_ref: String,
) -> anyhow::Result<(runtimepb::RuntimeConfig, OrchestrationSession)> {
    bootstrap_inner(app_ref, Rpc::Test, None)
}

/// Opens the `TestOrchestration` stream of a service of the app's test
/// session: the service `service` of the app `dir` is in, which the session
/// started with its runtime config. The stream is for the instances of the
/// data of the tests the service does work for, and nothing else.
pub(crate) fn service_bootstrap(
    dir: String,
    service: String,
) -> anyhow::Result<OrchestrationSession> {
    bootstrap_inner(String::new(), Rpc::Test, Some((dir, service))).map(|(_, session)| session)
}

/// Connects to the daemon, opens the `ExecOrchestration` stream, sends the init
/// message, and blocks until the daemon returns the base config.
pub fn exec_bootstrap(
    app_ref: String,
) -> anyhow::Result<(runtimepb::RuntimeConfig, OrchestrationSession)> {
    bootstrap_inner(app_ref, Rpc::Exec, None)
}

/// Which daemon RPC a session drives.
#[derive(Clone, Copy)]
enum Rpc {
    Test,
    Exec,
}

impl Rpc {
    fn name(self) -> &'static str {
        match self {
            Rpc::Test => "test orchestration",
            Rpc::Exec => "exec orchestration",
        }
    }
}

fn bootstrap_inner(
    app_ref: String,
    rpc: Rpc,
    service: Option<(String, String)>,
) -> anyhow::Result<(runtimepb::RuntimeConfig, OrchestrationSession)> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .context("build orchestration runtime")?;
    let socket = default_socket_path().context("resolve daemon socket path")?;
    // `encore test` has made sure of the daemon; a test runner has not. A
    // service of a test session was started by the daemon.
    let discover = matches!(rpc, Rpc::Test) && app_ref.is_empty() && service.is_none();
    let (working_dir, service) = match service {
        Some((dir, service)) => (dir, service),
        None => (
            std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            String::new(),
        ),
    };
    if discover {
        rt.block_on(ensure_daemon(&socket))?;
    }

    let (outbound, outbound_rx) = tokio::sync::mpsc::unbounded_channel::<OutboundMsg>();
    let pending: Pending = Arc::default();
    let fixtures: PendingFixtures = Arc::default();
    // Fixtures are a test-mode feature: the exec stream targets the app's
    // primary infrastructure, which nothing forks.
    let fixtures_enabled = matches!(rpc, Rpc::Test);
    let system: PendingSystem = Arc::default();

    // The init message must be first on the stream.
    outbound
        .send(OutboundMsg::Init {
            app_ref,
            working_dir,
            pid: std::process::id() as i32,
            redact: redact_mode(),
            // A service's environment is the session's own to know.
            environ: match service.is_empty() {
                true => std::env::vars().map(|(k, v)| format!("{k}={v}")).collect(),
                false => Vec::new(),
            },
            service,
        })
        .map_err(|_| anyhow!("orchestration channel closed"))?;

    // The pump drives the stream and signals the first Initialized back here.
    let (init_tx, init_rx) = std::sync::mpsc::channel::<anyhow::Result<Initialized>>();
    let pending_for_pump = pending.clone();
    let fixtures_for_pump = fixtures.clone();
    let system_for_pump = system.clone();

    let pump = rt.spawn(async move {
        let channel = match connect(&socket).await {
            Ok(c) => c,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        };
        let mut client = DaemonClient::new(channel);
        match rpc {
            Rpc::Test => {
                let req_stream = UnboundedReceiverStream::new(outbound_rx).map(wrap_test);
                match client.test_orchestration(req_stream).await {
                    Ok(r) => {
                        drive_responses(
                            rpc,
                            r.into_inner(),
                            unwrap_test,
                            init_tx,
                            pending_for_pump,
                            fixtures_for_pump,
                            system_for_pump,
                        )
                        .await
                    }
                    Err(e) => {
                        // The daemon's message is written for people; the status's
                        // own Display adds its code and metadata around it.
                        let _ = init_tx.send(Err(anyhow!("{}: {}", rpc.name(), e.message())));
                    }
                }
            }
            Rpc::Exec => {
                let req_stream = UnboundedReceiverStream::new(outbound_rx).map(wrap_exec);
                match client.exec_orchestration(req_stream).await {
                    Ok(r) => {
                        drive_responses(
                            rpc,
                            r.into_inner(),
                            unwrap_exec,
                            init_tx,
                            pending_for_pump,
                            fixtures_for_pump,
                            system_for_pump,
                        )
                        .await
                    }
                    Err(e) => {
                        // The daemon's message is written for people; the status's
                        // own Display adds its code and metadata around it.
                        let _ = init_tx.send(Err(anyhow!("{}: {}", rpc.name(), e.message())));
                    }
                }
            }
        }
    });

    let init = init_rx
        .recv()
        .context("waiting for the daemon to initialize the orchestration stream")??;
    // `encore test` has said the test stream's itself, before it started the
    // tests; `encore exec` has handed the command over by the time the
    // stream opens.
    if discover || matches!(rpc, Rpc::Exec) {
        use std::io::Write;
        let mut stderr = std::io::stderr().lock();
        for warning in &init.warnings {
            let _ = writeln!(stderr, "encore: warning: {warning}");
        }
    }

    Ok((
        init.cfg,
        OrchestrationSession {
            _rt: rt,
            pending,
            fixtures: fixtures_enabled.then_some(fixtures),
            subscription_filters: init.subscription_filters,
            env: init.env,
            system: init.system.map(|session| {
                let link = SystemLink {
                    outbound: outbound.clone(),
                    pending: system,
                    next: Arc::default(),
                };
                (*session, link)
            }),
            outbound,
            pump,
        },
    ))
}

fn wrap_test(msg: OutboundMsg) -> TestOrchestrationRequest {
    use test_orchestration_request::Msg;
    TestOrchestrationRequest {
        msg: Some(match msg {
            OutboundMsg::Init {
                app_ref,
                working_dir,
                pid,
                redact,
                environ,
                service,
            } => Msg::Init(TestInit {
                app_ref,
                working_dir,
                pid,
                redact,
                environ,
                service,
            }),
            OutboundMsg::System(req) => Msg::System(req),
            OutboundMsg::Create(req) => Msg::CreateInstance(req),
            OutboundMsg::Release(req) => Msg::ReleaseInstance(req),
            OutboundMsg::AcquireFixture(req) => Msg::AcquireFixture(req),
            OutboundMsg::SaveFixture(req) => Msg::SaveFixture(req),
            OutboundMsg::FailFixture(req) => Msg::FailFixture(req),
        }),
    }
}

fn wrap_exec(msg: OutboundMsg) -> ExecOrchestrationRequest {
    use exec_orchestration_request::Msg;
    ExecOrchestrationRequest {
        msg: match msg {
            OutboundMsg::Init {
                app_ref,
                working_dir,
                pid,
                redact,
                environ,
                service: _,
            } => Some(Msg::Init(ExecInit {
                app_ref,
                working_dir,
                pid,
                redact,
                environ,
            })),
            OutboundMsg::Create(req) => Some(Msg::CreateInstance(req)),
            OutboundMsg::Release(req) => Some(Msg::ReleaseInstance(req)),
            // The exec stream has no fixtures and no test session, and
            // nothing sends it either's requests: an empty message, which
            // the daemon ignores.
            OutboundMsg::AcquireFixture(_)
            | OutboundMsg::SaveFixture(_)
            | OutboundMsg::FailFixture(_)
            | OutboundMsg::System(_) => None,
        },
    }
}

fn unwrap_test(msg: TestOrchestrationResponse) -> Option<InboundEvent> {
    use test_orchestration_response::Msg;
    Some(match msg.msg? {
        Msg::Initialized(init) => InboundEvent::Initialized(Initialized {
            cfg: init.base_runtime_config.unwrap_or_default(),
            subscription_filters: init.subscription_filters,
            warnings: init.warnings,
            env: init.env.into_iter().collect(),
            system: init.system_test.map(Box::new),
        }),
        Msg::System(response) => InboundEvent::System(response),
        Msg::InstanceReady(ready) => InboundEvent::InstanceReady {
            kind: ready.kind,
            encore_name: ready.encore_name,
            instance_id: ready.instance_id,
            delta: ready.runtime_config_delta.unwrap_or_default(),
        },
        Msg::FixtureStatus(status) => {
            use crate::daemon_pb::fixture_status::State;
            let outcome = match status.state() {
                State::Ready => Ok(FixtureAcquired::Ready),
                State::Build => Ok(FixtureAcquired::Build),
                State::Failed | State::Unspecified => Err(anyhow!("{}", status.message)),
            };
            InboundEvent::Fixture {
                name: status.name,
                outcome,
            }
        }
        Msg::Error(err) => InboundEvent::error(err),
    })
}

fn unwrap_exec(msg: ExecOrchestrationResponse) -> Option<InboundEvent> {
    use exec_orchestration_response::Msg;
    Some(match msg.msg? {
        Msg::Initialized(init) => InboundEvent::Initialized(Initialized {
            cfg: init.base_runtime_config.unwrap_or_default(),
            // Messages are delivered for real there, and `encore exec` has
            // set what the app's .env files do.
            subscription_filters: Vec::new(),
            warnings: init.warnings,
            env: Vec::new(),
            system: None,
        }),
        Msg::InstanceReady(ready) => InboundEvent::InstanceReady {
            kind: ready.kind,
            encore_name: ready.encore_name,
            instance_id: ready.instance_id,
            delta: ready.runtime_config_delta.unwrap_or_default(),
        },
        Msg::Error(err) => InboundEvent::error(err),
    })
}

impl InboundEvent {
    fn error(err: crate::daemon_pb::OrchestrationError) -> Self {
        InboundEvent::Error {
            message: err.message,
            instance: err
                .instance
                .map(|failed| (failed.kind, failed.encore_name, failed.instance_id)),
        }
    }
}

/// The shared response loop: routes `Initialized` to the bootstrap caller,
/// `InstanceReady` to the matching pending create, an error to the create it
/// names, and an error that names none, or the stream's end, to everything
/// outstanding.
async fn drive_responses<T>(
    rpc: Rpc,
    mut resp: tonic::Streaming<T>,
    unwrap: fn(T) -> Option<InboundEvent>,
    init_tx: std::sync::mpsc::Sender<anyhow::Result<Initialized>>,
    pending: Pending,
    fixtures: PendingFixtures,
    system: PendingSystem,
) {
    let mut init_done = false;
    loop {
        match resp.message().await {
            Ok(Some(msg)) => match unwrap(msg) {
                Some(InboundEvent::Initialized(init)) => {
                    init_done = true;
                    let _ = init_tx.send(Ok(init));
                }
                Some(InboundEvent::InstanceReady {
                    kind,
                    encore_name,
                    instance_id,
                    delta,
                }) => {
                    let key = (kind, encore_name, instance_id);
                    if let Some(tx) = pending.lock().unwrap().remove(&key) {
                        let _ = tx.send(Ok(delta));
                    }
                }
                Some(InboundEvent::Fixture { name, outcome }) => {
                    if let Some(tx) = fixtures.lock().unwrap().remove(&name) {
                        let _ = tx.send(outcome);
                    }
                }
                Some(InboundEvent::System(response)) => {
                    if let Some(tx) = system.lock().unwrap().remove(&response.id) {
                        let answer = match (response.error.as_str(), response.resp) {
                            ("", Some(resp)) => Ok(resp),
                            ("", None) => Err(anyhow!("the test session gave no answer")),
                            (error, _) => Err(anyhow!("{error}")),
                        };
                        let _ = tx.send(answer);
                    }
                }
                // One create failed: the others outstanding are unaffected.
                Some(InboundEvent::Error {
                    message,
                    instance: Some(key),
                }) => {
                    if let Some(tx) = pending.lock().unwrap().remove(&key) {
                        let _ = tx.send(Err(anyhow!("{message}")));
                    }
                }
                Some(InboundEvent::Error {
                    message,
                    instance: None,
                }) => {
                    if !init_done {
                        let _ = init_tx.send(Err(anyhow!("{message}")));
                    }
                    // Fail every outstanding create with the daemon's error.
                    fail_all(&pending, &fixtures, &system, &message);
                }
                None => {}
            },
            Ok(None) => {
                if !init_done {
                    let _ = init_tx.send(Err(anyhow!(
                        "daemon closed the {} stream before init",
                        rpc.name()
                    )));
                }
                fail_all(
                    &pending,
                    &fixtures,
                    &system,
                    &format!("daemon closed the {} stream", rpc.name()),
                );
                break;
            }
            Err(e) => {
                if !init_done {
                    let _ = init_tx.send(Err(anyhow!("{} stream error: {e}", rpc.name())));
                }
                fail_all(
                    &pending,
                    &fixtures,
                    &system,
                    &format!("{} stream error", rpc.name()),
                );
                break;
            }
        }
    }
}

fn fail_all(pending: &Pending, fixtures: &PendingFixtures, system: &PendingSystem, msg: &str) {
    let drained: Vec<_> = system.lock().unwrap().drain().collect();
    for (_, tx) in drained {
        let _ = tx.send(Err(anyhow!("{msg}")));
    }
    let drained: Vec<_> = pending.lock().unwrap().drain().collect();
    for (_, tx) in drained {
        let _ = tx.send(Err(anyhow!("{msg}")));
    }
    let drained: Vec<_> = fixtures.lock().unwrap().drain().collect();
    for (_, tx) in drained {
        let _ = tx.send(Err(anyhow!("{msg}")));
    }
}

/// Connects to the daemon's unix socket, mirroring the CLI's `daemon::connect`.
async fn connect(socket: &Path) -> anyhow::Result<Channel> {
    let path = socket.to_path_buf();
    let channel = Endpoint::try_from("http://[::]:0")
        .context("invalid daemon endpoint")?
        .connect_with_connector(tower::service_fn(move |_| {
            let path = path.clone();
            async move {
                let stream = UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        }))
        .await
        .context(
            "connect to daemon socket (is the daemon running? run via `encore test` / `encore exec`)",
        )?;
    Ok(channel)
}

/// Makes sure the daemon is running for a test process its test runner
/// started: one that is not is started, as `encore` starts it, with the
/// `encore` on `PATH` (or `ENCORE_BIN`).
async fn ensure_daemon(socket: &Path) -> anyhow::Result<()> {
    if connect(socket).await.is_ok() {
        return Ok(());
    }
    let encore = encore_executable().ok_or_else(|| {
        anyhow!(
            "this test requires Encore infrastructure, but the Encore daemon is not running and \
             `encore` was not found on PATH; install Encore or run tests with `encore test`"
        )
    })?;
    let mut command = std::process::Command::new(&encore);
    command
        .args(["daemon", "-f"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    encore_os::process::spawn_detached(command)
        .with_context(|| format!("start the Encore daemon with {}", encore.display()))?;
    // Other test processes may be starting it at the same time: whichever
    // gets the socket serves them all.
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if connect(socket).await.is_ok() {
            return Ok(());
        }
    }
    Err(anyhow!(
        "the Encore daemon did not start within 10 seconds; try starting it manually with `encore daemon`"
    ))
}

/// The `encore` executable: `ENCORE_BIN`, or the first on `PATH`.
fn encore_executable() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ENCORE_BIN").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    on_path(&std::env::var_os("PATH")?)
}

/// The first `encore` in the directories of `path`, a `PATH` value.
fn on_path(path: &std::ffi::OsStr) -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "encore.exe"
    } else {
        "encore"
    };
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// A [`ResourceResolver`] backed by an [`OrchestrationSession`].
#[derive(Clone)]
pub struct SessionResolver {
    outbound: tokio::sync::mpsc::UnboundedSender<OutboundMsg>,
    pending: Pending,
    /// `None` on a stream that has no fixtures (exec).
    fixtures: Option<PendingFixtures>,
}

impl SessionResolver {
    /// Sends a fixture request and blocks for the daemon's `FixtureStatus`.
    fn fixture_request(&self, name: &str, req: OutboundMsg) -> anyhow::Result<FixtureAcquired> {
        let fixtures = self
            .fixtures
            .as_ref()
            .context("fixtures are only available under `encore test`")?;
        let (tx, rx) = std::sync::mpsc::channel();
        fixtures.lock().unwrap().insert(name.to_string(), tx);
        self.outbound
            .send(req)
            .map_err(|_| anyhow!("orchestration stream closed"))?;
        rx.recv()
            .map_err(|_| anyhow!("orchestration stream closed before reply"))?
    }
}

fn pb_kind(kind: ResourceKind) -> crate::daemon_pb::ResourceKind {
    match kind {
        ResourceKind::SqlDatabase => crate::daemon_pb::ResourceKind::SqlDatabase,
        ResourceKind::Bucket => crate::daemon_pb::ResourceKind::Bucket,
        ResourceKind::PubSubTopic => crate::daemon_pb::ResourceKind::PubsubTopic,
        ResourceKind::PubSubSubscription => crate::daemon_pb::ResourceKind::PubsubSubscription,
        ResourceKind::CacheCluster => crate::daemon_pb::ResourceKind::CacheCluster,
        ResourceKind::ClickHouseDatabase => crate::daemon_pb::ResourceKind::ClickhouseDatabase,
    }
}

impl ResourceResolver for SessionResolver {
    fn create_instance(
        &self,
        kind: ResourceKind,
        encore_name: &str,
        subscription_name: Option<&str>,
        instance_id: &str,
    ) -> anyhow::Result<runtimepb::RuntimeConfig> {
        self.create_instance_from(kind, encore_name, subscription_name, instance_id, "")
    }

    fn create_instance_from(
        &self,
        kind: ResourceKind,
        encore_name: &str,
        subscription_name: Option<&str>,
        instance_id: &str,
        fixture: &str,
    ) -> anyhow::Result<runtimepb::RuntimeConfig> {
        let kind_i = pb_kind(kind) as i32;
        let key = (kind_i, encore_name.to_string(), instance_id.to_string());
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending.lock().unwrap().insert(key, tx);

        let req = OutboundMsg::Create(CreateInstanceRequest {
            kind: kind_i,
            encore_name: encore_name.to_string(),
            subscription_name: subscription_name.unwrap_or_default().to_string(),
            instance_id: instance_id.to_string(),
            fixture: fixture.to_string(),
        });
        self.outbound
            .send(req)
            .map_err(|_| anyhow!("orchestration stream closed"))?;

        rx.recv()
            .map_err(|_| anyhow!("orchestration stream closed before reply"))?
    }

    fn release_instance(&self, kind: ResourceKind, encore_name: &str, instance_id: &str) {
        let req = OutboundMsg::Release(ReleaseInstanceRequest {
            kind: pb_kind(kind) as i32,
            encore_name: encore_name.to_string(),
            instance_id: instance_id.to_string(),
        });
        let _ = self.outbound.send(req);
    }

    fn acquire_fixture(&self, name: &str, instance_id: &str) -> anyhow::Result<FixtureAcquired> {
        self.fixture_request(
            name,
            OutboundMsg::AcquireFixture(AcquireFixtureRequest {
                name: name.to_string(),
                instance_id: instance_id.to_string(),
            }),
        )
    }

    fn save_fixture(&self, name: &str, instance_id: &str, parent: &str) -> anyhow::Result<()> {
        self.fixture_request(
            name,
            OutboundMsg::SaveFixture(SaveFixtureRequest {
                name: name.to_string(),
                instance_id: instance_id.to_string(),
                parent: parent.to_string(),
            }),
        )
        .map(|_| ())
    }

    fn fail_fixture(&self, name: &str, message: &str) {
        let _ = self
            .outbound
            .send(OutboundMsg::FailFixture(FailFixtureRequest {
                name: name.to_string(),
                message: message.to_string(),
            }));
    }
}

#[cfg(test)]
mod env_tests {
    use super::TestModeEnv;

    #[test]
    fn encore_test_names_an_app_or_says_whether_to_find_one() {
        assert_eq!(TestModeEnv::parse(""), TestModeEnv::Unset);
        assert_eq!(TestModeEnv::parse("  "), TestModeEnv::Unset);
        for off in ["0", "false", "off"] {
            assert_eq!(TestModeEnv::parse(off), TestModeEnv::Off);
        }
        for on in ["1", "true", "on"] {
            assert_eq!(TestModeEnv::parse(on), TestModeEnv::Discover);
        }
        assert_eq!(
            TestModeEnv::parse("shop-a4b2#main"),
            TestModeEnv::App("shop-a4b2#main".into())
        );
    }

    #[test]
    fn encore_is_found_on_path() {
        let (empty, with) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let name = if cfg!(windows) {
            "encore.exe"
        } else {
            "encore"
        };
        std::fs::write(with.path().join(name), "").unwrap();
        // A directory called `encore` is no executable.
        std::fs::create_dir(empty.path().join(name)).unwrap();
        let path = std::env::join_paths([empty.path(), with.path()]).unwrap();
        assert_eq!(super::on_path(&path), Some(with.path().join(name)));
        let none = std::env::join_paths([empty.path()]).unwrap();
        assert_eq!(super::on_path(&none), None);
    }
}
