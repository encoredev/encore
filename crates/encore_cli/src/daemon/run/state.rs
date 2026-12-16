//! The run state machine.
//!
//! [`Run`] holds what a local run owns — a [`Manager`] supervising the service
//! processes, a reverse proxy (HTTP), and a database proxy (the Postgres wire
//! protocol) — and is driven by a single background task ([`drive`]). Both
//! proxies start up front with the run (a failure to start either ends the run);
//! the task then reacts to [`Control`] messages: it parses the application,
//! starts services (eagerly on request or on demand when the reverse proxy first
//! routes to them), brings databases up on demand when the database proxy first
//! routes to them, reports the run's [`State`], and tears everything down on
//! stop. It also ends the run if a proxy stops on its own. The task is the sole
//! owner of the run and of the current state, so it answers queries directly —
//! no shared state or locking. The [`RunHandle`] in the parent module sends it
//! those messages.
//!
//! Process spawning, supervision, and output capture are delegated to the
//! [`encore_procmgr`] crate: each runnable service is a procmgr [`Unit`], the
//! manager's lifecycle events and build output are forwarded to the client by
//! [`forward_events`], and process output is written to files the run's log
//! collector reads into the client (see [`super::logs`]). What procmgr does not
//! cover — port allocation, readiness polling (it has no readiness probe), and
//! the proxies — stays here.
//!
//! On-demand startup is handled without blocking the driver loop, symmetrically
//! for services and databases. An [`Control::EnsureService`] either replies
//! immediately (service already ready) or registers the caller as a waiter and,
//! for the first waiter, installs the unit and spawns an off-task readier that
//! starts it and waits until it is accepting connections, reporting back via
//! [`Control::ServiceReady`]. [`Control::EnsureDatabase`] works the same way
//! (started off-task, reporting via [`Control::DatabaseReady`]): it installs the
//! infrastructure units and starts the requested database, which brings up the
//! shared cluster first and provisions/migrates the database. Several requests
//! for the same not-yet-ready service or database therefore share a single
//! startup, and the loop stays free to serve other requests and to stop.
//!
//! What is started is not kept up for its own sake. A run has **clients**
//! ([`Control::Attach`]), each of which says what it wants to keep up for as
//! long as it stays; a service no client keeps up is stopped once nothing has
//! needed it for the idle time, and what only one client kept up is stopped
//! when that client leaves ([`Control::Detach`]). A run with a single owner —
//! `encore check` — is given its service set up front instead, and keeps it up
//! itself.
//!
//! Nor is what runs kept current for its own sake. The run does not parse:
//! it follows its checkout's [`Parse`] (workspace ADR 0010), which re-parses a
//! change — at once if a client of any run following it wants the result;
//! otherwise once someone needs it — and hands each run the revision. The
//! running services a revision affects become **stale**: on a build older
//! than the source, and still answering from it; so do the running frontends
//! it declares launched otherwise. Replacing them is a client's to ask for
//! ([`Control::Rebuild`]). The gateways the run serves itself take a revision
//! as it comes, and are never stale.
//!
//! [`RunHandle`]: super::RunHandle

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Context;
use async_trait::async_trait;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::Status;

use crate::daemon::dash::Dashboard;
use crate::daemon::infra::InfraManager;
use crate::daemon::infra::postgres::ClusterId;
use crate::daemon::infra::postgres::proxy::{
    self, DatabaseBackend, DatabaseResolver, DbResolveError, ResolverBouncer,
};
use crate::daemon::infra::postgres::roles as pg_roles;
use crate::daemon::pb::{
    RunCause, RunCommand, RunDatabaseState, RunDiagnostic, RunExit, RunExitReason,
    RunExternalDatabase, RunExternalTopic, RunInfraChild, RunInfraKind, RunInfraState, RunMessage,
    RunMigration, RunOutput, RunPolicyReport, RunProblem, RunProblemKind, RunProblemResolved,
    RunReload, RunRequestEnded, RunRequestSource, RunRequestStarted, RunResourceKind,
    RunResourceRef, RunRestart, RunServiceState, RunStaleKind, RunStaleReason, RunStaleReasons,
    RunStarted, RunStop, RunUnitExit, RunUnitState, run_command, run_message,
};
use encore_lib::metapb::Resources;
use encore_lib::settings::listen::ListenPlan;
use encore_lib::settings::{ResourceBindings, listen};
use encore_lib::svcset;

use super::app_port::AppPort;
use super::cors::{frontend_cors_origins, frontend_hosts, gateway_cors, named_url};
use super::frontend::{build_frontend_unit, frontend_unit_name};
use super::logs::{LogSync, RunLogs, Tails};
use super::namespace;
use super::ports::FrontendPortStore;
use super::proc::{self, OutputTx, stamped, unix_ms};
use super::resources::{self, SharedOutputs, database_unit_name};
use super::runtime_config::{EnvDesc, ObjectStorageConfig, ensure_valid_nsq_name};
use super::stub::{self, ManagerReadier};
use crate::daemon::parser::{self, Follower, Parse, Revision, Update};
use encore_parser::ir;
use encore_parser::{AppProto, Fingerprints};
use encore_procmgr::{
    ExitReason, InstanceId, Manager, ManagerError, OutputBackpressure, OutputStream,
    SupervisorConfig, SupervisorEvent, Unit, UnitName, UnitState,
};
use encore_runtime_proxy::{
    CallSpan, CallTracer, Proxy, ProxyRequestEvent, ResolveError, Upstream, UpstreamResolver,
};
use encore_telemetry::metrics::ProcessMetrics;

/// The phase the run is currently in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The run is active and accepting commands.
    Running,
    /// The run is shutting down.
    Stopped,
}

impl State {
    fn describe(self) -> &'static str {
        match self {
            State::Running => "running",
            State::Stopped => "stopped",
        }
    }
}

/// How long a parse a run started for itself (it was handed none) is kept
/// once the run lets go of it: it is nobody else's.
const OWN_PARSE_IDLE: std::time::Duration = std::time::Duration::from_secs(1);

/// A control request sent from a [`RunHandle`] to the driver task. Each request
/// carries a one-shot channel the task replies on.
///
/// [`RunHandle`]: super::RunHandle
pub(super) enum Control {
    /// Open, then serve: take the application's parse and bring up what
    /// serving it takes. A run that cannot serve (the app does not parse)
    /// ends: what asks for this wants the app up now, not once it is fixed.
    Parse(oneshot::Sender<()>),
    /// Follow the checkout's parse and take its current revision: a run that
    /// is open but not serving yet. A revision with errors leaves the run
    /// open with them, following the parse for an edit to fix; one that left
    /// nothing to work with (no source at all) ends the run.
    Open(oneshot::Sender<()>),
    /// Serve the application: enter its namespace, and bring up its proxies,
    /// listeners and emulators, replying whether it serves. A no-op once
    /// serving. While the app, caught up with its source, does not parse, a
    /// run that watches it serves once an edit fixes it; one that doesn't
    /// fails.
    Serve(oneshot::Sender<bool>),
    /// Ensure a service is running and accepting connections, replying with its
    /// upstream. Sent by the proxy's resolver to trigger on-demand startup; the
    /// cause says on whose behalf.
    EnsureService(
        String,
        StartCause,
        oneshot::Sender<Result<Upstream, ResolveError>>,
    ),
    /// Ensure a file-declared frontend's dev server is running and listening,
    /// replying with its port. Sent by the frontend's front for each
    /// connection to its stable port, with the port the connection could not
    /// reach the last time it asked, if any: the dev server there has gone.
    /// The cause says why it starts, as a service's start does.
    EnsureFrontend(
        String,
        Option<u16>,
        &'static str,
        oneshot::Sender<Result<u16, String>>,
    ),
    /// Internal: report the outcome of an off-task frontend start (the
    /// numbered [`FrontendStart`]) back to the driver.
    FrontendReady(String, u64, Result<(), FrontendFailure>),
    /// Something the attached client asked of the run (see [`RunCommand`]).
    Command(RunCommand),
    /// Internal: something the namespace's Pub/Sub broker reported while the
    /// session serves it (see [`Run::broker_event`]).
    Broker(encore_infra_emu::nsq::Event),
    /// Reply once every service the run itself keeps up, and every database
    /// one of those uses, is up or has failed to start, starting any that is
    /// neither (see [`super::RunControl::ready`]).
    Ready(oneshot::Sender<super::Readiness>),
    /// Internal: report the outcome of an off-task on-demand startup (the
    /// numbered [`Start`]) back to the driver so it can record readiness and
    /// wake the waiters.
    ServiceReady(String, u64, Result<Upstream, ResolveError>),
    /// Internal: an instance of a service's or a frontend's unit that was up
    /// went down without the run asking it to — it crashed, or exited on its
    /// own. Sent by [`forward_events`], which sees it go.
    UnitDown(String, InstanceId),
    /// Internal: the replacement of a service's Workers, rebuilt while its
    /// main process is not running, has come out: each Worker is up again,
    /// or the failures, one per Worker that did not come up.
    WorkersReplaced(String, Vec<String>),
    /// Internal: a new build of a running service (the numbered attempt) came
    /// up, or failed to. On success the driver switches the service over to it.
    CandidateReady(String, u64, Result<Upstream, ResolveError>),
    /// Ensure a database is running and accepting connections, replying with how
    /// to reach it on the backend. Sent by the database proxy's resolver to
    /// trigger on-demand startup, with the role the connection logs in as,
    /// which must be a service's; `None` for the daemon's own use.
    EnsureDatabase(
        String,
        Option<String>,
        oneshot::Sender<Result<DatabaseBackend, DbResolveError>>,
    ),
    /// Internal: report the outcome of an off-task on-demand database startup
    /// back to the driver so it can record the backend and wake the waiters.
    DatabaseReady(String, Result<DatabaseBackend, DbResolveError>),
    /// Apply a database's pending migrations, replying once it is up again:
    /// one that is up is started again, which applies them; one that isn't
    /// is started.
    MigrateDatabase(
        String,
        oneshot::Sender<Result<DatabaseBackend, DbResolveError>>,
    ),
    /// Make sure a ClickHouse database is up — or, for `None`, the server
    /// alone — replying with where the server is. Sent by the session's
    /// ClickHouse proxy for each request it can't answer from what it knows.
    EnsureClickHouse(Option<String>, ch::ChReply),
    /// Internal: how an off-task ClickHouse start went.
    ClickHouseReady(
        Option<String>,
        Result<crate::daemon::infra::clickhouse::proxy::Upstream, DbResolveError>,
    ),
    /// Apply a ClickHouse database's pending migrations, replying once it is
    /// up again.
    MigrateClickHouse(String, ch::ChReply),
    /// Internal: the migrations each ClickHouse database that is up has
    /// pending, as read by the check numbered as given.
    ClickHouseMigrationsChecked(u64, Vec<(String, Vec<RunMigration>)>),
    /// Something outside the run moved a database's migrations (`encore postgres
    /// migrate`, a reset): find again which are pending.
    CheckMigrations,
    /// Internal: the migrations each database that is up has pending, as read
    /// off the task by the check numbered as given. A database that couldn't
    /// be read is left out.
    MigrationsChecked(u64, Vec<(String, Vec<RunMigration>)>),
    /// Report the current phase.
    State(oneshot::Sender<State>),
    /// A client attached: keep up what it asks for, replying with what that
    /// came to.
    Attach(super::Attach, oneshot::Sender<super::Attached>),
    /// A client went away: what only it kept up can go.
    Detach(u64),
    /// Stop every service and frontend, take this environment and, if given,
    /// whether to redact Sensitive Values, and start what the attached
    /// clients keep up again.
    Reset(
        Option<Arc<BTreeMap<String, String>>>,
        Option<bool>,
        oneshot::Sender<()>,
    ),
    /// Replace stale services with a build of the source as it is, replying
    /// once the new builds are on their way with what was asked of the run
    /// and how to hear what came of it.
    Rebuild(Vec<String>, oneshot::Sender<super::Rebuilding>),
    /// Have the parse take in whatever changed while nobody was attached,
    /// replying once the run has its revision: its metadata current, and
    /// what is stale known. The reply is the fence put in the output after
    /// what the run reported of it ([`Run::fence`]).
    Sync(oneshot::Sender<u64>),
    /// Internal: the parse has caught up for a [`Control::Sync`], whose
    /// reply this is: take what it published and answer.
    Synced(oneshot::Sender<u64>),
    /// The app's metadata as last parsed, or `None` before the first parse.
    Meta(oneshot::Sender<Option<AppProto>>),
    /// Why the source doesn't parse, or `None` if the last parse was clean.
    ParseError(oneshot::Sender<Option<String>>),
    /// What the app's policies made of the latest parse: empty before the
    /// first, or when the app has no policies or they all hold.
    PolicyReport(oneshot::Sender<RunPolicyReport>),
    /// What the run's infrastructure units published: where each emulator
    /// is, and handles to the ones that run in the daemon.
    Outputs(oneshot::Sender<SharedOutputs>),
    /// Test-only: have the parse re-parse these paths now, bypassing the
    /// filesystem watcher (whose timing would make tests flaky), take the
    /// revision ([`Run::reload`]), and then rebuild what the change left
    /// stale, as an attached client that follows changes would ask.
    #[cfg(test)]
    Reload(Vec<PathBuf>, oneshot::Sender<()>),
    /// Test-only: like [`Control::Reload`], without the rebuild.
    #[cfg(test)]
    Change(Vec<PathBuf>, oneshot::Sender<()>),
    /// Test-only: a batch of changed paths as the watcher would deliver it
    /// to the parse, which with no client attached notes it rather than
    /// parsing it; then whatever the parse published is taken.
    #[cfg(test)]
    Watched(Vec<PathBuf>, oneshot::Sender<()>),
    /// Test-only: how long the frontends started from now on have to listen
    /// on their ports, in place of [`super::frontend::READY_TIMEOUT`].
    #[cfg(test)]
    FrontendReadyTimeout(std::time::Duration, oneshot::Sender<()>),
    /// Test-only: the gateways and the frontends service `.0`'s serving
    /// process was told of, by name, at their URLs and origins. `None` for a
    /// service not serving.
    #[cfg(test)]
    Given(String, oneshot::Sender<Option<GivenComponents>>),
    /// Interrupt the run, tearing down the proxy and any running processes.
    Stop(oneshot::Sender<()>),
    /// Stop, having first said why: the app's directory is gone, say.
    StopBecause(String, oneshot::Sender<()>),
}

impl Control {
    /// Whether answering this takes the app being served: what starts a
    /// service or a database, or keeps something up for a client. A run that
    /// is only open serves before it answers; while it cannot, it answers
    /// with why ([`Run::unserved`]).
    fn needs_serving(&self) -> bool {
        matches!(
            self,
            Control::EnsureService(..)
                | Control::EnsureFrontend(..)
                | Control::Command(..)
                | Control::Attach(..)
                | Control::Reset(..)
                | Control::Rebuild(..)
                | Control::EnsureDatabase(..)
                | Control::MigrateDatabase(..)
                | Control::EnsureClickHouse(..)
                | Control::MigrateClickHouse(..)
        )
    }
}

/// The gateways a service's process was told of, by name, at their URLs, and
/// the frontends, at their origins.
#[cfg(test)]
pub(super) type GivenComponents = (BTreeMap<String, String>, BTreeMap<String, Vec<String>>);

/// Why a service is being started. Recorded by procmgr with the start and
/// reported with the unit's state changes, so the UI can say what a cold start
/// was for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum StartCause {
    /// A request is being held at the proxy for it; this is the request's id.
    Request(u64),
    /// Anything else, in words.
    Other(String),
}

impl StartCause {
    /// The prefix that marks a procmgr cause string as naming a request.
    const REQUEST_PREFIX: &'static str = "request/";

    fn other(text: &str) -> Self {
        StartCause::Other(text.to_string())
    }

    /// The cause in words, for what it starts besides the service: a
    /// Worker's start is no request's.
    fn describe(&self) -> &str {
        match self {
            StartCause::Request(_) => "a request to its service",
            StartCause::Other(text) => text,
        }
    }

    /// The cause as the opaque string procmgr carries.
    fn encode(&self) -> String {
        match self {
            StartCause::Request(id) => format!("{}{id}", Self::REQUEST_PREFIX),
            StartCause::Other(text) => text.clone(),
        }
    }

    /// Reads a procmgr cause string back into the wire form.
    fn decode(cause: &str) -> RunCause {
        match cause
            .strip_prefix(Self::REQUEST_PREFIX)
            .and_then(|id| id.parse().ok())
        {
            Some(id) => RunCause {
                request_id: Some(id),
                text: String::new(),
            },
            None => RunCause {
                request_id: None,
                text: cause.to_string(),
            },
        }
    }
}

/// What the run knows about the services and frontends it runs that procmgr
/// doesn't. Shared with [`forward_events`], which reports each instance's state
/// changes with them.
type UnitFacts = Arc<std::sync::Mutex<Facts>>;

/// [`UnitFact`]s by instance: a service's builds and a frontend's dev servers
/// overlap while one replaces another, each with a port of its own.
#[derive(Default)]
struct Facts {
    instances: HashMap<InstanceId, UnitFact>,
}

impl Facts {
    /// What is known of instance `instance`.
    fn of(&self, instance: InstanceId) -> UnitFact {
        self.instances.get(&instance).cloned().unwrap_or_default()
    }
}

#[derive(Clone, Debug, Default)]
struct UnitFact {
    /// The port the unit listens on.
    port: Option<u32>,
    /// Where a browser opens it, for a web surface: its name on the app
    /// port, which is not [`Self::port`]'s.
    url: Option<String>,
    /// Where a browser opens it where `*.localhost` does not resolve, for a
    /// web surface: its front's URL.
    fallback_url: Option<String>,
    /// A short tag for the unit's language or tool (`ts`, `go`, `rs`, `py`).
    lang: String,
    /// The command that runs it, for explaining a failure.
    command: String,
    /// The command that runs it, as declared, which [`Self::command`] isn't
    /// when what fails is a build step.
    run_command: String,
    /// What it is given in its environment besides what the run starts with.
    env: BTreeMap<String, String>,
    /// The instance is a new build of a service, or a new dev server of a
    /// frontend, coming up beside the one serving: it takes over if it comes
    /// up, and is discarded if it doesn't.
    replacing: bool,
    /// The instance is being wound down: replaced by a new one, or stopped.
    /// What happens to it from here is not news.
    retired: bool,
    /// The name it writes its process log file under, which its output's
    /// tail is kept by: an instance of a unit whose instances overlap writes
    /// a file of its own.
    log: String,
    /// The binary a compiled service's instance is built into and run from:
    /// its own, removed once it is down.
    binary: Option<PathBuf>,
}

impl UnitFact {
    /// The name `unit`'s instance writes its process log file under.
    fn log_name<'a>(&'a self, unit: &'a str) -> &'a str {
        match self.log.is_empty() {
            true => unit,
            false => &self.log,
        }
    }
}

/// One build of a service that runs, or is starting: an instance of the
/// service's unit, the definition it was started from, and where it listens.
#[derive(Clone)]
struct ServiceBuild {
    instance: InstanceId,
    /// The definition it was started from. Its executor holds what the
    /// process was given, which says whether it is behind.
    definition: Unit,
    addr: SocketAddr,
}

/// The live launches serving the app, excluding builds and draining replacements.
fn serving_processes<'a>(
    meta: Option<&'a AppProto>,
    serving: &'a HashMap<String, InstanceId>,
    processes: &'a [encore_procmgr::MeasuredProcess],
) -> impl Iterator<Item = (&'a str, u32, &'a str)> {
    let services = meta.and_then(|m| m.data.resources.as_ref());
    processes.iter().filter_map(move |p| {
        let name = p.unit.as_str();
        (services?.services.contains_key(name) && serving.get(name) == Some(&p.instance))
            .then_some((name, p.pid, p.service_instance_id.as_str()))
    })
}

/// What a service is launched with beyond its own sources and config,
/// prepared with every parse (see [`prepare_launch_envs`]).
#[derive(Debug, Default)]
struct LaunchEnv {
    /// The entry Encore generates for a TypeScript framework service
    /// (parser ADR 0010), which it runs unless it configures a command.
    ts_entry: Option<PathBuf>,
}

/// What a run makes of a [`Revision`] of its parse, off its task: rendered
/// in the run's colors, and what the services are launched with prepared.
struct Digest {
    parse_out: parser::ParseOutput,
    fingerprints: Fingerprints,
    frontends: Vec<ir::Frontend>,
    gateways: Vec<ir::Gateway>,
    default_gateway: Option<String>,
    /// Absent when the run already has these routes.
    routes: Option<encore_parser::routes::MetaRoutes>,
    services: Vec<ir::Service>,
    launch_envs: HashMap<String, LaunchEnv>,
    launch_env_errors: Vec<String>,
    /// The components the app needs, for a run's first revision.
    needs: Option<std::collections::BTreeMap<String, String>>,
}

impl Digest {
    /// Blocking: preparing the launch environments writes files and runs
    /// `go env`.
    fn of(
        revision: &Revision,
        app_root: &std::path::Path,
        color: bool,
        first: bool,
        previous: Option<&AppProto>,
    ) -> Self {
        let out = &revision.snapshot.output;
        // The parse rendered it without color, which is what it is in color
        // when there is nothing to color: no diagnostics, no findings.
        let parse_out = match color && !revision.snapshot.files.is_empty() {
            true => parser::render(out, revision.snapshot.files.clone(), app_root, true),
            false => (*revision.plain).clone(),
        };
        let routes = changed_routes(previous, &parse_out.meta);
        let (launch_envs, launch_env_errors) = prepare_launch_envs(&out.metadata);
        let needs = first.then(|| {
            crate::daemon::components::needs(
                &out.metadata,
                app_root,
                encore_lib::components::Manifest::current(),
            )
        });
        Self {
            fingerprints: out.fingerprints.clone(),
            // The frontends' run strategies live only in the parser's native
            // metadata (the proto carries the frontend map, but not how to
            // launch anything).
            frontends: out.metadata.frontends.clone(),
            // Likewise the gateways: the run wants the native form to build
            // each gateway's CORS policy, and the app's only gateway, which a
            // call naming none goes through.
            // Service-hosted gateways are among them: their listeners are
            // served by their services' processes.
            gateways: out.metadata.gateways.clone(),
            default_gateway: out.metadata.sole_gateway().map(str::to_string),
            services: out.metadata.services.clone(),
            routes,
            launch_envs,
            launch_env_errors,
            needs,
            parse_out,
        }
    }
}

/// Prepares what each service of `meta` is launched with: a TypeScript
/// framework service's generated entry (see `ts_entry::write_entry`). Returns
/// them by service name, plus an error message for each service whose
/// environment could not be prepared.
///
/// Blocking: it writes files, so it runs with the parse.
fn prepare_launch_envs(
    meta: &encore_parser::AppMetadata,
) -> (HashMap<String, LaunchEnv>, Vec<String>) {
    let mut envs = HashMap::new();
    let mut errors = Vec::new();
    // A release's Go service gets the SDK from its `go.mod`. Any other build's
    // links the local SDK, which `sdk_deps` replaces the SDK with: the whole
    // Go SDK, with its libraries, the `runtime/go` component when the
    // installation has only its sources.
    if crate::sdk_deps::go_release().is_none()
        && meta
            .services
            .iter()
            .any(|svc| matches!(svc.run, ir::RunConfig::Go(_)))
        && let Err(err) = crate::components::runtimes::ensure_blocking("runtime/go")
    {
        errors.push(format!("the Go SDK: {err}"));
    }
    for svc in &meta.services {
        let api = meta.service_apis.iter().find(|a| a.service == svc.name);
        if !encore_parser::ts_entry::runs_entry(svc) {
            continue;
        }
        let env = match crate::ts_entry::write_entry(svc, api, &meta.domains) {
            Ok(None) => continue,
            Ok(entry) => LaunchEnv { ts_entry: entry },
            Err(err) => {
                errors.push(format!(
                    "preparing the entry of service {}: {err:#}",
                    svc.name
                ));
                continue;
            }
        };
        envs.insert(svc.name.clone(), env);
    }
    (envs, errors)
}

/// An on-demand start of a service, on its way up, and who waits for it.
struct Start {
    /// Which start it is, of all the run has made. A service stopped while
    /// it starts, and started again, is on another start: what the first
    /// reports when it ends is not the second's outcome.
    attempt: u64,
    waiters: Vec<oneshot::Sender<Result<Upstream, ResolveError>>>,
    /// The build it starts, once its definition is installed.
    build: Option<ServiceBuild>,
    /// The secret values there were as it began: what it is up with, for
    /// [`Run::ready_secrets`], should they change before it is up.
    secrets: encore_lib::secrets_user::UserSecrets,
}

/// A start of a file-declared frontend's dev server, on its way up — an
/// instance of the frontend's unit, beside the one serving, if one is — and
/// the connections waiting for it to listen.
struct FrontendStart {
    /// Which start it is, numbered as a service's [`Start`] is: a newer one
    /// replaces it.
    attempt: u64,
    instance: InstanceId,
    /// The port its dev server is told to listen on.
    port: u16,
    waiters: Vec<oneshot::Sender<Result<u16, String>>>,
    /// The environment its dev server starts in ([`unit_env`](Run::unit_env)).
    env: Option<Arc<BTreeMap<String, String>>>,
    /// The declaration its dev server is launched from.
    launched: ir::Frontend,
}

/// The instance of a file-declared frontend serving it, and the port its dev
/// server listens on, which the frontend's front forwards to.
#[derive(Clone)]
struct FrontendServing {
    instance: InstanceId,
    port: u16,
    /// The environment its dev server started in: the frontend is stale
    /// while one started now would get another, until a new one takes over.
    env: Option<Arc<BTreeMap<String, String>>>,
    /// The declaration its dev server was launched from: the frontend is
    /// stale while the source declares it launched otherwise
    /// ([`frontend_launch_changes`]).
    launched: ir::Frontend,
}

/// Why a frontend's dev server did not come up.
#[derive(Debug)]
pub(super) enum FrontendFailure {
    /// It was stopped before it was up: nothing went wrong.
    Aborted,
    /// It was alive, but never listened where it was told to.
    NotListening,
    /// Anything else, in words.
    Other(String),
}

/// A web surface's front, and which kind of surface it was bound for: what
/// its connections resolve to depends on it.
struct BoundFront {
    front: super::front::Front,
    /// Bound for a file-declared frontend, not a service hosting one.
    frontend: bool,
}

/// Tells each connection waiting for a frontend's start that there is
/// nothing to forward it to, and why.
fn answer_frontend_waiters(waiters: Vec<oneshot::Sender<Result<u16, String>>>, err: &str) {
    for waiter in waiters {
        let _ = waiter.send(Err(err.to_string()));
    }
}

/// The [`FrontResolver`](super::front::FrontResolver) of a file-declared
/// frontend: each connection is a [`Control::EnsureFrontend`].
struct FrontendResolver {
    ctrl: mpsc::WeakSender<Control>,
    name: String,
}

#[async_trait]
impl super::front::FrontResolver for FrontendResolver {
    async fn resolve(&self, unreachable: Option<u16>) -> Result<u16, String> {
        let gone = || "the run has stopped".to_string();
        let ctrl = self.ctrl.upgrade().ok_or_else(gone)?;
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::EnsureFrontend(
            self.name.clone(),
            unreachable,
            "a connection",
            tx,
        ))
        .await
        .map_err(|_| gone())?;
        rx.await.map_err(|_| gone())?
    }
}

/// The [`FrontResolver`](super::front::FrontResolver) of a service hosting a
/// frontend: each connection resolves the service as a request to it does,
/// starting it if it is not up.
struct HostResolver {
    controller: ControllerResolver,
    name: String,
}

#[async_trait]
impl super::front::FrontResolver for HostResolver {
    /// A service that is not where the run says it is went down by itself a
    /// moment ago, and the run is about to hear so and start it again, at the
    /// address it had: it is asked again until something listens there, for
    /// a while.
    async fn resolve(&self, unreachable: Option<u16>) -> Result<u16, String> {
        let ensure = || async {
            self.controller
                .ensure(
                    &self.name,
                    StartCause::other("a connection to its frontend"),
                )
                .await
                .map(|upstream| upstream.addr)
                .map_err(|err| err.to_string())
        };
        let mut addr = ensure().await?;
        if unreachable != Some(addr.port()) {
            return Ok(addr.port());
        }
        let deadline = tokio::time::Instant::now() + HOST_DOWN_NOTICE;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            addr = ensure().await?;
            let probe = tokio::net::TcpStream::connect(addr);
            if let Ok(Ok(_)) = tokio::time::timeout(HOST_PROBE_TIMEOUT, probe).await {
                break;
            }
        }
        Ok(addr.port())
    }
}

/// How long a connection to a hosting service's front that found nothing
/// listening waits for the run to notice the service went down and start it
/// again. Its process may still be on its way out when the connection comes.
const HOST_DOWN_NOTICE: std::time::Duration = std::time::Duration::from_secs(2);

/// How long one look for the hosting service at its address may take. On
/// this machine a connection is accepted at once; Windows takes about two
/// seconds to refuse one where nothing listens, which would use up the
/// whole [`HOST_DOWN_NOTICE`] on the first look.
const HOST_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// A new build of a running service, on its way up beside the one it
/// replaces: another instance of the service's unit.
struct Candidate {
    build: ServiceBuild,
    /// Which attempt at a new build it is, of all the run has made.
    attempt: u64,
    /// The fingerprint of the source it was built from, if the parse gave one.
    fingerprint: Option<u64>,
}

/// Someone waiting to hear how a rebuild came out.
struct RebuildWaiter {
    /// The services whose new build has yet to take over or fail.
    pending: HashSet<String>,
    /// The ones that failed, so far.
    failed: Vec<String>,
    done: oneshot::Sender<Vec<String>>,
}

/// What an attached client keeps up, for as long as it stays attached.
#[derive(Clone, Debug, Default)]
struct Pin {
    /// Its service set, kept so a reset can evaluate it again.
    expr: Option<svcset::Expr>,
    /// The services the set came to when the client attached.
    services: std::collections::BTreeSet<String>,
    /// Whether it wants the frontends up.
    frontends: bool,
}

/// What the proxy has seen of a service: how many requests are in it now, and
/// when one last came or went. A service nothing has needed for a while, that
/// no client keeps up, is stopped.
#[derive(Clone, Copy, Debug)]
pub(super) struct ServiceActivity {
    pub(super) in_flight: u32,
    pub(super) last: std::time::Instant,
}

impl ServiceActivity {
    /// Nothing in it, last needed at `now`.
    pub(super) fn new(now: std::time::Instant) -> Self {
        ServiceActivity {
            in_flight: 0,
            last: now,
        }
    }
}

pub(super) type Activity = Arc<std::sync::Mutex<HashMap<String, ServiceActivity>>>;

/// Adds to each of `units` that is a service the requests in it now and
/// when one last came or went, as at `wall`.
pub(super) fn add_activity(
    activity: &Activity,
    units: &mut [crate::daemon::pb::RunUnitStats],
    wall: std::time::SystemTime,
) {
    let now = std::time::Instant::now();
    let activity = activity.lock().unwrap();
    for unit in units.iter_mut().filter(|unit| !unit.frontend) {
        if let Some(a) = activity.get(&unit.name) {
            unit.in_flight = a.in_flight;
            unit.last_active_unix_ms = unix_ms(wall - now.duration_since(a.last));
        }
    }
}

/// Marks `service` as needed just now.
fn touch(activity: &Activity, service: &str) {
    let now = std::time::Instant::now();
    activity
        .lock()
        .unwrap()
        .entry(service.to_string())
        .and_modify(|a| a.last = now)
        .or_insert(ServiceActivity {
            in_flight: 0,
            last: now,
        });
}

/// How often the run looks for services nothing has needed for a while.
const IDLE_CHECK: std::time::Duration = std::time::Duration::from_secs(15);

/// Environment variables that differ between any two shells without meaning
/// anything to an app: comparing two clients' environments leaves them out.
const VOLATILE_ENV: &[&str] = &[
    "_",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "COLUMNS",
    "LINES",
    "WINDOWID",
    "TERM_SESSION_ID",
    "ITERM_SESSION_ID",
    "TMUX_PANE",
    "SSH_TTY",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "STARSHIP_SESSION_KEY",
    "ZELLIJ_PANE_ID",
    "KITTY_WINDOW_ID",
    "WEZTERM_PANE",
    "XPC_SERVICE_NAME",
    "SECURITYSESSIONID",
];

/// The variables on which two environments differ, sorted, leaving out the
/// ones that differ between any two shells. `None` is the daemon's own
/// environment, which no client's is compared against.
fn env_differences(
    running: Option<&BTreeMap<String, String>>,
    client: Option<&BTreeMap<String, String>>,
) -> Vec<String> {
    let (Some(running), Some(client)) = (running, client) else {
        return Vec::new();
    };
    let mut names: Vec<String> = running
        .keys()
        .chain(client.keys())
        .filter(|key| running.get(*key) != client.get(*key))
        .filter(|key| !VOLATILE_ENV.contains(&key.as_str()))
        .cloned()
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Whether `port` is currently free to bind on localhost, for a test to
/// claim one. A front checks where it binds ([`super::front::front_port_free`]).
#[cfg(test)]
fn port_available(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// How many ports after the app port's a frontend's fallback port is looked
/// for in, before one the OS assigns is taken.
const FRONT_PORTS: u16 = 100;

/// The first port after `base` that a front on `ip` could bind and is not
/// in `taken`; none for an OS-assigned `base` (0), or when none of the next
/// [`FRONT_PORTS`] is.
fn first_free_after(ip: std::net::IpAddr, base: u16, taken: &HashSet<u16>) -> Option<u16> {
    if base == 0 {
        return None;
    }
    (1..=FRONT_PORTS)
        .filter_map(|n| base.checked_add(n))
        .find(|port| !taken.contains(port) && super::front::front_port_free(ip, *port))
}

/// Which listener is being bound, for [`bind_failure`]'s message: it names the
/// thing that failed, and decides whether there is a flag to suggest.
#[derive(Clone, Copy)]
enum ListenTarget<'a> {
    /// The app port, on the run's base address — what `--port`/`--listen`
    /// retarget.
    AppPort,
    /// An internal listener on an allocated port. Named for the message (it
    /// matches the run's status line), but no flag points at it.
    Internal(&'a str),
}

impl ListenTarget<'_> {
    /// What the message calls this listener.
    fn describe(self) -> String {
        match self {
            Self::AppPort => "app port".to_string(),
            Self::Internal(what) => what.to_string(),
        }
    }

    /// The flag value that moves this listener to `free`, or `None` when no
    /// flag targets it.
    ///
    /// Only the app port has one. `--listen` carries the interface too,
    /// which `--port` can't express, so a non-loopback bind is suggested that
    /// way.
    fn retarget_flag(self, addr: SocketAddr, free: u16) -> Option<String> {
        if let Self::Internal(_) = self {
            return None;
        }
        Some(if addr.ip().is_loopback() {
            format!("--port={free}")
        } else {
            format!("--listen={}", SocketAddr::new(addr.ip(), free))
        })
    }
}

/// Describes a failure to bind a listener's address.
///
/// A port conflict is the common case and the one worth guiding out of, so when
/// the run asked for a specific port for the app port the
/// message names a free one nearby — the same nudge the Go daemon gives. An OS-assigned port (0) can't
/// collide with a request, and an internal listener has no flag to move it, so
/// both get the bare error.
fn bind_failure(target: ListenTarget<'_>, addr: SocketAddr, err: std::io::Error) -> anyhow::Error {
    let what = target.describe();
    let suggestion = (addr.port() != 0)
        .then(|| next_free_port(addr))
        .flatten()
        .and_then(|free| target.retarget_flag(addr, free));
    match suggestion {
        Some(flag) => anyhow::Error::new(err).context(format!(
            "failed to start {what} on {addr} (port {} is in use — try {flag})",
            addr.port()
        )),
        None => anyhow::Error::new(err).context(format!("failed to start {what} on {addr}")),
    }
}

/// Binds the listener at `addr`, returning it with the address it is bound
/// to — an OS-assigned port (`:0`) resolved to the concrete one.
///
/// Most local listeners start life as `127.0.0.1:0`, so the port has to be
/// pinned down here, before anything derives an address from it. Leaving the 0
/// in place does not just print badly: the server binds `:0` too and lands on a
/// *different* ephemeral port, so what forwards to it, and the run's headline
/// URL, would name a port nothing listens on.
///
/// The listener itself is what the server is given to serve on. Releasing it
/// for the server to bind the address again would leave a moment in which
/// anything else on the machine could take the port — a moment every run
/// went through, now that every run's listeners are on ports the OS picks.
fn bind_listener(
    target: ListenTarget<'_>,
    addr: SocketAddr,
) -> anyhow::Result<(std::net::TcpListener, SocketAddr)> {
    let listener =
        std::net::TcpListener::bind(addr).map_err(|err| bind_failure(target, addr, err))?;
    let bound = listener
        .local_addr()
        .map_err(|err| bind_failure(target, addr, err))?;
    Ok((listener, bound))
}

/// Where one of the run's listeners goes: an address to bind when it starts,
/// or a socket bound already.
pub(super) enum Listen {
    At(SocketAddr),
    Bound(std::net::TcpListener),
}

impl Listen {
    /// Binds `addr` now if any port will do (`:0`), so that the port is known
    /// from here on and is the run's alone: what it is is told before the
    /// listener starts. A port asked for is bound when the listener starts,
    /// where a conflict is reported with the flag that moves it.
    fn early(addr: SocketAddr) -> Self {
        if addr.port() != 0 {
            return Listen::At(addr);
        }
        match std::net::TcpListener::bind(addr) {
            Ok(listener) => Listen::Bound(listener),
            // Tried again when the listener starts, which says what is wrong.
            Err(_) => Listen::At(addr),
        }
    }

    /// The address, and the socket if there is one.
    fn split(self) -> (SocketAddr, Option<std::net::TcpListener>) {
        match self {
            Listen::At(addr) => (addr, None),
            Listen::Bound(listener) => match listener.local_addr() {
                Ok(addr) => (addr, Some(listener)),
                // No address to tell: bound again when the listener starts.
                Err(_) => (SocketAddr::from(([127, 0, 0, 1], 0)), None),
            },
        }
    }
}

impl From<SocketAddr> for Listen {
    fn from(addr: SocketAddr) -> Self {
        Listen::At(addr)
    }
}

/// The first free port at or just above `addr`'s, on the same interface.
///
/// Scans a short window so the suggestion stays close to what was asked for;
/// `None` when the whole window is busy.
fn next_free_port(addr: SocketAddr) -> Option<u16> {
    (1..=10)
        .filter_map(|offset| addr.port().checked_add(offset))
        .find(|&port| std::net::TcpListener::bind(SocketAddr::new(addr.ip(), port)).is_ok())
}

/// Builds the localhost [`Upstream`] for a service reachable at `addr`.
pub(super) fn localhost_upstream(addr: SocketAddr) -> Upstream {
    Upstream {
        addr,
        host: Some("127.0.0.1".to_string()),
        tls: false,
        started: false,
    }
}

/// Starts an installed service and waits until it is accepting connections.
///
/// This is the seam for how services are made ready: the default
/// [`ManagerReadier`] starts the unit through the manager and polls it, and tests
/// substitute their own.
#[async_trait]
pub(super) trait ServiceReadier: Send + Sync {
    /// Start the unit named `service` (idempotent) through `manager` and return
    /// once it is accepting connections at `addr`. The manager handle is provided
    /// so the default impl can start/stop the unit; a fake may ignore it.
    ///
    /// `cancel` is fired when the run is tearing down: a readier that is still
    /// waiting for the service to come up should abandon the wait promptly rather
    /// than run to its readiness timeout, so it drops its `manager` clone and lets
    /// the run finish stopping.
    ///
    /// `cause` says why the service is being started (see [`StartCause`]), for
    /// the manager to record with the start. `instance` is the instance of the
    /// service's unit to start, its id taken up front so that the run knows
    /// it before any event about it arrives.
    async fn ready(
        &self,
        service: String,
        instance: InstanceId,
        addr: SocketAddr,
        cause: String,
        manager: Manager,
        cancel: CancellationToken,
    ) -> Result<Upstream, ResolveError>;
}

/// Starts and serves the run's reverse proxy.
///
/// This is the seam for how the proxy is run, mirroring [`ServiceReadier`]: the
/// default [`PingoraProxyServer`] runs the real pingora-backed proxy, and tests
/// substitute a lightweight stand-in so they don't bind a real server.
#[async_trait]
pub(super) trait ProxyServer: Send + Sync {
    /// Serve the proxy on `listener`, the app port, and `calls`, where
    /// services call each other, resolving upstreams through `resolver` and
    /// routing as the app port `app` says, until `cancel` is fired (the run
    /// is tearing down). Returns once the proxy has stopped; an error (or
    /// returning before `cancel`) ends the run. `listeners_closed` signals
    /// that neither listener can accept new connections.
    #[allow(clippy::too_many_arguments)]
    async fn serve(
        &self,
        listener: std::net::TcpListener,
        calls: std::net::TcpListener,
        resolver: Arc<ControllerResolver>,
        app: Arc<AppPort>,
        cancel: CancellationToken,
        events: mpsc::Sender<ProxyRequestEvent>,
        call_tracing: CallTracing,
        listeners_closed: Option<oneshot::Sender<()>>,
    ) -> anyhow::Result<()>;
}

/// What the run proxy records the requests it hands services with, those
/// gateways forward and calls between services: the run's telemetry receiver and
/// head sampling, as the gateways', and the routes and endpoints the services
/// declare. Records nothing until
/// [`Self::start`], once the receiver is up, which is before any service
/// runs to make a call.
#[derive(Clone, Default)]
pub(super) struct CallTracing {
    tracer: Arc<std::sync::OnceLock<encore_gateway::edge::EdgeTracer>>,
    /// From the last parse.
    routes: encore_gateway::EndpointRoutes,
}

impl CallTracing {
    /// Starts recording per `config`, unless started already.
    fn start(&self, config: encore_gateway::edge::EdgeConfig) {
        let config = encore_gateway::edge::EdgeConfig {
            routes: self.routes.clone(),
            ..config
        };
        self.tracer
            .get_or_init(|| config.start(&tokio::runtime::Handle::current()));
    }

    /// Names the routes of calls by the endpoints each service declares,
    /// `routes` as the run hands them out.
    fn set_routes(&self, routes: &encore_parser::routes::MetaRoutes) {
        self.routes.set(
            routes
                .services
                .iter()
                .map(|(service, routes)| (service.as_str(), routes.as_slice())),
        );
    }

    /// Exports the spans still queued, bounded as the gateways' flush.
    async fn shutdown(&self) {
        if let Some(tracer) = self.tracer.get() {
            tracer.shutdown().await;
        }
    }
}

impl CallTracer for CallTracing {
    fn start(
        &self,
        req: &encore_runtime_proxy::RequestHeader,
        service: &str,
        path: &str,
        client: Option<std::net::IpAddr>,
        received: std::time::SystemTime,
    ) -> Option<Box<dyn CallSpan>> {
        CallTracer::start(self.tracer.get()?, req, service, path, client, received)
    }

    fn start_entry(
        &self,
        req: &encore_runtime_proxy::RequestHeader,
        service: &str,
        path: &str,
        client: Option<std::net::IpAddr>,
        received: std::time::SystemTime,
    ) -> Option<Box<dyn CallSpan>> {
        CallTracer::start_entry(self.tracer.get()?, req, service, path, client, received)
    }

    fn count_broken(&self, verdict: encore_telemetry::propagation::Verdict, callee: &str) {
        if let Some(tracer) = self.tracer.get() {
            CallTracer::count_broken(tracer, verdict, callee)
        }
    }
}

/// The default [`ProxyServer`]: the real pingora-backed reverse proxy.
struct PingoraProxyServer;

#[async_trait]
impl ProxyServer for PingoraProxyServer {
    async fn serve(
        &self,
        listener: std::net::TcpListener,
        calls: std::net::TcpListener,
        resolver: Arc<ControllerResolver>,
        app: Arc<AppPort>,
        cancel: CancellationToken,
        events: mpsc::Sender<ProxyRequestEvent>,
        call_tracing: CallTracing,
        listeners_closed: Option<oneshot::Sender<()>>,
    ) -> anyhow::Result<()> {
        // Pingora drains via a `watch` channel; bridge the run's cancellation to
        // it so the single signal that stops the readiers also stops the proxy.
        let (tx, rx) = watch::channel(false);
        let bridge = tokio::spawn(async move {
            cancel.cancelled().await;
            let _ = tx.send(true);
        });
        // A local run checks that services carry their requests' context
        // through to their calls, as non-production environments do: the
        // calls on `calls`, where service discovery points them, as egress
        // does. What the app port takes comes from outside the app.
        let result = Proxy::new_with_events(resolver, events)
            .with_tracer(Arc::new(call_tracing.clone()))
            .with_propagation_check()
            .with_app(app)
            .serve_listeners(listener, calls, rx, listeners_closed)
            .await;
        bridge.abort();
        call_tracing.shutdown().await;
        result?;
        Ok(())
    }
}

/// A gateway that is up, and where it is bound.
struct ResolvedGateway {
    /// The bind address. May be a wildcard interface, which is not dialable —
    /// [`Run::gateway_url`] applies the loopback substitution.
    addr: SocketAddr,
    /// Its socket, kept so a reload can hand it to the server that replaces
    /// this one: the port stays the gateway's throughout.
    listener: KeptSocket,
    /// What serves it now.
    served: Served,
    /// Stops the server serving it, when a reload replaces or removes it.
    retire: CancellationToken,
}

/// A gateway's socket as the run keeps it, for a reload to hand the gateway
/// to a new server without the port leaving the run.
///
/// On Unix the socket itself is kept, and each server is handed a clone. On
/// other platforms a server is handed a socket only for its address: pingora
/// cannot take one there, and binds the address again, which a socket kept
/// here would hold against it. So only the address is kept, and opened again
/// for the next server.
struct KeptSocket {
    #[cfg(unix)]
    socket: std::net::TcpListener,
    #[cfg(not(unix))]
    addr: SocketAddr,
}

impl KeptSocket {
    /// Keeps `listener`'s socket, returning the listener to hand its first
    /// server.
    fn keep(listener: std::net::TcpListener) -> std::io::Result<(Self, std::net::TcpListener)> {
        #[cfg(unix)]
        {
            let socket = listener.try_clone()?;
            Ok((Self { socket }, listener))
        }
        #[cfg(not(unix))]
        {
            let addr = listener.local_addr()?;
            Ok((Self { addr }, listener))
        }
    }

    /// A listener for the server that replaces the one serving it now.
    fn reopen(&self) -> std::io::Result<std::net::TcpListener> {
        #[cfg(unix)]
        {
            self.socket.try_clone()
        }
        #[cfg(not(unix))]
        {
            // The server it replaces may hold the port a moment longer; it
            // bound it, as pingora binds, with SO_REUSEADDR, which lets this
            // bind beside it.
            let socket = match self.addr {
                SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
                SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
            };
            socket.set_reuseaddr(true)?;
            socket.bind(self.addr)?;
            socket.listen(1024)?.into_std()
        }
    }
}

/// What serves a gateway in a local run: the stock gateway, with the routes
/// and CORS policy it was started with, or the program of the service that
/// hosts it.
#[derive(Clone, PartialEq)]
enum Served {
    Stock {
        cors: encore_lib::runtimepb::gateway::Cors,
        paths: encore_lib::runtimepb::gateway::Paths,
        csrf: Option<encore_lib::runtimepb::gateway::Csrf>,
        routes: Vec<encore_gateway::Route>,
    },
    Program {
        service: String,
    },
}

/// The run's gateway servers, each ending with how it stopped.
type GatewayTasks = tokio::task::JoinSet<anyhow::Result<GatewayExit>>;

/// How a gateway server stopped, when it did without failing.
#[derive(Debug, PartialEq)]
enum GatewayExit {
    /// The run stopped it, or it stopped on its own — which, before the run
    /// stops, the run takes for a failure.
    Stopped,
    /// A reload retired it, for its replacement or its removal.
    Retired,
}

/// Runs a gateway's server, which a reload may retire by cancelling `retire`.
/// A retired server ends at once, saying so, so the run neither takes it
/// for a failure nor keeps a task for it for the rest of the run.
async fn serve_retirable(
    retire: CancellationToken,
    run: CancellationToken,
    serving: impl std::future::Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<GatewayExit> {
    let result = serving.await;
    if retire.is_cancelled() && !run.is_cancelled() {
        // Its errors in stopping are the old server's, and no concern of
        // the gateway's new one.
        return Ok(GatewayExit::Retired);
    }
    result.map(|()| GatewayExit::Stopped)
}

/// Starts and serves one of the run's API gateways.
///
/// A gateway is the edge a client reaches: it enforces that gateway's CORS
/// policy and forwards to the reverse proxy, which does the routing. A seam
/// like [`ProxyServer`] so tests can run without binding a real server.
#[async_trait]
pub(super) trait GatewayServer: Send + Sync {
    /// Serve the gateway named `name` on `listener`, applying `cors` and
    /// forwarding to the reverse proxy at `upstream`, recording edge spans per
    /// `telemetry`, until `cancel` is fired. Returns once it has stopped; an
    /// error (or returning before `cancel`) ends the run.
    #[allow(clippy::too_many_arguments)]
    async fn serve(
        &self,
        name: String,
        listener: std::net::TcpListener,
        upstream: SocketAddr,
        cors: encore_lib::runtimepb::gateway::Cors,
        paths: encore_lib::runtimepb::gateway::Paths,
        csrf: Option<encore_lib::runtimepb::gateway::Csrf>,
        routes: Vec<encore_gateway::Route>,
        telemetry: encore_gateway::edge::EdgeConfig,
        cancel: CancellationToken,
    ) -> anyhow::Result<()>;

    /// Serve the listener of a gateway that `service` hosts, until `cancel`
    /// is fired, by handing each request to the service's Gateway Program as
    /// the client sent it, starting the program through `resolver` when it is
    /// not running. `events` hears of each request the program is handed.
    /// Returns once it has stopped; an error (or returning before `cancel`)
    /// ends the run.
    async fn serve_program(
        &self,
        service: String,
        listener: std::net::TcpListener,
        resolver: Arc<ProgramResolver>,
        events: mpsc::Sender<ProxyRequestEvent>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()>;
}

/// The default [`GatewayServer`]: the real pingora-backed gateway.
struct PingoraGatewayServer;

#[async_trait]
impl GatewayServer for PingoraGatewayServer {
    async fn serve(
        &self,
        name: String,
        listener: std::net::TcpListener,
        upstream: SocketAddr,
        cors: encore_lib::runtimepb::gateway::Cors,
        paths: encore_lib::runtimepb::gateway::Paths,
        csrf: Option<encore_lib::runtimepb::gateway::Csrf>,
        routes: Vec<encore_gateway::Route>,
        telemetry: encore_gateway::edge::EdgeConfig,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        // Bridge the run's cancellation to pingora's drain channel, as the
        // reverse proxy does.
        let (tx, rx) = watch::channel(false);
        let bridge = tokio::spawn(async move {
            cancel.cancelled().await;
            let _ = tx.send(true);
        });
        let (gateway, conflicts) = encore_gateway::Gateway::new(
            name,
            Some(&cors),
            // The run has no endpoint-schema view, so no schema-derived
            // headers; a declared policy's own lists carry what it needs.
            encore_gateway::MetaHeaders::none(),
            &routes,
            encore_gateway::Upstream {
                addr: upstream,
                host: Some("127.0.0.1".to_string()),
                tls: false,
            },
        )?;
        let gateway = gateway
            .with_paths(encore_gateway::PathPolicy::from_proto(Some(&paths)))
            .with_csrf(encore_gateway::CsrfPolicy::from_proto(csrf.as_ref())?);
        // The parser diagnoses route conflicts (ENC0029), so reaching here with
        // any is unexpected; log rather than fail a run that is otherwise fine.
        for conflict in conflicts {
            tracing::warn!("gateway route conflict: {conflict}");
        }
        let edge = telemetry.start(&tokio::runtime::Handle::current());
        let result = gateway
            .with_telemetry(edge.clone())
            .serve_listener(listener, rx)
            .await;
        bridge.abort();
        // The edge spans still queued, bounded as the container gateway's.
        edge.shutdown().await;
        result?;
        Ok(())
    }

    /// The local counterpart of the Supervisor's Front: a run proxy for the
    /// one service, which starts the program on demand as the run proxy
    /// starts any service. It records nothing: the program is the gateway,
    /// and records the edge span and checks propagation as the daemon's own
    /// gateways do, so the request feed sees its requests as theirs, when it
    /// forwards them to the run proxy.
    async fn serve_program(
        &self,
        service: String,
        listener: std::net::TcpListener,
        resolver: Arc<ProgramResolver>,
        events: mpsc::Sender<ProxyRequestEvent>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let (tx, rx) = watch::channel(false);
        let bridge = tokio::spawn(async move {
            cancel.cancelled().await;
            let _ = tx.send(true);
        });
        let result = Proxy::new_with_events(resolver, events)
            .for_service(service)
            .serve_listener(listener, rx)
            .await;
        bridge.abort();
        result?;
        Ok(())
    }
}

/// Records under the daemon's identity, with credentials retained locally.
fn in_daemon(mut config: encore_gateway::edge::EdgeConfig) -> encore_gateway::edge::EdgeConfig {
    let identity = crate::daemon::telemetry_resource();
    config.resource.service_name = identity.service_name;
    config.resource.instance_id = identity.instance_id;
    config.credentials = encore_gateway::edge::Credentials::Recorded;
    config
}

/// The runtime paths policy for `gateway`, defaulting to `reject` when absent.
fn gateway_paths(gateway: Option<&ir::Gateway>) -> encore_lib::runtimepb::gateway::Paths {
    use encore_lib::runtimepb::gateway::paths::Action;
    let map = |a: ir::PathAction| match a {
        ir::PathAction::Reject => Action::Reject as i32,
        ir::PathAction::Normalize => Action::Normalize as i32,
    };
    let policy = gateway.map(ir::Gateway::paths_policy).unwrap_or_default();
    encore_lib::runtimepb::gateway::Paths {
        encoded_slashes: map(policy.encoded_slashes),
        duplicate_slashes: map(policy.duplicate_slashes),
    }
}

/// A stand-in [`GatewayServer`] for tests: serves nothing.
#[cfg(test)]
struct NoopGateway;

/// Holds a gateway's port as [`PingoraGatewayServer`] does while it serves:
/// on Unix by the socket it is handed; elsewhere, where pingora can't take
/// one and binds the address again with `SO_REUSEADDR`, by a socket bound
/// so. A stand-in that kept the socket it was handed would hold the port
/// against the one [`KeptSocket::reopen`] binds for the next server, which
/// Windows refuses (`WSAEACCES`) though it lets two `SO_REUSEADDR` sockets
/// share it.
#[cfg(test)]
fn hold_as_served(listener: std::net::TcpListener) -> std::io::Result<std::net::TcpListener> {
    #[cfg(unix)]
    {
        Ok(listener)
    }
    #[cfg(not(unix))]
    {
        let addr = listener.local_addr()?;
        drop(listener);
        let socket = match addr {
            SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
            SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
        };
        socket.set_reuseaddr(true)?;
        socket.bind(addr)?;
        socket.listen(1024)?.into_std()
    }
}

#[cfg(test)]
#[async_trait]
impl GatewayServer for NoopGateway {
    async fn serve(
        &self,
        _name: String,
        listener: std::net::TcpListener,
        _upstream: SocketAddr,
        _cors: encore_lib::runtimepb::gateway::Cors,
        _paths: encore_lib::runtimepb::gateway::Paths,
        _csrf: Option<encore_lib::runtimepb::gateway::Csrf>,
        _routes: Vec<encore_gateway::Route>,
        _telemetry: encore_gateway::edge::EdgeConfig,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let _held = hold_as_served(listener)?;
        cancel.cancelled().await;
        Ok(())
    }

    async fn serve_program(
        &self,
        _service: String,
        listener: std::net::TcpListener,
        _resolver: Arc<ProgramResolver>,
        _events: mpsc::Sender<ProxyRequestEvent>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let _held = hold_as_served(listener)?;
        cancel.cancelled().await;
        Ok(())
    }
}

/// A stand-in [`GatewayServer`] for tests that binds nothing, and records
/// each stock gateway it is asked to serve: its name, the origins its CORS
/// policy allows with credentials, and how many routes it has.
#[cfg(test)]
#[derive(Default)]
struct RecordingGateway {
    served: std::sync::Mutex<Vec<(String, Vec<String>, usize)>>,
}

#[cfg(test)]
impl RecordingGateway {
    fn served(&self) -> Vec<(String, Vec<String>, usize)> {
        self.served.lock().unwrap().clone()
    }
}

#[cfg(test)]
#[async_trait]
impl GatewayServer for RecordingGateway {
    async fn serve(
        &self,
        name: String,
        listener: std::net::TcpListener,
        _upstream: SocketAddr,
        cors: encore_lib::runtimepb::gateway::Cors,
        _paths: encore_lib::runtimepb::gateway::Paths,
        _csrf: Option<encore_lib::runtimepb::gateway::Csrf>,
        routes: Vec<encore_gateway::Route>,
        _telemetry: encore_gateway::edge::EdgeConfig,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        use encore_lib::runtimepb::gateway::cors::AllowedOriginsWithCredentials;
        let _held = hold_as_served(listener)?;
        let origins = match cors.allowed_origins_with_credentials {
            Some(AllowedOriginsWithCredentials::AllowedOrigins(origins)) => origins.allowed_origins,
            _ => Vec::new(),
        };
        self.served
            .lock()
            .unwrap()
            .push((name, origins, routes.len()));
        cancel.cancelled().await;
        Ok(())
    }

    async fn serve_program(
        &self,
        _service: String,
        listener: std::net::TcpListener,
        _resolver: Arc<ProgramResolver>,
        _events: mpsc::Sender<ProxyRequestEvent>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let _held = hold_as_served(listener)?;
        cancel.cancelled().await;
        Ok(())
    }
}

/// A stand-in [`ProxyServer`] for tests: binds nothing and just stays "serving"
/// until the run is cancelled, so a run can be exercised without a real proxy.
#[cfg(test)]
struct NoopProxy;

#[cfg(test)]
#[async_trait]
impl ProxyServer for NoopProxy {
    async fn serve(
        &self,
        _listener: std::net::TcpListener,
        _calls: std::net::TcpListener,
        _resolver: Arc<ControllerResolver>,
        _app: Arc<AppPort>,
        cancel: CancellationToken,
        _events: mpsc::Sender<ProxyRequestEvent>,
        _tracing: CallTracing,
        _listeners_closed: Option<oneshot::Sender<()>>,
    ) -> anyhow::Result<()> {
        cancel.cancelled().await;
        Ok(())
    }
}

/// The [`UpstreamResolver`] the proxy uses. It forwards each resolution to the
/// driver task as a [`Control::EnsureService`] and awaits the reply, so the
/// driver remains the sole owner of the run.
///
/// It holds a [`WeakSender`](mpsc::WeakSender) so the running proxy does not keep
/// the run alive: once the [`RunHandle`](super::RunHandle) is dropped the control
/// channel closes, the driver stops, and resolves then fail with
/// [`ResolveError::Shutdown`].
pub(super) struct ControllerResolver {
    ctrl: mpsc::WeakSender<Control>,
}

#[async_trait]
impl UpstreamResolver for ControllerResolver {
    async fn resolve(&self, service: &str) -> Result<Upstream, ResolveError> {
        self.ensure(service, StartCause::other("request")).await
    }

    async fn resolve_for(&self, service: &str, request_id: u64) -> Result<Upstream, ResolveError> {
        self.ensure(service, StartCause::Request(request_id)).await
    }
}

impl ControllerResolver {
    async fn ensure(&self, service: &str, cause: StartCause) -> Result<Upstream, ResolveError> {
        let ctrl = self.ctrl.upgrade().ok_or(ResolveError::Shutdown)?;
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::EnsureService(service.to_string(), cause, tx))
            .await
            .map_err(|_| ResolveError::Shutdown)?;
        rx.await.map_err(|_| ResolveError::Shutdown)?
    }
}

/// The [`UpstreamResolver`] a service-hosted gateway's listener hands its
/// requests to the Gateway Program with: a [`ControllerResolver`] whose starts
/// are for a request to the gateway. Not for one of the request feed's
/// requests: the listener reports none, and the ids of its requests are not
/// the run proxy's.
pub(super) struct ProgramResolver {
    controller: ControllerResolver,
    /// Why the program is started: a request to the gateway.
    cause: StartCause,
    /// The gateway the listener serves.
    gateway: String,
    /// Which service hosts each gateway now.
    hosted: HostedGateways,
}

impl ProgramResolver {
    fn new(ctrl: mpsc::WeakSender<Control>, gateway: &str, hosted: HostedGateways) -> Self {
        ProgramResolver {
            controller: ControllerResolver { ctrl },
            cause: StartCause::Other(format!("request to gateway {gateway}")),
            gateway: gateway.to_string(),
            hosted,
        }
    }
}

#[async_trait]
impl UpstreamResolver for ProgramResolver {
    async fn resolve(&self, service: &str) -> Result<Upstream, ResolveError> {
        // Fail closed: a service that no longer hosts the gateway would
        // serve its requests without the gateway's routes or Middleware.
        if !self.hosted.hosts(service, &self.gateway) {
            return Err(ResolveError::UnknownService(format!(
                "{service}, which no longer hosts gateway {} (restart the run to serve it again)",
                self.gateway
            )));
        }
        self.controller.ensure(service, self.cause.clone()).await
    }
}

/// Which service hosts each service-hosted gateway, as of the run's last
/// parse, shared with the gateways' listeners.
#[derive(Clone, Default)]
pub(super) struct HostedGateways(Arc<std::sync::RwLock<BTreeMap<String, String>>>);

impl HostedGateways {
    fn set(&self, gateways: &[ir::Gateway]) {
        let hosted = gateways
            .iter()
            .filter_map(|gw| match &gw.host {
                ir::GatewayHost::Service(service) => Some((gw.name.clone(), service.clone())),
                ir::GatewayHost::Stock => None,
            })
            .collect();
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = hosted;
    }

    fn hosts(&self, service: &str, gateway: &str) -> bool {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(gateway)
            .is_some_and(|s| s == service)
    }
}

#[cfg(test)]
mod hosted_gateways_tests {
    use super::*;

    fn gateway(name: &str, host: ir::GatewayHost) -> ir::Gateway {
        ir::Gateway {
            name: name.into(),
            cors: None,
            paths: None,
            csrf: None,
            root_dir: name.into(),
            host,
            expose: Vec::new(),
            frontends: Vec::new(),
            tags: Default::default(),
            domain: None,
        }
    }

    #[test]
    fn a_gateway_no_longer_hosted_is_refused() {
        let hosted = HostedGateways::default();
        hosted.set(&[gateway("edge", ir::GatewayHost::Service("edge".into()))]);
        assert!(hosted.hosts("edge", "edge"));
        // The service drops its gateway section.
        hosted.set(&[]);
        assert!(!hosted.hosts("edge", "edge"));
        // Or another service hosts it now.
        hosted.set(&[gateway("edge", ir::GatewayHost::Service("other".into()))]);
        assert!(!hosted.hosts("edge", "edge"));
    }
}

/// The [`DatabaseResolver`] the database proxy uses, the SQL analogue of
/// [`ControllerResolver`]. It forwards each resolution to the driver task as a
/// [`Control::EnsureDatabase`] and awaits the reply, so the driver stays the sole
/// owner of the run. It holds a [`WeakSender`](mpsc::WeakSender) so the running
/// proxy doesn't keep the run alive: once the run ends the resolve fails with
/// [`DbResolveError::Shutdown`].
pub(super) struct DbControllerResolver {
    ctrl: mpsc::WeakSender<Control>,
    /// The run's cluster, claimed as in use for as long as each connection
    /// the proxy routes to it stays open: a service with a connection pooled
    /// is a reason not to stop Postgres, however quiet the app is.
    claim: proxy::ClusterClaim,
}

#[async_trait]
impl DatabaseResolver for DbControllerResolver {
    async fn resolve(&self, database: &str, user: &str) -> Result<DatabaseBackend, DbResolveError> {
        let ctrl = self.ctrl.upgrade().ok_or(DbResolveError::Shutdown)?;
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::EnsureDatabase(
            database.to_string(),
            Some(user.to_string()),
            tx,
        ))
        .await
        .map_err(|_| DbResolveError::Shutdown)?;
        let backend = rx.await.map_err(|_| DbResolveError::Shutdown)??;
        // Called on the connection's own task, so the hold lasts as long as
        // the connection does.
        proxy::hold_for_connection(
            crate::daemon::infra::postgres::usage::ClusterUsage::global()
                .hold(&self.claim.id, &self.claim.driver),
        );
        Ok(backend)
    }
}

/// Starts and serves the run's database proxy.
///
/// The SQL analogue of [`ProxyServer`]: the default [`PatchedDbProxyServer`] runs
/// the patched-`tokio-postgres` proxy, and tests substitute a stand-in so they
/// don't bind a real server.
#[async_trait]
pub(super) trait DbProxyServer: Send + Sync {
    /// Serve the database proxy on `listener`, resolving each connection's
    /// database through `resolver` (starting it on demand), until `cancel` is
    /// fired. Returns once the proxy has stopped; an error (or returning
    /// before `cancel`) ends the run.
    async fn serve(
        &self,
        listener: std::net::TcpListener,
        resolver: Arc<dyn DatabaseResolver>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()>;
}

/// The default [`DbProxyServer`]: the real Postgres wire-protocol proxy from the
/// patched `tokio-postgres` (see [`proxy::serve`]).
struct PatchedDbProxyServer;

#[async_trait]
impl DbProxyServer for PatchedDbProxyServer {
    async fn serve(
        &self,
        listener: std::net::TcpListener,
        resolver: Arc<dyn DatabaseResolver>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        // Tokio's runtime takes it as it would a socket of its own: one that
        // does not block.
        listener
            .set_nonblocking(true)
            .context("failed to adopt database proxy listener")?;
        let listener =
            TcpListener::from_std(listener).context("failed to adopt database proxy listener")?;
        // Runs the accept loop until `cancel` fires.
        proxy::serve(listener, ResolverBouncer { resolver }, cancel).await;
        Ok(())
    }
}

/// A stand-in [`DbProxyServer`] for tests: binds nothing and just stays "serving"
/// until the run is cancelled.
#[cfg(test)]
struct NoopDbProxy;

#[cfg(test)]
#[async_trait]
impl DbProxyServer for NoopDbProxy {
    async fn serve(
        &self,
        _listener: std::net::TcpListener,
        _resolver: Arc<dyn DatabaseResolver>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        cancel.cancelled().await;
        Ok(())
    }
}

/// Spawns the run state machine on a background task.
///
/// `app_root` is the application directory the [`Control::Parse`] step parses.
/// The run's service proxy and API gateways listen where `listen_plan` says —
/// the user-facing addresses: the proxy on the base address, the gateways on
/// the ports after it, forwarding to the proxy. Both start with the run, and a
/// failure to start either ends it. `service_set`, when set,
/// selects services to start eagerly once the app is parsed. Returns the
/// receiving end of the output channel (status lines, forwarded process output,
/// and the final exit code) and a control sender for talking to the driver task.
pub(super) fn spawn(
    params: super::StartParams,
    kept_up: super::KeptUp,
) -> (
    mpsc::Receiver<Result<RunMessage, Status>>,
    mpsc::Sender<Control>,
) {
    let super::StartParams {
        infra,
        app_root,
        mode,
        dashboard,
        service_set,
        color,
        watch,
        listen_plan,
        resource_bindings,
        sampling,
        frontend_ports,
        env,
        secrets,
        frontends,
        idle,
        parse,
        app_port,
    } = params;
    // The reverse proxy doubles as the app port — every service, gateway and
    // frontend by name, and `/<service>/<path>` reaching `<path>` on that
    // service — so it binds the run's base address: the session's, bound
    // when it opened, if it has one. An OS-assigned port is picked here
    // rather than at bind time, because the dashboard is told the address
    // before the proxy starts.
    let proxy_addr = match app_port {
        Some(listener) => Listen::Bound(listener),
        None => Listen::early(listen_plan.app_addr()),
    };
    // Surfaces' fallback ports follow the app port's; where the OS picked
    // that, the OS picks theirs too.
    let fronts_after = listen_plan.app_addr().port();
    spawn_inner(SpawnParams {
        kept_up,
        secrets,
        infra,
        app_root,
        mode,
        readier: Arc::new(ManagerReadier),
        gateway: Arc::new(PingoraGatewayServer),
        proxy_addr,
        listen_plan,
        proxy: Arc::new(PingoraProxyServer),
        db_proxy: Arc::new(PatchedDbProxyServer),
        // The database proxy listens on its own freshly allocated localhost port,
        // like the reverse proxy. Services are pointed at it (see the runtime
        // config in `stub`) so their SQL connections start the database on demand.
        db_proxy_addr: Listen::early(SocketAddr::from(([127, 0, 0, 1], 0))),
        dashboard,
        meta: None,
        parse,
        service_set,
        color,
        watch,
        resource_bindings,
        sampling,
        frontend_ports,
        env,
        frontends,
        idle,
        fronts_after,
    })
}

/// Inputs for [`spawn_inner`]. `meta`, when set, pre-seeds the run's metadata
/// (so tests can declare known services without parsing a real app, which the
/// milestone-1 parser cannot yet produce).
struct SpawnParams {
    /// Where the run says what each client keeps up, for the workspace to list.
    kept_up: super::KeptUp,
    infra: InfraManager,
    app_root: PathBuf,
    /// Which of the checkout's runs this is.
    mode: super::Mode,
    /// Supplies the secret values Encore Cloud shares, and keeps this app's copy
    /// current while the run lives.
    secrets: Arc<crate::daemon::secrets::SecretManager>,
    readier: Arc<dyn ServiceReadier>,
    /// How the API gateways are run.
    gateway: Arc<dyn GatewayServer>,
    /// Where the app's gateways bind. A plan rather than addresses because the
    /// gateway set is only known once the app has been parsed.
    listen_plan: ListenPlan,
    proxy: Arc<dyn ProxyServer>,
    /// Where the reverse proxy listens: the run's base address, where it is
    /// also the user-facing service proxy.
    proxy_addr: Listen,
    db_proxy: Arc<dyn DbProxyServer>,
    /// Where the database proxy listens. Allocated like `proxy_addr`; tests pass
    /// a port-0 address (with a `NoopDbProxy`) to avoid binding a real port.
    db_proxy_addr: Listen,
    /// The daemon-global dev dashboard the run registers with, or `None` to not
    /// surface this run (tests).
    dashboard: Option<Dashboard>,
    meta: Option<AppProto>,
    /// The checkout's parse, which the run follows. `None` starts one of the
    /// run's own when it opens.
    parse: Option<Arc<Parse>>,
    service_set: Option<svcset::Expr>,
    color: bool,
    /// Whether the source is watched: whether a parse of the run's own
    /// watches it, and what the run tells its clients.
    watch: bool,
    /// Resource overrides re-mapping infrastructure to external providers, from
    /// the app's `[resources.*]` config. Empty when nothing is remapped.
    resource_bindings: Arc<ResourceBindings>,
    /// Head sampling for services.
    sampling: super::telemetry::RunSampling,
    /// Persisted stable ports for the app's frontends (see [`super::ports`]).
    frontend_ports: Arc<dyn FrontendPortStore>,
    /// The environment every process the run starts begins from — the
    /// requesting CLI's, not this daemon's. `None` inherits the daemon's.
    env: Option<Arc<BTreeMap<String, String>>>,
    /// Whether the run itself keeps the frontends up, from its first parse
    /// until it ends. `service_set` is likewise the run's own to keep up.
    frontends: bool,
    /// How long a service nothing has needed, and no client keeps up, is left
    /// running. `None` never stops one.
    idle: Option<std::time::Duration>,
    /// The port the surfaces' fallback ports are looked for after (see
    /// [`Run::stable_frontend_port`]); 0 has the OS pick them.
    fronts_after: u16,
}

/// Shared constructor for the spawn helpers.
fn spawn_inner(
    params: SpawnParams,
) -> (
    mpsc::Receiver<Result<RunMessage, Status>>,
    mpsc::Sender<Control>,
) {
    let SpawnParams {
        kept_up,
        infra,
        app_root,
        mode,
        secrets: secret_manager,
        readier,
        gateway,
        listen_plan,
        proxy,
        proxy_addr,
        db_proxy,
        db_proxy_addr,
        dashboard,
        meta,
        parse,
        service_set,
        color,
        watch,
        resource_bindings,
        sampling,
        frontend_ports,
        env,
        frontends,
        idle,
        fronts_after,
    } = params;
    // The addresses are what is told; the sockets, the servers' to serve on.
    let (proxy_addr, proxy_listener) = proxy_addr.split();
    let (db_proxy_addr, db_proxy_listener) = db_proxy_addr.split();
    // Every run has its own, on loopback whatever the app port binds: the
    // services and gateways that call through it are on this machine.
    let (calls_addr, calls_listener) = Listen::early(SocketAddr::from(([127, 0, 0, 1], 0))).split();

    let (out_tx, out_rx) = mpsc::channel(64);
    let (ctrl_tx, ctrl_rx) = mpsc::channel(8);

    // A test session's stores are its own, in a directory that goes with
    // it; a run's are the namespace's. Without the directory the session
    // fails as it starts: on the namespace's stores it would read and write
    // the data the app has under `encore run`.
    let session_dir = match mode {
        super::Mode::Run => None,
        super::Mode::Test => match tempfile::Builder::new()
            .prefix("encore-test-session-")
            .tempdir()
        {
            Ok(dir) => Some(dir),
            Err(err) => {
                let out = OutputSink::new(out_tx);
                tokio::spawn(async move {
                    let err = anyhow::Error::new(err)
                        .context("failed to create test session data directory");
                    out.status(format!("run failed: {err:#}")).await;
                    out.exit(1).await;
                });
                return (out_rx, ctrl_tx);
            }
        },
    };

    // Process output goes to files the run's log collector reads. Without the
    // directory the run fails as it starts.
    let tails = Tails::default();
    let logs = match RunLogs::start(out_tx.clone(), tails.clone()) {
        Ok(logs) => logs,
        Err(err) => {
            let out = OutputSink::new(out_tx);
            tokio::spawn(async move {
                let err = anyhow::Error::new(err).context("failed to create process log directory");
                out.status(format!("run failed: {err}")).await;
                out.exit(1).await;
            });
            return (out_rx, ctrl_tx);
        }
    };
    // The process manager owns all service processes. Its event stream carries
    // their lifecycle and their builds' output, forwarded to the client.
    // `Lossless` never drops a line of build output.
    let (manager, events) = Manager::with_events(
        BTreeMap::new(),
        SupervisorConfig {
            output_backpressure: OutputBackpressure::Lossless,
            ..SupervisorConfig::new(logs.process_logs())
        },
    );
    // The shared infra outputs, so `forward_events` can attach connection
    // details when a resource activates. Cloned into the forwarder; moved into
    // the run below.
    let outputs = resources::shared_outputs();
    let facts = UnitFacts::default();
    let sync = logs.sync();
    tokio::spawn(forward_events(
        events,
        out_tx.clone(),
        outputs.clone(),
        facts.clone(),
        sync.clone(),
        tails.clone(),
        ctrl_tx.downgrade(),
    ));

    // A stable, human-readable app name from the application directory, used for
    // the runtime config environment.
    let app_name = namespace::app_dir_name(&app_root);

    // The (app, namespace) key the local infra is isolated by. A missing/invalid
    // manifest falls back to defaults (an unlinked app keyed by its directory
    // name, in the default namespace), preserving the previous behaviour for apps
    // without an `encore.app.json`.
    let identity = crate::daemon::app_registry::identify(&app_root);
    let cluster_id = identity.cluster(mode.cluster_type());

    let data = resources::RunData {
        resource_bindings: resource_bindings.clone(),
        ..match &session_dir {
            Some(dir) => resources::RunData::of_test_session(&cluster_id, dir.path()),
            None => resources::RunData::of_namespace(&cluster_id),
        }
    };

    let secrets = Arc::new(match mode {
        super::Mode::Run => {
            crate::daemon::secrets::SecretsForRun::new(app_root.clone(), secret_manager)
        }
        super::Mode::Test => crate::daemon::secrets::SecretsForRun::for_test_session(
            app_root.clone(),
            secret_manager,
        ),
    });
    // Each of a checkout's runs keeps a live file of its own: their configs
    // are resolved for different environments.
    let configs = Arc::new(match mode {
        super::Mode::Run => crate::daemon::config::ConfigsForRun::new(&app_root),
        super::Mode::Test => crate::daemon::config::ConfigsForRun::with_live_path(
            crate::daemon::config::live_path(&app_root).with_extension("test.json"),
        ),
    });

    // Where the daemon-global dashboard shows this workspace, if one is wired
    // in. Named by its ref, whose app id is the one the dashboard lists apps
    // by: the Encore Cloud id when linked, not the storage key the cluster is
    // named by.
    let dashboard_url = dashboard
        .as_ref()
        .map(|dash| dash.workspace_url(&identity.app_ref()));

    let own_pin = (service_set.is_some() || frontends).then(|| Pin {
        expr: service_set,
        services: Default::default(),
        frontends,
    });
    // The app port's routing: a frontend it is asked for is started as its
    // front starts it, and counted in the activity its front counts in.
    let frontend_activity = Activity::default();
    let app_port = {
        let ctrl = ctrl_tx.downgrade();
        let resolver = move |name: &str| -> Arc<dyn super::front::FrontResolver> {
            Arc::new(FrontendResolver {
                ctrl: ctrl.clone(),
                name: name.to_string(),
            })
        };
        // Weak: the run's output ends when the run does, whoever still holds
        // the app port.
        let notices = out_tx.downgrade();
        let say = move |line: String| {
            if let Some(tx) = notices.upgrade() {
                tokio::spawn(async move { OutputSink::new(tx).notice(line).await });
            }
        };
        Arc::new(AppPort::new(
            Arc::new(resolver),
            frontend_activity.clone(),
            Arc::new(say),
        ))
    };
    let binaries = encore_lib::paths::cache_dir()
        .and_then(|cache| bins::BinRoot::new(&cache, &app_root, mode));
    let mut run = Run {
        app_root,
        mode,
        data,
        session_dir,
        binaries,
        color,
        watch,
        parse,
        follower: None,
        services: Vec::new(),
        launch_envs: HashMap::new(),
        last_fingerprints: Fingerprints::default(),
        last_frontends: Vec::new(),
        last_gateways: Vec::new(),
        hosted_gateways: HostedGateways::default(),
        gateways_changed: false,
        last_default_gateway: None,
        last_routes: Default::default(),
        handed_routes: Default::default(),
        meta: meta.map(Arc::new),
        manager,
        units: BTreeMap::new(),
        addrs: HashMap::new(),
        frontend_serving: HashMap::new(),
        frontend_ready_timeout: super::frontend::READY_TIMEOUT,
        frontend_starts: HashMap::new(),
        fronts: HashMap::new(),
        frontend_activity,
        ready: HashSet::new(),
        starting: HashMap::new(),
        start_failures: HashMap::new(),
        restart_when_up: HashSet::new(),
        starts: 0,
        db_backends: HashMap::new(),
        starting_dbs: HashMap::new(),
        db_migrations_dirs: HashMap::new(),
        infra,
        outputs,
        facts,
        builds: HashMap::new(),
        attempts: 0,
        candidates: HashMap::new(),
        down_early: HashSet::new(),
        failed_rebuilds: HashSet::new(),
        failed_at: HashMap::new(),
        built: HashMap::new(),
        worker_builds: HashMap::new(),
        worker_starts: HashMap::new(),
        worker_rebuilds: HashSet::new(),
        stopped_workers: HashSet::new(),
        stale: Vec::new(),
        ready_secrets: HashMap::new(),
        ready_databases: HashMap::new(),
        rebuild_waiters: Vec::new(),
        pending_frontends: None,
        rebuilt_frontends: Vec::new(),
        clients: BTreeMap::new(),
        kept_up,
        own_pin,
        activity: Activity::default(),
        deliveries: HashMap::new(),
        next_delivery_id: FIRST_DELIVERY_ID,
        idle,
        reload_seq: 0,
        db_started: HashMap::new(),
        db_shown: HashMap::new(),
        db_pending: HashMap::new(),
        db_check_seq: 0,
        db_checking: HashMap::new(),
        db_failures: HashMap::new(),
        db_failed: HashMap::new(),
        ch: ch::ChState::default(),
        parse_error: None,
        policy_report: RunPolicyReport::default(),
        serving: false,
        started: false,
        serve_wanted: false,
        namespace_use: None,
        parse_failure: None,
        config_problem: false,
        app_name,
        cluster_id,
        resource_bindings,
        warned_unordered: BTreeSet::new(),
        sampling,
        redact: false,
        secrets,
        configs,
        frontend_ports,
        env,
        infra_installed: false,
        logs: Some(logs),
        tails,
        sync,
        out: OutputSink::new(out_tx),
        fences: 0,
        ctrl_self: ctrl_tx.downgrade(),
        readier,
        cancel: CancellationToken::new(),
        components_feed: None,
        gateway,
        listen_plan,
        gateways: BTreeMap::new(),
        call_tracing: CallTracing::default(),
        process_metrics: None,
        default_gateway: None,
        proxy,
        proxy_listeners_closed: None,
        proxy_addr,
        proxy_listener,
        db_proxy,
        db_proxy_addr,
        db_proxy_listener,
        calls_addr,
        calls_listener,
        dashboard_url,
        app_port,
        fronts_after,
    };
    // The routes of the metadata it starts with, if any, until a parse.
    if let Some(routes) = run.meta.as_deref().map(meta_routes) {
        run.take_routes(routes);
    }

    tokio::spawn(drive(run, ctrl_rx));

    (out_rx, ctrl_tx)
}

/// A secret manager that contacts nothing, for tests.
///
/// A test must never reach the platform, and a test app has no cloud id to fetch
/// with anyway — so a run spawned this way warns that it is logged out and
/// resolves secret values from `secrets.user.toml` alone.
#[cfg(test)]
fn offline_secrets() -> Arc<crate::daemon::secrets::SecretManager> {
    Arc::new(crate::daemon::secrets::SecretManager::offline())
}

/// A localhost address with an OS-assigned port, for tests that don't route
/// through the proxy.
#[cfg(test)]
fn test_proxy_addr() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

/// A listen plan binding loopback with OS-assigned ports, for tests that don't
/// serve a real gateway.
#[cfg(test)]
fn test_listen_plan() -> ListenPlan {
    ListenPlan {
        base_addr: test_proxy_addr(),
    }
}

/// Like [`spawn`], but with a stand-in proxy (so no real server is bound).
/// Test-only.
#[cfg(test)]
pub(super) fn spawn_for_test(
    infra: InfraManager,
    app_root: PathBuf,
) -> (
    mpsc::Receiver<Result<RunMessage, Status>>,
    mpsc::Sender<Control>,
) {
    spawn_inner(SpawnParams {
        mode: Default::default(),
        kept_up: Default::default(),
        secrets: offline_secrets(),
        infra,
        app_root,
        readier: Arc::new(ManagerReadier),
        gateway: Arc::new(NoopGateway),
        listen_plan: test_listen_plan(),
        proxy: Arc::new(NoopProxy),
        proxy_addr: test_proxy_addr().into(),
        db_proxy: Arc::new(NoopDbProxy),
        db_proxy_addr: test_proxy_addr().into(),
        dashboard: None,
        meta: None,
        parse: None,
        service_set: None,
        color: false,
        watch: false,
        resource_bindings: Arc::new(ResourceBindings::default()),
        sampling: Default::default(),
        frontend_ports: Arc::new(super::ports::NoopFrontendPorts),
        env: None,
        frontends: true,
        idle: None,
        fronts_after: 0,
    })
}

/// Like [`spawn_for_test`], but with an explicit service readier and metadata
/// pre-seeded instead of parsing a real app. Test-only.
#[cfg(test)]
pub(super) fn spawn_with_meta(
    infra: InfraManager,
    readier: Arc<dyn ServiceReadier>,
    meta: AppProto,
) -> (
    mpsc::Receiver<Result<RunMessage, Status>>,
    mpsc::Sender<Control>,
) {
    spawn_with_meta_and_idle(infra, readier, meta, None)
}

/// Like [`spawn_with_meta`], stopping services idle for `idle`. Test-only.
#[cfg(test)]
pub(super) fn spawn_with_meta_and_idle(
    infra: InfraManager,
    readier: Arc<dyn ServiceReadier>,
    meta: AppProto,
    idle: Option<std::time::Duration>,
) -> (
    mpsc::Receiver<Result<RunMessage, Status>>,
    mpsc::Sender<Control>,
) {
    // An app of the run's own: the local infra's stores (the Pub/Sub
    // broker's database, say) are kept by the app's directory name, and an
    // app with none shares them, as `app`, with every other run here and
    // with the tests running beside it in other processes.
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let app_root = std::env::temp_dir().join(format!(
        "encore_meta_{}_{}",
        std::process::id(),
        RUNS.fetch_add(1, Ordering::Relaxed)
    ));
    spawn_inner(SpawnParams {
        mode: Default::default(),
        kept_up: Default::default(),
        secrets: offline_secrets(),
        infra,
        app_root,
        readier,
        gateway: Arc::new(NoopGateway),
        listen_plan: test_listen_plan(),
        proxy: Arc::new(NoopProxy),
        proxy_addr: test_proxy_addr().into(),
        db_proxy: Arc::new(NoopDbProxy),
        db_proxy_addr: test_proxy_addr().into(),
        dashboard: None,
        meta: Some(meta),
        parse: None,
        service_set: None,
        color: false,
        watch: false,
        resource_bindings: Arc::new(ResourceBindings::default()),
        sampling: Default::default(),
        frontend_ports: Arc::new(super::ports::NoopFrontendPorts),
        env: None,
        frontends: true,
        idle,
        fronts_after: 0,
    })
}

/// How many request events a proxy holds for the daemon before its requests
/// wait for room (see [`Proxy::new_with_events`]). The tasks that take them
/// do no more than count each and queue it, so only a daemon too busy to run
/// them fills this.
const PROXY_EVENTS: usize = 1024;

/// How many request events the request feed queues before it leaves new
/// requests out of it. The feed waits for the lines a request's service
/// printed before it reports the request's end, and for room on the run's
/// output stream, which a slow client holds up: under a flood of requests it
/// falls behind, and what waits for it would otherwise grow for as long as
/// the run lasts.
const REQUEST_FEED_QUEUE: usize = 1024;

/// Forwards the proxy's request events to the run's output stream as request
/// events, counting each service's requests in flight in `activity`. A
/// request's end waits for the lines its service printed before.
///
/// Each event is counted as it comes, so the feed falling behind never holds
/// up `activity` or the proxy. The feed is queued for [`feed_requests`], up
/// to [`REQUEST_FEED_QUEUE`] events: a request that starts while the queue is
/// full is left out of the feed, its end with it, and counted. A request
/// whose start is queued always has its end queued, so the feed holds whole
/// requests, and the queue goes over by at most the requests in flight.
async fn forward_requests(
    mut ev_rx: mpsc::Receiver<ProxyRequestEvent>,
    out: OutputSink,
    activity: Activity,
    sync: LogSync,
) {
    let queued = Arc::new(AtomicUsize::new(0));
    let (feed_tx, feed_rx) = mpsc::unbounded_channel();
    let feed = tokio::spawn(feed_requests(feed_rx, queued.clone(), out, sync));
    // Which service each request in flight went to, to count it out
    // again when it ends.
    let mut in_flight: HashMap<u64, String> = HashMap::new();
    // The requests in flight whose start is in the feed.
    let mut fed: HashSet<u64> = HashSet::new();
    let mut left_out: u64 = 0;
    while let Some(ev) = ev_rx.recv().await {
        count_activity(&activity, &mut in_flight, &ev);
        let room = queued.load(Ordering::Relaxed) < REQUEST_FEED_QUEUE;
        let admit = match &ev {
            ProxyRequestEvent::Started { id, .. } => room && fed.insert(*id),
            ProxyRequestEvent::Ended { id, .. } => fed.remove(id),
            ProxyRequestEvent::PropagationBroken { .. } => room,
        };
        if !admit {
            // An end left out is that of a request already counted.
            if !matches!(ev, ProxyRequestEvent::Ended { .. }) {
                left_out += 1;
                if left_out.is_power_of_two() {
                    tracing::warn!(
                        left_out,
                        "the request feed is behind; left {left_out} requests out of it so far"
                    );
                }
            }
            continue;
        }
        queued.fetch_add(1, Ordering::Relaxed);
        if feed_tx.send(ev).is_err() {
            break;
        }
    }
    drop(feed_tx);
    let _ = feed.await;
}

/// Streams the request events [`forward_requests`] queues to the run's
/// output, taking all that has queued up at once: one wait for the lines the
/// services printed covers every end taken with it, since each was reported
/// before the wait began.
async fn feed_requests(
    mut feed: mpsc::UnboundedReceiver<ProxyRequestEvent>,
    queued: Arc<AtomicUsize>,
    out: OutputSink,
    sync: LogSync,
) {
    let mut batch = Vec::new();
    while feed.recv_many(&mut batch, REQUEST_FEED_QUEUE).await > 0 {
        let mut synced = false;
        for ev in batch.drain(..) {
            match ev {
                ProxyRequestEvent::Started {
                    id,
                    trace_id,
                    span_id,
                    parent_span_id,
                    method,
                    path,
                    service,
                    cron,
                    test,
                } => {
                    let source = match cron {
                        true => RunRequestSource::Cron,
                        false => RunRequestSource::Http,
                    };
                    out.request_started(RunRequestStarted {
                        id,
                        source: source as i32,
                        trace_id,
                        span_id,
                        parent_span_id,
                        method,
                        path,
                        service,
                        test_id: crate::daemon::test::system::test_of(&test).unwrap_or_default(),
                        ..Default::default()
                    })
                    .await
                }
                ProxyRequestEvent::Ended {
                    id,
                    status,
                    duration_ms,
                    held_ms,
                    error,
                } => {
                    // What the service printed while handling it comes first.
                    if !synced {
                        sync.wait().await;
                        synced = true;
                    }
                    out.request_ended(RunRequestEnded {
                        id,
                        status: status as u32,
                        duration_ms,
                        error,
                        held_ms,
                    })
                    .await
                }
                ProxyRequestEvent::PropagationBroken {
                    id: _,
                    verdict,
                    callee,
                    caller,
                    method,
                    path,
                    trace_id,
                    count,
                } => {
                    out.propagation(crate::daemon::pb::RunPropagation {
                        verdict: verdict.as_str().to_string(),
                        callee,
                        caller: caller.unwrap_or_default(),
                        method,
                        path,
                        trace_id,
                        count,
                    })
                    .await
                }
            }
            queued.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Counts the requests a service-hosted gateway's listener hands its Gateway
/// Program in `activity`, as [`forward_requests`] counts the run proxy's: a
/// program serving requests is not idle. They are not the request feed's:
/// the program forwards each to the run proxy, which reports it.
async fn count_requests(mut ev_rx: mpsc::Receiver<ProxyRequestEvent>, activity: Activity) {
    let mut in_flight: HashMap<u64, String> = HashMap::new();
    while let Some(ev) = ev_rx.recv().await {
        count_activity(&activity, &mut in_flight, &ev);
    }
}

/// Counts `ev` into `activity`: a request in or out of its service, which
/// `in_flight` remembers for each request until it ends.
fn count_activity(
    activity: &Activity,
    in_flight: &mut HashMap<u64, String>,
    ev: &ProxyRequestEvent,
) {
    let now = std::time::Instant::now();
    let mut activity = activity.lock().unwrap();
    match ev {
        ProxyRequestEvent::Started { id, service, .. } => {
            let a = activity.entry(service.clone()).or_insert(ServiceActivity {
                in_flight: 0,
                last: now,
            });
            a.in_flight += 1;
            a.last = now;
            in_flight.insert(*id, service.clone());
        }
        ProxyRequestEvent::Ended { id, .. } => {
            if let Some(a) = in_flight
                .remove(id)
                .and_then(|service| activity.get_mut(&service))
            {
                a.in_flight = a.in_flight.saturating_sub(1);
                a.last = now;
            }
        }
        ProxyRequestEvent::PropagationBroken { .. } => {}
    }
}

/// Forwards the manager's event stream to the run's output channel as structured
/// [`RunMessage`]s. A build step's output is reassembled into whole lines per
/// unit and passes through as raw [`RunOutput`] (with the newline re-added so
/// the plain renderer's bytes are unchanged); the processes' own output goes
/// through the run's log collector instead (see [`super::logs`]). Unit
/// lifecycle changes become [`RunServiceState`] events for the TUI; the plain
/// renderer ignores those. A unit's state change, other than a start, waits
/// for the lines it printed before.
///
/// Holds a strong [`OutputTx`]; procmgr's pipe readers hold weak sinks, so the
/// event stream closes (yielding `None`) once the [`Manager`] and all its clones
/// are dropped — at which point this task ends and releases its sender.
async fn forward_events(
    mut events: mpsc::Receiver<SupervisorEvent>,
    out: OutputTx,
    outputs: SharedOutputs,
    facts: UnitFacts,
    sync: LogSync,
    tails: Tails,
    ctrl: mpsc::WeakSender<Control>,
) {
    // Output arrives as raw byte chunks that are not line-aligned, so we buffer
    // per (unit, instance, stream) until a newline: two instances of a unit
    // can be building at once.
    let mut buffers: HashMap<(String, InstanceId, bool), Vec<u8>> = HashMap::new();
    // How each service's starts have gone, beside what each unit has written
    // lately (`tails`), to explain a failure when one comes. The output is kept
    // per process log file, which is an instance's own for a service — a new
    // build's compiler output isn't the running build's logs — and the history
    // per service, since a rebuild is a new instance of the service's unit.
    let mut watches: HashMap<String, UnitWatch> = HashMap::new();
    // How each instance's process last ended, until its going down is
    // reported: the exit is told before the state change that follows it.
    let mut exits: HashMap<InstanceId, RunUnitExit> = HashMap::new();
    // How many times each service and frontend set out to come up: from
    // down, or a new build beside the running one, though it replace another
    // still on its way.
    let mut starts: HashMap<(String, bool), u32> = HashMap::new();

    while let Some(event) = events.recv().await {
        match event {
            // Only a build step's: the processes write process log files.
            SupervisorEvent::Output(o) => {
                let unit = o.unit.as_str().to_string();
                let log = facts
                    .lock()
                    .unwrap()
                    .of(o.instance)
                    .log_name(&unit)
                    .to_string();
                let is_stderr = matches!(o.stream, OutputStream::Stderr);
                let buf = buffers
                    .entry((unit.clone(), o.instance, is_stderr))
                    .or_default();
                buf.extend_from_slice(&o.bytes);
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=pos).collect();
                    let text = String::from_utf8_lossy(&line[..line.len() - 1]);
                    let text = text.trim_end_matches('\r');
                    tails.push(&log, text.to_string());
                    if out
                        .send(Ok(build_output(&unit, text, is_stderr)))
                        .await
                        .is_err()
                    {
                        return; // the client hung up
                    }
                }
            }
            SupervisorEvent::UnitStateChanged(c) => {
                // What the unit printed before comes first: a startup's lines
                // before its end, a stopped unit's last lines before its stop.
                if !matches!(c.new, UnitState::Building | UnitState::Starting) {
                    sync.wait().await;
                }
                let unit = c.unit.as_str();
                let state = map_unit_state(c.new) as i32;
                let mut msgs = Vec::new();
                if let Some((name, frontend)) = classify_service(unit) {
                    let fact = facts.lock().unwrap().of(c.instance);
                    // What the service as a whole is doing, given what this one
                    // of its units just did. While a new build comes up beside
                    // the old, the service is still serving — on the previous
                    // build — and it is only the service's state that the
                    // client is told.
                    let service_state = match (fact.retired, fact.replacing, c.new) {
                        // The old build winding down after the switch.
                        (true, _, _) => None,
                        (_, false, new) => Some((new, false)),
                        (_, true, UnitState::Building | UnitState::Starting) => Some((c.new, true)),
                        // The new build took over.
                        (_, true, UnitState::Active) => Some((UnitState::Active, false)),
                        // The new build failed; the old one carries on.
                        (_, true, UnitState::Failed) => Some((UnitState::Active, true)),
                        // A new build being discarded.
                        (_, true, _) => None,
                    };
                    // How the serving process ended, when this is it going
                    // down. One a new build replaced is reported by the run,
                    // which does the replacing.
                    // The exit the change carries is the latest; one held is
                    // spent on any going down, so it can't outlive its unit.
                    let held = matches!(c.new, UnitState::Inactive | UnitState::Failed)
                        .then(|| exits.remove(&c.instance))
                        .flatten();
                    // A process that ends unasked is told of first, and is
                    // never restarted unasked: one down with no exit of its
                    // own was stopped by the daemon.
                    let stopped = (c.new == UnitState::Inactive && c.old != UnitState::Failed)
                        .then(|| unit_exit(None, ExitReason::KilledByManager, c.timestamp));
                    // One that was up and went down unasked is down, whatever
                    // the run took it for: tell it, so that the next request
                    // or connection starts it again rather than going to a
                    // port nothing listens on. Off this task: the run may be
                    // waiting on the process manager, which may be waiting on
                    // this task to take its next event. A clean exit's change
                    // carries no exit: the one held for it says how it ended.
                    let unasked = match c.new {
                        UnitState::Failed => true,
                        UnitState::Inactive => match &c.exit {
                            Some(exit) => exit.reason != ExitReason::KilledByManager,
                            None => held
                                .as_ref()
                                .is_some_and(|e| e.reason != RunExitReason::Stopped as i32),
                        },
                        _ => false,
                    };
                    if unasked
                        && c.old == UnitState::Active
                        && !fact.retired
                        && let Some(ctrl) = ctrl.upgrade()
                    {
                        let (unit, instance) = (unit.to_string(), c.instance);
                        tokio::spawn(async move {
                            let _ = ctrl.send(Control::UnitDown(unit, instance)).await;
                        });
                    }
                    let setting_out = |s| matches!(s, UnitState::Building | UnitState::Starting);
                    if !fact.retired && setting_out(c.new) && !setting_out(c.old) {
                        *starts.entry((name.clone(), frontend)).or_default() += 1;
                    }
                    let last_exit = match (fact.retired, fact.replacing, c.new) {
                        (false, false, UnitState::Inactive | UnitState::Failed) => c
                            .exit
                            .as_ref()
                            .map(|e| unit_exit(e.code, e.reason, e.at))
                            .or(held)
                            .or(stopped),
                        _ => None,
                    };
                    if let Some((service_state, previous_build)) = service_state {
                        msgs.push(run_message::Msg::ServiceState(RunServiceState {
                            name: name.clone(),
                            frontend,
                            state: map_unit_state(service_state) as i32,
                            // The port is the serving build's until the new one
                            // has taken over.
                            port: fact.port.filter(|_| !previous_build),
                            url: fact.url.clone(),
                            fallback_url: fact.fallback_url.clone(),
                            reqs: None,
                            errs: None,
                            p95_ms: None,
                            lang: fact.lang.clone(),
                            cause: c.cause.as_deref().map(StartCause::decode),
                            previous_build,
                            since_unix_ms: 0,
                            // The command is the serving build's too, until the
                            // new one has taken over: an empty one leaves it.
                            command: if previous_build {
                                String::new()
                            } else {
                                fact.run_command.clone()
                            },
                            env: fact.env.clone().into_iter().collect(),
                            starts: starts.get(&(name.clone(), frontend)).copied().unwrap_or(0),
                            last_exit,
                            removed: false,
                        }));
                    }
                    if !fact.retired {
                        let log = fact.log_name(unit);
                        if c.new.is_up() && !c.old.is_up() {
                            // A fresh start: what the unit wrote last time no
                            // longer explains anything.
                            tails.clear(log);
                        }
                        let tail = tails.get(log);
                        let watch = watches.entry(name.clone()).or_default();
                        msgs.extend(watch.observe(&name, frontend, &c, &fact, tail.as_ref()));
                    } else if matches!(c.new, UnitState::Inactive | UnitState::Failed) {
                        // A replaced instance that is down is done with: what
                        // was kept to explain it goes.
                        tails.clear(fact.log_name(unit));
                        forget_instance(&facts, c.instance);
                    }
                    // An instance that is down never runs again — the run starts
                    // a new one — so once its going down is told, its facts
                    // go: a new build that did not take over, or a start that
                    // failed, or the build serving gone down by itself.
                    if !fact.retired && matches!(c.new, UnitState::Inactive | UnitState::Failed) {
                        forget_instance(&facts, c.instance);
                    }
                } else if let Some(kind) = classify_infra(unit) {
                    // On activation the executor has already published its
                    // connection details, so attach endpoint/URI/children;
                    // other transitions carry just the live state (the TUI
                    // merges, so this never wipes the richer data).
                    let infra = if c.new == UnitState::Active {
                        rich_infra_state(kind, &outputs)
                    } else {
                        RunInfraState {
                            kind: kind as i32,
                            state,
                            endpoint: None,
                            summary: String::new(),
                            uri: None,
                            children: Vec::new(),
                        }
                    };
                    msgs.push(run_message::Msg::InfraState(infra));
                    // What the unit found as it activated, said once.
                    if c.new == UnitState::Active {
                        let warnings = std::mem::take(&mut outputs.lock().unwrap().warnings);
                        msgs.extend(warnings.into_iter().map(|warning| {
                            run_message::Msg::Output(RunOutput {
                                stdout: Vec::new(),
                                stderr: format!("{warning}\n").into_bytes(),
                                unit: String::new(),
                                build: false,
                                notice: false,
                            })
                        }));
                    }
                }
                for msg in msgs {
                    if out.send(Ok(stamped(msg))).await.is_err() {
                        return;
                    }
                }
            }
            SupervisorEvent::UnitReady(_) => {}
            SupervisorEvent::ProcessExited(e) => {
                exits.insert(e.instance, unit_exit(e.status, e.reason, e.timestamp));
            }
        }
    }

    // Flush any trailing partial lines (output that never ended with a newline).
    for ((unit, _, is_stderr), buf) in buffers {
        if buf.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(&buf);
        let _ = out
            .send(Ok(build_output(&unit, text.trim_end(), is_stderr)))
            .await;
    }
}

/// What [`forward_events`] remembers about one service or frontend, to turn a
/// failure into a [`RunProblem`] that explains itself.
#[derive(Default)]
struct UnitWatch {
    /// How many starts in a row have failed.
    attempts: u32,
    /// The id of the problem reported for the service and not yet resolved.
    open: Option<String>,
}

impl UnitWatch {
    /// Follows a state change of a unit of the service (or, when `frontend`,
    /// the frontend) known to people as `name`, returning the problem it opens
    /// or resolves, if any. `tail` is what the unit has written since its
    /// current start began.
    fn observe(
        &mut self,
        name: &str,
        frontend: bool,
        change: &encore_procmgr::UnitStateChanged,
        fact: &UnitFact,
        tail: Option<&VecDeque<String>>,
    ) -> Vec<run_message::Msg> {
        let resolved = |id| run_message::Msg::ProblemResolved(RunProblemResolved { id });
        match change.new {
            UnitState::Active => {
                self.attempts = 0;
                self.open.take().map(resolved).into_iter().collect()
            }
            UnitState::Failed => {
                self.attempts += 1;
                let exit = change.exit.as_ref();
                let code = exit.and_then(|e| e.code);
                let reason = exit.map(|e| e.reason);
                let (kind, tag, what) = match reason {
                    Some(ExitReason::BuildFailed) => {
                        (RunProblemKind::Build, "build", "build failed")
                    }
                    // It was up, and then it wasn't.
                    _ if change.old == UnitState::Active => {
                        (RunProblemKind::Crash, "crash", "exited")
                    }
                    _ => (RunProblemKind::Startup, "startup", "failed to start"),
                };
                let summary = match (reason, code) {
                    // Stopped for never coming up: the exit is the run's
                    // doing, so its code says nothing. A frontend's only
                    // readiness check is its port.
                    (Some(ExitReason::NotReady), _) => match (frontend, fact.port) {
                        (true, Some(port)) => {
                            format!("{what} · {}", super::frontend::not_listening(port as u16))
                        }
                        _ => format!("{what} · not ready in time"),
                    },
                    (_, Some(code)) => format!("{what} · exit code {code}"),
                    (_, None) => what.to_string(),
                };
                let summary = if frontend && kind == RunProblemKind::Startup {
                    match tail.and_then(super::frontend::vite_lock_hint) {
                        Some(hint) => format!("{summary}. {hint}"),
                        None => summary,
                    }
                } else {
                    summary
                };
                let id = format!("{tag}/{name}");
                // A different failure than last time replaces it: the old one
                // is no longer what is wrong.
                let superseded = self.open.replace(id.clone()).filter(|old| *old != id);
                let resource = match frontend {
                    true => RunResourceKind::Frontend,
                    false => RunResourceKind::Service,
                };
                let problem = run_message::Msg::Problem(RunProblem {
                    id,
                    unit: name.to_string(),
                    resource: Some(resource_ref(resource, name)),
                    kind: kind as i32,
                    summary,
                    detail: tail
                        .map(|t| t.iter().cloned().collect::<Vec<_>>().join("\n"))
                        .unwrap_or_default(),
                    command: fact.command.clone(),
                    exit_code: code,
                    attempts: self.attempts,
                    // A failed rebuild leaves the build before it serving.
                    previous_build: fact.replacing,
                });
                superseded
                    .map(resolved)
                    .into_iter()
                    .chain([problem])
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

/// Whether the Worker `id`, run by `unit`, is up: once `start`, the start
/// it was begun with, has come out, or why it did not. Nothing is started
/// here: one that is down having failed since is told as failed.
async fn worker_ready(
    manager: &Manager,
    id: &str,
    unit: &str,
    start: Option<watch::Receiver<Option<Result<(), String>>>>,
) -> Result<(), String> {
    let Some(mut start) = start else {
        return Err(format!("worker {id} was not started"));
    };
    let started = match start.wait_for(Option::is_some).await {
        Ok(outcome) => outcome.clone().expect("waited for"),
        Err(_) => Err(format!("worker {id} did not start: the run ended")),
    };
    let started = started.map_err(|err| match err.starts_with("worker ") {
        true => err,
        false => format!("worker {id} failed to start: {err}"),
    });
    started?;
    // Up once; it is up now only if it still runs. One that exited since,
    // cleanly or not, or is on its way down, is not.
    let status = manager
        .status()
        .await
        .ok()
        .and_then(|status| status.units.into_iter().find(|u| u.name.as_str() == unit));
    match status {
        Some(status) if status.state == UnitState::Active => Ok(()),
        Some(status) => Err(match status.last_exit.and_then(|exit| exit.code) {
            Some(code) => format!("worker {id} is not running: it exited with code {code}"),
            None => format!("worker {id} is not running"),
        }),
        None => Err(format!("worker {id} is not running")),
    }
}

/// One line of a unit's build step, as raw [`RunOutput`] tagged with the unit:
/// a compiler's JSON is not a service log.
fn build_output(unit: &str, line: &str, is_stderr: bool) -> RunMessage {
    let bytes = format!("{line}\n").into_bytes();
    let (stdout, stderr) = if is_stderr {
        (Vec::new(), bytes)
    } else {
        (bytes, Vec::new())
    };
    stamped(run_message::Msg::Output(RunOutput {
        stdout,
        stderr,
        unit: unit_label(unit).to_string(),
        build: true,
        notice: false,
    }))
}

/// Classifies a unit as a backend service or frontend for a service-state event,
/// or `None` for infra/other units (whose state is reported separately). Service
/// units are named by the service name; frontends as `frontend:<name>`; infra as
/// `infra:*` / `trace:*`.
pub(super) fn classify_service(unit: &str) -> Option<(String, bool)> {
    if let Some(name) = unit.strip_prefix("frontend:") {
        Some((unit_label(name).to_string(), true))
    } else if let Some(id) = unit.strip_prefix(stub::WORKER_UNIT_PREFIX) {
        // A Worker's state is reported as `<service>.<worker>`'s.
        Some((unit_label(id).to_string(), false))
    } else if unit.contains(':') {
        None
    } else {
        Some((service_label(unit), false))
    }
}

/// A human label for a unit, for tagging logs: the `frontend:` prefix and any
/// instance id are the run's bookkeeping, not part of the name. A Worker's
/// records are its service's (see [`classify_worker`]).
pub(super) fn service_label(unit: &str) -> String {
    if let Some((service, _)) = classify_worker(unit) {
        return service;
    }
    unit_label(unit.strip_prefix("frontend:").unwrap_or(unit)).to_string()
}

/// The service and the Worker a Worker's unit runs, or `None` for any other
/// unit.
pub(super) fn classify_worker(unit: &str) -> Option<(String, String)> {
    let id = unit_label(unit.strip_prefix(stub::WORKER_UNIT_PREFIX)?);
    let (service, worker) = id.split_once('.')?;
    Some((service.to_string(), worker.to_string()))
}

/// A unit without the instance id its process log file of its own carries
/// (see [`encore_procmgr::instance_log_name`]): which build of a service wrote
/// a line is the run's bookkeeping; to everyone else it is the service's
/// output.
pub(super) fn unit_label(unit: &str) -> &str {
    match unit.split_once(encore_procmgr::INSTANCE_MARK) {
        Some((service, _instance)) => service,
        None => unit,
    }
}

/// Builds a rich [`RunInfraState`] for an active resource from the shared
/// outputs: its endpoint, a copyable connection URI, and (for SQL) the list of
/// databases. Reads the outputs under a brief lock and returns owned data (no
/// lock is held across an await).
fn rich_infra_state(kind: RunInfraKind, outputs: &SharedOutputs) -> RunInfraState {
    let out = outputs.lock().unwrap();
    let (endpoint, summary, uri, children) = match kind {
        RunInfraKind::Sql => {
            let cluster = out.sql_cluster.as_ref();
            let endpoint = cluster.map(|c| c.host.clone());
            // As the daemon connects to it: an external cluster may require TLS.
            let uri_of = |c: &super::resources::SqlClusterOutput, database: &str| {
                format!(
                    "postgresql://{}@{}/{database}?sslmode={}",
                    c.superuser_username,
                    c.host,
                    crate::daemon::infra::postgres::libpq_sslmode(&c.host, c.tls)
                )
            };
            let uri = cluster.map(|c| uri_of(c, &c.root_database));
            let children: Vec<RunInfraChild> = out
                .sql_databases
                .values()
                .map(|d| RunInfraChild {
                    name: d.encore_name.clone(),
                    status: "migrated".to_string(),
                    warn: None,
                    active: true,
                    uri: cluster.map(|c| uri_of(c, &d.cloud_name)),
                })
                .collect();
            let summary = format!("{} db(s)", children.len());
            (endpoint, summary, uri, children)
        }
        RunInfraKind::Objects => {
            let endpoint = out.objects.as_ref().map(|o| endpoint_host(&o.endpoint));
            (endpoint, "gcs-emu".to_string(), None, Vec::new())
        }
        RunInfraKind::Pubsub => {
            let endpoint = out.pubsub.as_ref().map(|p| p.host.clone());
            (endpoint, "nsq-emu".to_string(), None, Vec::new())
        }
        RunInfraKind::Cache => {
            let endpoint = out.cache.as_ref().map(|c| c.host.clone());
            (endpoint, "redis".to_string(), None, Vec::new())
        }
        RunInfraKind::Traces => {
            let endpoint = out.trace.as_ref().map(|t| endpoint_host(&t.endpoint));
            (endpoint, "collector".to_string(), None, Vec::new())
        }
        RunInfraKind::Clickhouse => {
            let server = out.clickhouse.as_ref();
            let endpoint = server.map(|s| endpoint_host(&s.url()));
            let uri = server.map(|s| format!("{}/?user=default", s.url()));
            let children: Vec<RunInfraChild> = out
                .clickhouse_databases
                .iter()
                .map(|name| RunInfraChild {
                    name: name.clone(),
                    status: "migrated".to_string(),
                    warn: None,
                    active: true,
                    uri: server.map(|s| format!("{}/?user=default&database={name}", s.url())),
                })
                .collect();
            let summary = format!("{} db(s)", children.len());
            (endpoint, summary, uri, children)
        }
        RunInfraKind::Unspecified => (None, String::new(), None, Vec::new()),
    };
    drop(out);
    RunInfraState {
        kind: kind as i32,
        state: RunUnitState::Active as i32,
        endpoint,
        summary,
        uri,
        children,
    }
}

/// How a file-declared frontend whose dev server was launched from `old`,
/// and which the source now declares as `new`, would be launched otherwise:
/// the stale reason's `changed` words, in order — another `dev` (its dev
/// server's command, or the `before` and `after` run around it), another
/// root (`root_dir`), or other gateway URL variables (its `gateways`), which
/// a dev server reads once, as it starts. Its build and test strategies, and
/// its source, don't touch it. The gateways' URLs are their names on the app
/// port, which is the session's, so they change with the list alone.
fn frontend_launch_changes(old: &ir::Frontend, new: &ir::Frontend) -> Vec<String> {
    [
        ("dev", old.run != new.run || old.dev_hooks != new.dev_hooks),
        ("root_dir", old.root_dir != new.root_dir),
        ("gateways", old.gateways != new.gateways),
    ]
    .into_iter()
    .filter(|(_, changed)| *changed)
    .map(|(what, _)| what.to_string())
    .collect()
}

/// Extracts `host:port` from a URL like `http://127.0.0.1:54321/trace`.
fn endpoint_host(url: &str) -> String {
    let without_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    without_scheme
        .split_once('/')
        .map(|(host, _)| host)
        .unwrap_or(without_scheme)
        .to_string()
}

/// Classifies an infra unit into its resource kind, or `None` for non-infra
/// units. The shared SQL cluster and each per-database unit both map to SQL.
fn classify_infra(unit: &str) -> Option<RunInfraKind> {
    use super::resources::{CACHE_UNIT, OBJECTS_UNIT, PUBSUB_UNIT, SQL_CLUSTER_UNIT, TRACE_UNIT};
    if unit == SQL_CLUSTER_UNIT || unit.starts_with("infra:db:") {
        Some(RunInfraKind::Sql)
    } else if unit == OBJECTS_UNIT {
        Some(RunInfraKind::Objects)
    } else if unit == PUBSUB_UNIT {
        Some(RunInfraKind::Pubsub)
    } else if unit == CACHE_UNIT {
        Some(RunInfraKind::Cache)
    } else if unit == TRACE_UNIT {
        Some(RunInfraKind::Traces)
    } else if unit == super::resources::CLICKHOUSE_UNIT || unit.starts_with("infra:clickhouse-db:")
    {
        Some(RunInfraKind::Clickhouse)
    } else {
        None
    }
}

/// How a unit's process ended, as clients are told.
/// Forgets what is known of `instance` if `stopping`, its stop, says it never
/// ran: its start reached the process manager after the stop, and was
/// refused. Nothing is ever told of such an instance, so the going down that
/// would otherwise have it forgotten never comes.
async fn forget_if_withdrawn(
    mut stopping: encore_procmgr::Stopping,
    instance: InstanceId,
    facts: UnitFacts,
) {
    if stopping.withdrawn().await {
        forget_instance(&facts, instance);
    }
}

/// Forgets what is known of `instance`, which is down for good, and removes
/// the binary it ran from, if it had one of its own. Should the removal fail,
/// the next run clears it.
fn forget_instance(facts: &UnitFacts, instance: InstanceId) {
    let fact = facts.lock().unwrap().instances.remove(&instance);
    if let Some(binary) = fact.and_then(|fact| fact.binary) {
        match std::fs::remove_file(&binary) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::debug!(binary = %binary.display(), "could not remove a build's binary: {err}")
            }
        }
    }
}

fn unit_exit(code: Option<i32>, reason: ExitReason, at: std::time::SystemTime) -> RunUnitExit {
    let reason = match reason {
        ExitReason::Exited => RunExitReason::Exited,
        ExitReason::Signaled => RunExitReason::Signaled,
        ExitReason::StartFailed => RunExitReason::StartFailed,
        ExitReason::BuildFailed => RunExitReason::BuildFailed,
        ExitReason::KilledByManager => RunExitReason::Stopped,
        ExitReason::NotReady => RunExitReason::NotReady,
    };
    RunUnitExit {
        code,
        reason: reason as i32,
        at_unix_ms: unix_ms(at),
    }
}

fn map_unit_state(s: UnitState) -> RunUnitState {
    match s {
        UnitState::Inactive => RunUnitState::Inactive,
        UnitState::Building => RunUnitState::Building,
        UnitState::Starting => RunUnitState::Starting,
        UnitState::Active => RunUnitState::Active,
        UnitState::Reloading => RunUnitState::Reloading,
        UnitState::Stopping => RunUnitState::Stopping,
        UnitState::Failed => RunUnitState::Failed,
    }
}

/// The current wall-clock time as `HH:MM:SS.mmm` (UTC), for request-row labels.
fn now_hms_millis() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60,
        now.subsec_millis()
    )
}

/// How long a teardown message waits for the run's reader to take it (see
/// [`OutputSink::closing`]). A reader that is reading takes it at once.
/// Shorter in tests, which wait it out.
const TEARDOWN_SEND: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(100)
} else {
    std::time::Duration::from_secs(5)
};

/// A sink for streaming status lines and the final exit code to the client.
#[derive(Clone)]
struct OutputSink {
    tx: OutputTx,
    /// How long a send may wait for room in the channel before the message
    /// is dropped. `None` waits as long as it takes: the reader's pace is the
    /// run's, as a run's output is never lost while it is read.
    bound: Option<std::time::Duration>,
}

impl OutputSink {
    fn new(tx: OutputTx) -> Self {
        OutputSink { tx, bound: None }
    }

    /// This sink for a run's teardown, whose sends give up after
    /// [`TEARDOWN_SEND`]: a reader that has stopped reading, but still holds
    /// the stream, must not keep a stopped run, and all it holds, alive.
    fn closing(&self) -> Self {
        OutputSink {
            tx: self.tx.clone(),
            bound: Some(TEARDOWN_SEND),
        }
    }

    async fn send(&self, msg: RunMessage) {
        match self.bound {
            None => {
                let _ = self.tx.send(Ok(msg)).await;
            }
            Some(bound) => {
                if let Err(mpsc::error::SendTimeoutError::Timeout(_)) =
                    self.tx.send_timeout(Ok(msg), bound).await
                {
                    tracing::warn!("the run's output is not being read; dropped a message");
                }
            }
        }
    }

    /// Streams a status line (as stdout) to the client.
    async fn status(&self, line: impl std::fmt::Display) {
        let text = format!("{line}\n");
        let msg = stamped(run_message::Msg::Output(RunOutput {
            stdout: text.into_bytes(),
            stderr: Vec::new(),
            unit: String::new(),
            build: false,
            notice: false,
        }));
        self.send(msg).await;
    }

    /// Streams a status line the developer should see: one that says something
    /// the structured messages don't, where [`status`](Self::status) lines
    /// mostly repeat them and are left out of a rendering by default.
    async fn notice(&self, line: impl std::fmt::Display) {
        let text = format!("{line}\n");
        let msg = stamped(run_message::Msg::Output(RunOutput {
            stdout: text.into_bytes(),
            stderr: Vec::new(),
            unit: String::new(),
            build: false,
            notice: true,
        }));
        self.send(msg).await;
    }

    /// Streams an error line (as stderr) to the client.
    async fn error(&self, line: impl std::fmt::Display) {
        let text = format!("{line}\n");
        let msg = stamped(run_message::Msg::Output(RunOutput {
            stdout: Vec::new(),
            stderr: text.into_bytes(),
            unit: String::new(),
            build: false,
            notice: false,
        }));
        self.send(msg).await;
    }

    /// Streams a diagnostic (compile/parse error or warning) to the client. The
    /// TUI collects these into the Problems view; the plain renderer prints them.
    async fn diagnostic(&self, warning: bool, summary: String, rendered: String, fatal: bool) {
        let msg = stamped(run_message::Msg::Diagnostic(RunDiagnostic {
            warning,
            summary,
            rendered,
            fatal,
        }));
        self.send(msg).await;
    }

    /// A clone of the underlying output channel, for tasks/exporters that emit
    /// run events directly (e.g. the trace-enrichment exporter).
    fn sender(&self) -> OutputTx {
        self.tx.clone()
    }

    /// Streams a request-started event (the proxy spine of the request feed):
    /// an HTTP request, or a cron job's run.
    async fn request_started(&self, started: RunRequestStarted) {
        let msg = stamped(run_message::Msg::RequestStarted(RunRequestStarted {
            ts: now_hms_millis(),
            ..started
        }));
        self.send(msg).await;
    }

    /// Streams a Pub/Sub delivery starting, as a request: to `service`, of a
    /// message published to `topic`.
    async fn delivery_started(&self, id: u64, topic: String, service: String) {
        let msg = stamped(run_message::Msg::RequestStarted(RunRequestStarted {
            id,
            source: RunRequestSource::Pubsub as i32,
            path: topic,
            service,
            ts: now_hms_millis(),
            ..Default::default()
        }));
        self.send(msg).await;
    }

    /// Streams a request-completed event (proxy-observed status + latency).
    async fn request_ended(&self, ended: RunRequestEnded) {
        let msg = stamped(run_message::Msg::RequestEnded(ended));
        self.send(msg).await;
    }

    /// Streams the run proxy's report of calls that lost their request's
    /// context.
    async fn propagation(&self, report: crate::daemon::pb::RunPropagation) {
        let msg = stamped(run_message::Msg::Propagation(report));
        self.send(msg).await;
    }

    /// Streams a service's state as the run knows it, for a state procmgr has
    /// no transition to report: a service that exists and hasn't been started.
    async fn service_state(&self, name: String, state: RunUnitState, lang: String) {
        let msg = stamped(run_message::Msg::ServiceState(RunServiceState {
            name,
            frontend: false,
            state: state as i32,
            port: None,
            url: None,
            fallback_url: None,
            reqs: None,
            errs: None,
            p95_ms: None,
            lang,
            cause: None,
            previous_build: false,
            since_unix_ms: 0,
            command: String::new(),
            env: Default::default(),
            starts: 0,
            last_exit: None,
            removed: false,
        }));
        self.send(msg).await;
    }

    /// Streams where a browser opens a web surface — a frontend, or a service
    /// hosting one — and its fallback, with the state it is in: cold, which
    /// a request to it starts, or up. Empty URLs say it has none any more.
    async fn surface_state(
        &self,
        name: String,
        frontend: bool,
        state: RunUnitState,
        (url, fallback): (String, String),
        lang: String,
    ) {
        let msg = stamped(run_message::Msg::ServiceState(RunServiceState {
            name,
            frontend,
            state: state as i32,
            url: Some(url),
            fallback_url: Some(fallback),
            lang,
            ..Default::default()
        }));
        let _ = self.tx.send(Ok(msg)).await;
    }

    /// Streams that the daemon stopped a service, which is cold from now on.
    async fn service_stopped(&self, name: String, lang: String) {
        self.service_ended(name, RunUnitState::Inactive, lang).await;
    }

    /// Streams that a service or frontend is no longer in the app.
    async fn service_removed(&self, name: String, frontend: bool) {
        let msg = stamped(run_message::Msg::ServiceState(RunServiceState {
            name,
            frontend,
            state: RunUnitState::Inactive as i32,
            removed: true,
            ..Default::default()
        }));
        let _ = self.tx.send(Ok(msg)).await;
    }

    /// Streams that a database is no longer in the app.
    async fn database_removed(&self, name: String) {
        self.database_state(RunDatabaseState {
            name,
            state: RunUnitState::Inactive as i32,
            removed: true,
            ..Default::default()
        })
        .await;
    }

    /// Streams that the daemon stopped a frontend's dev server, which is cold
    /// from now on.
    async fn frontend_stopped(&self, name: String) {
        let msg = stamped(run_message::Msg::ServiceState(RunServiceState {
            name,
            frontend: true,
            state: RunUnitState::Inactive as i32,
            last_exit: Some(RunUnitExit {
                code: None,
                reason: RunExitReason::Stopped as i32,
                at_unix_ms: unix_ms(std::time::SystemTime::now()),
            }),
            ..Default::default()
        }));
        let _ = self.tx.send(Ok(msg)).await;
    }

    /// Streams that a new build of a service took over, and the daemon
    /// stopped the one it replaced.
    async fn service_replaced(&self, name: String, lang: String) {
        self.service_ended(name, RunUnitState::Active, lang).await;
    }

    /// Streams that the daemon stopped a service's process, leaving the
    /// service in `state`.
    async fn service_ended(&self, name: String, state: RunUnitState, lang: String) {
        let msg = stamped(run_message::Msg::ServiceState(RunServiceState {
            name,
            state: state as i32,
            lang,
            last_exit: Some(RunUnitExit {
                code: None,
                reason: RunExitReason::Stopped as i32,
                at_unix_ms: unix_ms(std::time::SystemTime::now()),
            }),
            ..Default::default()
        }));
        self.send(msg).await;
    }

    /// Streams a database's state: declared and cold, starting, up, or failed.
    async fn database_state(&self, state: RunDatabaseState) {
        let msg = stamped(run_message::Msg::DatabaseState(state));
        self.send(msg).await;
    }

    /// Streams a ClickHouse database's state.
    async fn clickhouse_database_state(&self, state: RunDatabaseState) {
        let msg = stamped(run_message::Msg::ClickhouseDatabaseState(state));
        self.send(msg).await;
    }

    /// Marks a reload beginning or ending.
    async fn reload(&self, reload: RunReload) {
        let msg = stamped(run_message::Msg::Reload(reload));
        self.send(msg).await;
    }

    /// Reports a problem, or an update to one already reported under the same id.
    async fn problem(&self, problem: RunProblem) {
        let msg = stamped(run_message::Msg::Problem(problem));
        self.send(msg).await;
    }

    /// Reports which running services are on a build older than the source:
    /// the whole set, replacing what was reported before.
    async fn stale(&self, stale: Vec<RunStaleReasons>) {
        let msg = stamped(run_message::Msg::Stale(crate::daemon::pb::RunStale {
            services: stale.iter().map(|s| s.service.clone()).collect(),
            reasons: stale,
        }));
        self.send(msg).await;
    }

    /// Reports what the app's policies make of it, whole, replacing what
    /// was reported before.
    async fn policy_report(&self, report: RunPolicyReport) {
        let msg = stamped(run_message::Msg::PolicyReport(report));
        self.send(msg).await;
    }

    /// Reports that the problem with this id went away.
    async fn problem_resolved(&self, id: &str) {
        let msg = stamped(run_message::Msg::ProblemResolved(RunProblemResolved {
            id: id.to_string(),
        }));
        self.send(msg).await;
    }

    /// Streams the run's identity and entry point (the first structured event).
    async fn started(&self, started: RunStarted) {
        let msg = stamped(run_message::Msg::Started(started));
        self.send(msg).await;
    }

    /// Reports the app's gateways and where each is reachable. Sent once they
    /// are up, which is after the first parse — see [`Run::start_gateways`].
    async fn gateways(&self, urls: BTreeMap<String, String>, default_gateway: String) {
        let msg = stamped(run_message::Msg::Gateways(crate::daemon::pb::RunGateways {
            urls: urls.into_iter().collect(),
            default_gateway,
        }));
        self.send(msg).await;
    }

    /// Streams the final exit code to the client.
    async fn exit(&self, code: i32) {
        let msg = stamped(run_message::Msg::Exit(RunExit { code }));
        self.send(msg).await;
    }
}

/// Owned inputs/results for one live infra-stats refresh, snapshotted from the
/// run so the async store walk holds no `!Sync` run state across an await.
struct InfraStatsWork {
    tx: OutputTx,
    /// The broker to ask for pubsub stats, and the address it is served at.
    pubsub: Option<(Arc<encore_infra_emu::nsq::Nsqd>, String)>,
    /// Object-storage inputs; the walk is async, done off the snapshot.
    objects: Option<ObjectsStatsInputs>,
}

/// Owned inputs for the async object-storage stats walk.
struct ObjectsStatsInputs {
    endpoint: String,
    buckets: Vec<String>,
    data_dir: PathBuf,
}

/// The run orchestrator state.
struct Run {
    /// The application root directory, parsed on [`Control::Parse`].
    app_root: PathBuf,
    /// Whether to render diagnostics with ANSI color (the client's terminal
    /// supports it).
    color: bool,
    /// Whether the source is watched: the parse of a workspace's checkout
    /// always watches it, and a parse the run starts for itself does if
    /// this says so. Said to clients as the run starts serving.
    watch: bool,
    /// The checkout's parse, until the run follows it as it opens. `None`
    /// has the run start one of its own then.
    parse: Option<Arc<Parse>>,
    /// The run's hold on its checkout's parse, from when it opens: each
    /// revision the parse publishes is handed to it (see [`Run::follow`]).
    /// `None` until then, and once the parse has ended.
    follower: Option<Follower>,
    /// What each service is launched with beyond its sources, by service
    /// name: a Go service's generated `main`, a TypeScript framework
    /// service's generated entry, prepared with every parse (see
    /// [`prepare_launch_envs`]).
    launch_envs: HashMap<String, LaunchEnv>,
    /// The services as last parsed, in the parser's native form: how each
    /// is launched, which the proto does not carry.
    services: Vec<ir::Service>,
    /// Per-service build fingerprints from the most recent parse. A reload
    /// restarts the services whose fingerprint changed against this.
    last_fingerprints: Fingerprints,
    /// The file-declared frontends from the most recent parse. A reload
    /// reconciles the frontend units against this: frontends restart only when
    /// their unit definition (run command, root dir) changes — never on source
    /// edits, which their own dev servers watch (HMR).
    last_frontends: Vec<ir::Frontend>,
    /// The gateways the last parse found. The name of the app's only one is
    /// in `last_default_gateway`: `None` when it has none, or several.
    last_gateways: Vec<ir::Gateway>,
    /// Which service hosts each service-hosted gateway, as of the last parse:
    /// what a gateway's listener checks before handing a request on, so one
    /// a reload has not yet reconciled fails closed.
    hosted_gateways: HostedGateways,
    /// Whether a reload re-read the gateways, so the run loop reconciles
    /// their listeners with what they are now
    /// ([`Run::reconcile_gateways`]).
    gateways_changed: bool,
    last_default_gateway: Option<String>,
    /// The routes the last parse's metadata describes: each gateway's route
    /// table, and each service's declared routes.
    last_routes: Arc<encore_parser::routes::MetaRoutes>,
    /// Those routes as the run hands them out, to the run proxy and its
    /// services: as derived when it redacts, recorded as sent otherwise.
    handed_routes: Arc<encore_parser::routes::MetaRoutes>,
    /// The last accepted metadata. Each service launch and the next digest
    /// can keep its snapshot without copying the entire application.
    meta: Option<Arc<AppProto>>,
    /// The process manager owning all service processes (spawning, supervision,
    /// output capture, kill-on-stop).
    manager: Manager,
    /// The desired units, kept so each install is a `reload_config` of the whole
    /// set (procmgr replaces the desired set wholesale).
    units: BTreeMap<UnitName, Unit>,
    /// The localhost address each service was allocated, keyed by name (procmgr
    /// does not track addresses).
    addrs: HashMap<String, SocketAddr>,
    /// The instance serving each file-declared frontend, and the port its dev
    /// server listens on, by frontend name. The browser never sees the port:
    /// it reaches the dev server through the frontend's front.
    frontend_serving: HashMap<String, FrontendServing>,
    /// How long a frontend's dev server has to listen on its port: always
    /// [`super::frontend::READY_TIMEOUT`] outside tests.
    frontend_ready_timeout: std::time::Duration,
    /// Frontend starts on their way up, keyed by frontend name.
    frontend_starts: HashMap<String, FrontendStart>,
    /// The front of each web surface — a file-declared frontend, or a service
    /// hosting one — keyed by its name: the stable port the browser uses,
    /// bound while the app is served (see [`super::front`]).
    fronts: HashMap<String, BoundFront>,
    /// The connections open to each front, and when one last came or went,
    /// by web surface: a frontend nothing has needed for a while is stopped,
    /// as a service is, and a service hosting one is not while a browser
    /// holds its front.
    frontend_activity: Activity,
    /// Services known to be started and accepting connections, so an
    /// [`Control::EnsureService`] can reply immediately.
    ready: HashSet<String>,
    /// In-flight on-demand startups, keyed by service name.
    starting: HashMap<String, Start>,
    /// Why each service's last start failed, until one succeeds: what a
    /// [`Control::Ready`] answers for a service that is down, rather than
    /// starting it again.
    start_failures: HashMap<String, ResolveError>,
    /// Services a client asked to restart while they were starting: once
    /// up, one is restarted if the source moved on meanwhile.
    restart_when_up: HashSet<String>,
    /// How many on-demand startups have been begun. Numbers each [`Start`].
    starts: u64,
    /// Backends for databases already brought up on demand, keyed by Encore
    /// database name, so an [`Control::EnsureDatabase`] can reply immediately.
    db_backends: HashMap<String, DatabaseBackend>,
    /// Callers waiting on an in-flight on-demand database startup, keyed by
    /// Encore database name.
    starting_dbs: HashMap<String, Vec<oneshot::Sender<Result<DatabaseBackend, DbResolveError>>>>,
    /// The migrations each installed database unit was built with, by Encore
    /// database name. A unit's are fixed when it is built.
    db_migrations_dirs: HashMap<String, Option<crate::daemon::infra::postgres::setup::Migrations>>,
    /// Local infrastructure manager, used by the SQL cluster unit to provision
    /// the local Postgres cluster on demand.
    infra: InfraManager,
    /// Connection details published by infrastructure units once active, read
    /// when building a service's runtime config.
    outputs: SharedOutputs,
    /// What each service and frontend unit listens on and is written in, for
    /// [`forward_events`] to report with the unit's state.
    facts: UnitFacts,
    /// The build of each service that is serving: the instance of its unit,
    /// and the definition it was started from.
    builds: HashMap<String, ServiceBuild>,
    /// How many new builds have been started beside a running one. Numbers
    /// each [`Candidate`].
    attempts: u64,
    /// New builds on their way up beside the build they will replace, by
    /// service.
    candidates: HashMap<String, Candidate>,
    /// Instances on their way up — a service's start or new build, a
    /// frontend's dev server — that went down by themselves before the run
    /// heard they were up. Their start is a failure, whatever it reports.
    down_early: HashSet<InstanceId>,
    /// Services whose latest rebuild failed, so that the previous build is
    /// what is serving. A retry rebuilds them.
    failed_rebuilds: HashSet<String>,
    /// The source fingerprint each failed rebuild was a build of. Asking for a
    /// rebuild of source that already failed to build does nothing: the
    /// problem is open, and the answer would be the same.
    failed_at: HashMap<String, u64>,
    /// The source fingerprint each running service was built from. A service
    /// whose fingerprint in the latest parse differs is stale.
    built: HashMap<String, u64>,
    /// The services whose Workers (parser ADR 0014) the run keeps up, with the
    /// source fingerprint they were started from. Their Workers run while
    /// the service is wanted, idle or not: nothing else would start them.
    worker_builds: HashMap<String, Option<u64>>,
    /// How the latest start of each Worker's unit came out, by unit: `None`
    /// while it is on its way. What readiness waits on, rather than starting
    /// a Worker itself.
    worker_starts: HashMap<String, watch::Receiver<Option<Result<(), String>>>>,
    /// The services whose Workers a rebuild is replacing while their main
    /// process is not running: what a rebuild's waiter waits on for them.
    worker_rebuilds: HashSet<String>,
    /// The units of Workers a client stopped, which stay stopped while their
    /// service runs: no rebuild, start or delivery starts them again, only a
    /// client's restart of them, or their service being stopped and started.
    stopped_workers: HashSet<String>,
    /// The running services that are behind — on a build older than the
    /// source, or started with secret values that have changed since — with
    /// why, sorted by service, as last reported.
    stale: Vec<RunStaleReasons>,
    /// The secret values there were when each running service came up. What
    /// a service started with is its executor's to say; this is for one whose
    /// executor cannot (a stand-in's, in tests).
    ready_secrets: HashMap<String, encore_lib::secrets_user::UserSecrets>,
    /// Likewise the databases the app's team pointed elsewhere (see
    /// [`crate::daemon::external_databases`]).
    ready_databases: HashMap<String, BTreeMap<String, String>>,
    /// Whoever is waiting to hear how the rebuilds in flight come out.
    rebuild_waiters: Vec<RebuildWaiter>,
    /// The frontends the last parse found, where they differ from what the
    /// frontend units were built from. Applied by a rebuild.
    pending_frontends: Option<Vec<ir::Frontend>>,
    /// The file-declared frontends the rebuild under way restarted, for
    /// [`rebuild_watched`](Self::rebuild_watched) to wait on.
    rebuilt_frontends: Vec<String>,
    /// The attached clients and what each keeps up, by client id.
    clients: BTreeMap<u64, Pin>,
    /// What each client keeps up, by client, as the workspace lists it. Kept
    /// in step with `clients` by [`Run::publish_kept_up`].
    kept_up: super::KeptUp,
    /// What the run itself keeps up for as long as it lasts — the service set
    /// and frontends it was started with — once the first parse has said what
    /// that comes to. A run opened for clients to attach to has none.
    own_pin: Option<Pin>,
    /// What the proxy has seen of each service lately.
    activity: Activity,
    /// The Pub/Sub delivery attempts in flight, by topic, channel, message
    /// and attempt, as the broker names them.
    deliveries: HashMap<(String, String, String, u16), ShownDelivery>,
    /// The request id the next delivery is shown under.
    next_delivery_id: u64,
    /// How long a service nothing has needed, and no client keeps up, is left
    /// running. `None` never stops one.
    idle: Option<std::time::Duration>,
    /// How many reloads the run has applied; numbers the next one.
    reload_seq: u64,
    /// When each on-demand database startup in flight began.
    db_started: HashMap<String, std::time::Instant>,
    /// How each database was last reported, so a change to its pending
    /// migrations can be reported with the rest of its state.
    db_shown: HashMap<String, RunDatabaseState>,
    /// The migrations each database that is up has not applied, as last read.
    db_pending: HashMap<String, Vec<RunMigration>>,
    /// How many reads of pending migrations the run has started; numbers the
    /// next one.
    db_check_seq: u64,
    /// The latest read started of each database's pending migrations. Reads
    /// can finish out of order, and one older than this is of a source that
    /// has moved on since.
    db_checking: HashMap<String, u64>,
    /// The databases whose last start failed, with how many starts in a row
    /// have: each has a problem open, resolved by its next start that works.
    db_failures: HashMap<String, u32>,
    /// The databases whose last start failed recently, with when and why. A
    /// connection that arrives within [`FAILED_START_HOLD`] gets that failure
    /// rather than another start: a client that retries its connections would
    /// otherwise start the database again on every attempt.
    db_failed: HashMap<String, (std::time::Instant, DbResolveError)>,
    /// The app's ClickHouse databases (see [`ch`]).
    ch: ch::ChState,
    /// Why the last parse failed, rendered without color: the problem it left
    /// open, to resolve on the next clean one. While it is set, `meta` is of
    /// an older version of the source.
    parse_error: Option<String>,
    /// What the app's policies made of the latest parse, as last reported:
    /// what a client is told when it changes. Policies never fail the parse,
    /// so this is kept whether it parsed or not.
    policy_report: RunPolicyReport,
    /// Whether the run serves the app: its namespace entered, its proxies,
    /// listeners and emulators up. A run is open without serving between
    /// taking its first revision (see [`Control::Open`]) and being asked to
    /// serve, and for as long as its source does not parse.
    serving: bool,
    /// Whether [`serve`] has finished starting what serving needs: a failure
    /// before then is the session failing to start, one after it is not.
    started: bool,
    /// Whether serving was asked for while the source did not parse: the
    /// run serves once a revision fixes it. The parse parses a change at
    /// once while a client of a run following it is attached; with none,
    /// nobody waits, and the next request that needs serving catches up
    /// with the source first.
    serve_wanted: bool,
    /// The run's hold on its infra namespace, taken when it starts serving
    /// and let go when it ends: while held, the namespace is not forked over,
    /// emptied or deleted.
    namespace_use: Option<crate::daemon::namespaces::Use>,
    /// Why the source, as last parsed, does not parse, in a line: what
    /// serving fails with. Set and cleared with `parse_error`, by the first
    /// parse and by every one after.
    parse_failure: Option<String>,
    /// Whether a config problem is reported, which a valid resolution clears.
    config_problem: bool,
    /// A stable application name, used for the runtime config env.
    app_name: String,
    /// The `(app, namespace)` cluster the local infra is isolated by. Built from
    /// the app manifest and used when installing the infra units. The
    /// namespace's test cluster, for a test session.
    cluster_id: ClusterId,
    /// Which of the checkout's runs this is.
    mode: super::Mode,
    /// Where the run's emulators and its collector keep what they store.
    data: resources::RunData,
    /// The directory a test session's stores are in, removed when the run
    /// is dropped. `None` for a run, whose stores are the namespace's.
    session_dir: Option<tempfile::TempDir>,
    /// Where the run's services' compiled binaries are built into and run
    /// from. `None` if it can't be had, in which case each service compiles
    /// and runs in one command.
    binaries: Option<bins::BinRoot>,
    /// Resource overrides re-mapping infrastructure resources to external
    /// providers (from the app's `[resources.*]` config). Consulted when building
    /// a service's runtime config and when deciding whether a local emulator is
    /// still needed.
    resource_bindings: Arc<ResourceBindings>,
    /// The ordered topics on an NSQ Encore doesn't run that the run has said
    /// won't be delivered in order, so that each is said once.
    warned_unordered: BTreeSet<String>,
    /// Head sampling for services.
    sampling: super::telemetry::RunSampling,
    /// Whether the run redacts Sensitive Values, as the client that starts
    /// the app asks: the routes the run proxy records by, and those its
    /// service processes are given, carry their rules as derived then, and
    /// record them as sent otherwise.
    redact: bool,
    /// How the run resolves secret values — what Encore Cloud shares for local
    /// use, with `secrets.user.toml` over it — asked whenever a service starts.
    secrets: Arc<crate::daemon::secrets::SecretsForRun>,
    /// The app configs' values: resolved after every parse and every edit to
    /// a config file, given to a service as it starts, and kept current in the
    /// live file its runtime watches (see [`crate::daemon::config`]).
    configs: Arc<crate::daemon::config::ConfigsForRun>,
    /// Persisted stable ports for the app's frontends (see [`super::ports`]),
    /// consulted when a frontend (or frontend-hosting service) is allocated
    /// its listen address.
    frontend_ports: Arc<dyn FrontendPortStore>,
    /// The environment every process this run starts begins from, stamped onto
    /// each unit in [`Run::install_unit`]. The requesting CLI's, not the
    /// daemon's; `None` inherits the daemon's.
    env: Option<Arc<BTreeMap<String, String>>>,
    /// Whether infrastructure units have been installed at all yet.
    infra_installed: bool,
    /// The process log files and their collector; taken at teardown.
    logs: Option<RunLogs>,
    /// Each process instance’s recent output for startup diagnostics.
    tails: Tails,
    /// Orders failure messages after the failing unit's last lines.
    sync: LogSync,
    out: OutputSink,
    /// How many fences the run has put in its output ([`Run::fence`]).
    fences: u64,
    /// A weak self-handle, used to build the proxy's resolver and to let
    /// off-task readiers report readiness back into the loop. It is weak so
    /// these internal references never keep the run alive once the external
    /// handle is dropped.
    ctrl_self: mpsc::WeakSender<Control>,
    /// How services are made ready on demand.
    readier: Arc<dyn ServiceReadier>,
    /// Fired at teardown so in-flight off-task readiers abandon their readiness
    /// wait at once (rather than blocking the run's stream open until their
    /// timeout elapses).
    cancel: CancellationToken,
    /// Says component downloads in the feed while the run lasts, once its app
    /// is parsed (see `fetch_components`).
    components_feed: Option<crate::components::feed::Following>,
    /// How the API gateways are run.
    gateway: Arc<dyn GatewayServer>,
    /// Where the app's gateways bind, before the gateway set is known.
    listen_plan: ListenPlan,
    /// The gateways the app declares, from the last successful parse, with the
    /// address each binds. Empty until then — gateways start after the first
    /// parse, since a gateway's CORS policy is part of its declaration and
    /// starting one with the wrong policy would be worse than starting late.
    gateways: BTreeMap<String, ResolvedGateway>,
    /// The name of the app's only gateway, which a call naming none targets,
    /// and whose URL stands in for "the app's gateway" wherever one is needed.
    /// `None` when the app has none, or several: it has no default gateway.
    default_gateway: Option<String>,
    /// How the reverse proxy is run.
    proxy: Arc<dyn ProxyServer>,
    /// On Windows, service shutdown waits for both HTTP listeners to close.
    proxy_listeners_closed: Option<oneshot::Receiver<()>>,
    /// Where the reverse proxy binds: the run's base address, where it is also
    /// the user-facing service proxy. May be a wildcard interface — dial its
    /// advertised address.
    proxy_addr: SocketAddr,
    /// What the reverse proxy records calls between services with.
    call_tracing: CallTracing,
    /// What the services' CPU time and memory are recorded with, once the
    /// local OTLP endpoint, their metrics destination, is up.
    process_metrics: Option<Arc<ProcessMetrics>>,
    /// The socket bound at `proxy_addr` before the proxy started, for it to
    /// serve on. Taken when it starts.
    proxy_listener: Option<std::net::TcpListener>,
    /// How the database proxy is run.
    db_proxy: Arc<dyn DbProxyServer>,
    /// The address the database proxy listens on. Services are pointed at it so
    /// their SQL connections start the backing database on demand.
    db_proxy_addr: SocketAddr,
    /// Like `proxy_listener`, for the database proxy.
    db_proxy_listener: Option<std::net::TcpListener>,
    /// Where the reverse proxy takes the calls between services: on
    /// loopback, apart from the app port, so that what the app port takes
    /// is known to come from outside the app (`encore_gateway` ADR 0003).
    /// Service discovery and the gateways point here.
    calls_addr: SocketAddr,
    /// Like `proxy_listener`, for `calls_addr`.
    calls_listener: Option<std::net::TcpListener>,
    /// Where the dev dashboard shows this app, if one is wired in.
    dashboard_url: Option<String>,
    /// How the app port routes what is not a call between services: by the
    /// app's names (workspace ADR 0008), as [`Run::publish_directory`] says
    /// what they are.
    app_port: Arc<AppPort>,
    /// The port a surface's fallback port is looked for after: the app
    /// port's, as clients reach it. 0 has the OS pick one.
    fronts_after: u16,
}

/// Drives the run, reacting to control messages until it is stopped or the
/// handle is dropped.
async fn drive(mut run: Run, mut ctrl_rx: mpsc::Receiver<Control>) {
    // What is said once the run is over, which no reader may hold up.
    let out = run.out.closing();

    // Keeps this app in the secret poller's set.
    let _enrolled = run.secrets.enrolled();

    let code = match orchestrate(&mut run, &mut ctrl_rx).await {
        Ok(()) => 0,
        Err(err) => {
            // A run that stops after it started (a proxy that exits, say)
            // did not fail to start.
            if !run.mode.is_test() && !run.started {
                crate::daemon::workspace::session_failed(&err);
            }
            out.error(format!("run failed: {err}")).await;
            1
        }
    };

    // Teardown already drained the logs unless the run failed before it.
    if let Some(logs) = run.logs.take() {
        drain_logs(&run.manager, logs, &out).await;
    }
    // Done with the namespace before it says so: whatever waits for the run
    // to end, to change the namespace's data, may then.
    drop(run.namespace_use.take());
    // A test session's broker is kept in a directory that goes with the
    // session: closed, so that it is not kept open on files that are gone.
    if run.session_dir.is_some() {
        crate::daemon::infra::pubsub::close(&run.data.pubsub).await;
    }
    out.exit(code).await;
    // `run` (and its `Manager`) drop here, closing the event stream so
    // `forward_events` ends and the output channel closes.
}

/// Drains the run's logs once its processes have stopped, warning the client
/// of what they lost.
async fn drain_logs(manager: &Manager, logs: RunLogs, out: &OutputSink) {
    let losses = logs.drain(manager).await;
    if !losses.is_empty() {
        out.error(format!("warning: run logs lost: {}", losses.join("; ")))
            .await;
    }
}

mod bins;
mod ch;

/// Processes control messages, updating the run as they arrive.
///
/// The reverse proxy is started up front, with the run: if it can't be started
/// the run fails immediately, and if it later stops on its own the run ends with
/// an error. Otherwise this returns once the run is stopped — either via
/// [`Control::Stop`] or because the handle was dropped (which closes the control
/// channel and is treated as a stop). A failure starting services likewise
/// propagates as an error and ends the run.
async fn orchestrate(run: &mut Run, ctrl_rx: &mut mpsc::Receiver<Control>) -> anyhow::Result<()> {
    let mut state = State::Running;
    // The proxies start when the run starts serving (see `serve`); until
    // then there is nothing for the loop to watch of them.
    let mut proxy_task: Option<ProxyTask> = None;
    let mut db_proxy_task: Option<ProxyTask> = None;
    // Gateways come up after the first parse — a gateway's CORS policy is part
    // of its `encore.gateway.json`, so none can start before the app is read.
    let mut gateway_tasks: GatewayTasks = tokio::task::JoinSet::new();
    // Why the run ended, if something ended it.
    let mut error: Option<anyhow::Error> = None;
    // Metadata given up front (rather than parsed) is everything serving
    // needs, so a run started with it serves at once — and a failure to
    // serve fails it before it takes any control message. It is torn down
    // all the same: what serving started before it failed (a proxy, say)
    // holds the run's output open until it is stopped.
    if run.meta.is_some()
        && let Err(err) = serve(
            run,
            &mut gateway_tasks,
            &mut proxy_task,
            &mut db_proxy_task,
            false,
        )
        .await
    {
        error = Some(err);
    }

    // Sample what each unit costs the machine, for as long as the run lasts.
    tokio::spawn(super::stats::sample(
        run.manager.clone(),
        run.activity.clone(),
        run.out.sender(),
        run.cancel.clone(),
    ));

    // Periodically refresh live infra stats (object-storage bucket counts/sizes)
    // for the TUI; these change during the run, so a one-shot read won't do.
    let mut stats_ticker = tokio::time::interval(std::time::Duration::from_secs(3));
    stats_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Look for idle services often enough that the idle time means what it
    // says, however short it has been set.
    let idle_check = run
        .idle
        .map_or(IDLE_CHECK, |idle| (idle / 4).min(IDLE_CHECK));
    let mut idle_ticker =
        tokio::time::interval(idle_check.max(std::time::Duration::from_millis(10)));
    idle_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Hears of each Postgres cluster the daemon stops for being idle. If it is
    // this run's, what the run remembers of its databases no longer holds.
    let mut clusters_stopped =
        crate::daemon::infra::postgres::usage::ClusterUsage::global().stopped();
    // Likewise each ClickHouse server.
    let mut clickhouse_stopped =
        crate::daemon::infra::clickhouse::servers::ClickHouseServers::global().stopped();

    // Hears of each app whose Encore Cloud secret values changed. If it is
    // this one, a running service may be on the old values.
    let mut secrets_changed = run.secrets.changes();

    // Run until stopped, the handle is dropped, or a proxy ends on its own.
    // Remember whom (if anyone) to notify once we have stopped, plus any error
    // that ended the run.
    let reply = if error.is_some() {
        None
    } else {
        loop {
            // What the app port routes to, as the last turn left it: a
            // parse, a start, a stop.
            run.publish_directory();
            tokio::select! {
                changed = secrets_changed.recv() => match changed {
                    Ok(app) => {
                        // Another app's may be this one's under the id it
                        // was linked to since: the watcher is not the only
                        // way to hear of that.
                        let relinked = run.relink_secrets();
                        if relinked || app == run.secrets.app_id() {
                            run.refresh_stale().await;
                        }
                    }
                    // Missed some: it may have been this app's.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        run.relink_secrets();
                        run.refresh_stale().await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                },
                stopped = clickhouse_stopped.recv() => match stopped {
                    Ok(id) if id == run.cluster_id => run.clickhouse_stopped().await,
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        run.clickhouse_stopped().await
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                },
                stopped = clusters_stopped.recv() => match stopped {
                    Ok(id) if id == run.cluster_id => run.cluster_stopped().await,
                    Ok(_) => {}
                    // Missed some: it may have been this one, and making sure of a
                    // cluster that is running costs little.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        run.cluster_stopped().await
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                },
                // A proxy only finishes on its own if it failed; a clean stop tears
                // both down via the cancellation token during teardown below.
                proxy_res = finished(&mut proxy_task) => {
                    error = Some(proxy_exit_error(proxy_res, "proxy server"));
                    break None;
                }
                // A gateway only finishes on its own if it failed; the guard keeps
                // the branch disabled until at least one is running.
                Some(gateway_res) = gateway_tasks.join_next(), if !gateway_tasks.is_empty() => {
                    // One a reload retired is done, not failed.
                    if let Ok(Ok(GatewayExit::Retired)) = gateway_res {
                        continue;
                    }
                    let gateway_res = gateway_res.map(|res| res.map(|_| ()));
                    error = Some(proxy_exit_error(gateway_res, "gateway server"));
                    break None;
                }
                db_proxy_res = finished(&mut db_proxy_task) => {
                    error = Some(proxy_exit_error(db_proxy_res, "database proxy"));
                    break None;
                }
                // What the checkout's parse published: a revision to mark
                // the services whose build output changed as stale by, config
                // values, a secret's change. A revision never ends the run: a
                // parse error leaves everything running as it was.
                update = next_update(&mut run.follower) => match update {
                    Some(update) => run.follow(update).await,
                    // The parse ended (it could not go on): keep the run
                    // going on the last revision it took.
                    None => run.unfollow().await,
                },
                // Stop the services nothing has needed for a while.
                _ = idle_ticker.tick(), if run.idle.is_some() => run.reap_idle().await,
                // Refresh live infra stats for the TUI (pubsub backlog,
                // object-storage usage). The snapshot is synchronous; only asking
                // the broker, the store walk and the sends await, on owned data
                // (no `!Sync` run state held across the await).
                _ = stats_ticker.tick() => {
                    run.observe_processes().await;
                    if let Some(work) = run.infra_stats_work() {
                        if let Some((nsqd, host)) = work.pubsub {
                            let msg = resources::pubsub_stats_message(&nsqd, host).await;
                            let _ = work.tx.send(Ok(msg)).await;
                        }
                        if let Some(o) = work.objects {
                            let msg = resources::objects_stats_message(
                                o.endpoint,
                                o.buckets,
                                o.data_dir,
                            )
                            .await;
                            let _ = work.tx.send(Ok(msg)).await;
                        }
                    }
                }
                msg = ctrl_rx.recv() => {
                // A request that takes the app being served, of a run that is only
                // open, serves it first. While the source does not parse it is
                // answered with that, and the run goes on.
                if msg.as_ref().is_some_and(Control::needs_serving) && !run.serving {
                    let watch = run.watch;
                    if let Err(err) = serve(
                        run,
                        &mut gateway_tasks,
                        &mut proxy_task,
                        &mut db_proxy_task,
                        watch,
                    )
                    .await
                    {
                        error = Some(err);
                        break None;
                    }
                    if !run.serving {
                        if let Some(msg) = msg {
                            run.unserved(msg).await;
                        }
                        continue;
                    }
                }
                match msg {
                    Some(Control::Open(reply)) => {
                        if let Err(err) = open(run).await {
                            error = Some(err);
                            break None;
                        }
                        let _ = reply.send(());
                    }
                    Some(Control::Serve(reply)) => {
                        let watch = run.watch;
                        if let Err(err) = serve(
                            run,
                            &mut gateway_tasks,
                            &mut proxy_task,
                            &mut db_proxy_task,
                            watch,
                        )
                        .await
                        {
                            error = Some(err);
                            break None;
                        }
                        let _ = reply.send(run.serving);
                    }
                    Some(Control::Parse(reply)) => {
                        if let Err(err) = open(run).await {
                            error = Some(err);
                            break None;
                        }
                        if let Err(err) = serve(
                            run,
                            &mut gateway_tasks,
                            &mut proxy_task,
                            &mut db_proxy_task,
                            false,
                        )
                        .await
                        {
                            error = Some(err);
                            break None;
                        }
                        let _ = reply.send(());
                    }
                    Some(Control::EnsureService(name, cause, reply)) => {
                        run.ensure_service(name, cause, reply).await;
                    }
                    Some(Control::Ready(reply)) => {
                        run.ready(reply).await;
                    }
                    Some(Control::EnsureFrontend(name, unreachable, cause, reply)) => {
                        run.ensure_frontend(name, unreachable, cause, reply).await;
                    }
                    Some(Control::FrontendReady(name, attempt, result)) => {
                        run.frontend_ready(name, attempt, result).await;
                    }
                    Some(Control::Command(command)) => {
                        run.command(command).await;
                    }
                    Some(Control::Broker(event)) => {
                        run.broker_event(event).await;
                    }
                    Some(Control::ServiceReady(name, start, result)) => {
                        run.service_ready(name, start, result).await;
                    }
                    Some(Control::CandidateReady(name, attempt, result)) => {
                        run.candidate_ready(name, attempt, result).await;
                    }
                    Some(Control::UnitDown(unit, instance)) => run.unit_down(&unit, instance),
                    Some(Control::WorkersReplaced(name, failures)) => {
                        run.workers_replaced(&name, failures).await;
                    }
                    Some(Control::EnsureDatabase(name, user, reply)) => {
                        run.ensure_database(name, user, reply).await;
                    }
                    Some(Control::DatabaseReady(name, result)) => {
                        run.database_ready(name, result).await;
                    }
                    Some(Control::MigrateDatabase(name, reply)) => {
                        run.migrate_database(name, reply).await;
                    }
                    Some(Control::CheckMigrations) => {
                        let names = run.db_backends.keys().cloned().collect();
                        run.check_migrations(names);
                        run.clickhouse_migrations_moved();
                    }
                    Some(Control::EnsureClickHouse(database, reply)) => {
                        run.ensure_clickhouse(database, reply).await;
                    }
                    Some(Control::ClickHouseReady(database, result)) => {
                        run.clickhouse_ready(database, result).await;
                    }
                    Some(Control::MigrateClickHouse(name, reply)) => {
                        run.migrate_clickhouse(name, reply).await;
                    }
                    Some(Control::ClickHouseMigrationsChecked(check, checked)) => {
                        run.clickhouse_migrations_checked(check, checked).await;
                    }
                    Some(Control::MigrationsChecked(check, checked)) => {
                        run.migrations_checked(check, checked).await;
                    }
                    Some(Control::State(reply)) => {
                        let _ = reply.send(state);
                    }
                    Some(Control::Attach(attach, reply)) => {
                        let _ = reply.send(run.attach(attach).await);
                    }
                    Some(Control::Detach(client)) => {
                        run.detach(client).await;
                    }
                    Some(Control::Reset(env, redact, reply)) => {
                        run.reset(env, redact).await;
                        let _ = reply.send(());
                    }
                    Some(Control::Rebuild(services, reply)) => {
                        let _ = reply.send(run.rebuild_watched(&services).await);
                    }
                    // Caught up off the loop: the parse may wait a moment for
                    // its watcher to deliver what was saved just before.
                    Some(Control::Sync(reply)) => match &run.follower {
                        Some(follower) => {
                            let parse = follower.parse().clone();
                            let ctrl = run.ctrl_self.clone();
                            tokio::spawn(async move {
                                parse.sync().await;
                                if let Some(ctrl) = ctrl.upgrade() {
                                    let _ = ctrl.send(Control::Synced(reply)).await;
                                }
                            });
                        }
                        None => {
                            let _ = reply.send(run.fence().await);
                        }
                    },
                    Some(Control::Synced(reply)) => {
                        run.follow_now().await;
                        let _ = reply.send(run.fence().await);
                    }
                    Some(Control::Meta(reply)) => {
                        let _ = reply.send(run.meta.as_deref().cloned());
                    }
                    Some(Control::ParseError(reply)) => {
                        let _ = reply.send(run.parse_error.clone());
                    }
                    Some(Control::PolicyReport(reply)) => {
                        let _ = reply.send(run.policy_report.clone());
                    }
                    Some(Control::Outputs(reply)) => {
                        let _ = reply.send(run.outputs.clone());
                    }
                    #[cfg(test)]
                    Some(Control::Reload(paths, reply)) => {
                        run.reparse(paths).await;
                        run.rebuild(&[]).await;
                        let _ = reply.send(());
                    }
                    #[cfg(test)]
                    Some(Control::Change(paths, reply)) => {
                        run.reparse(paths).await;
                        let _ = reply.send(());
                    }
                    #[cfg(test)]
                    Some(Control::Watched(paths, reply)) => {
                        use crate::daemon::parser::watch::{
                            changes_secrets, is_secrets_file, ChangeBatch,
                        };
                        // As the watcher hands them over.
                        let secrets = paths.iter().any(|p| changes_secrets(p));
                        let paths = paths.into_iter().filter(|p| !is_secrets_file(p)).collect();
                        if let Some(follower) = &run.follower {
                            let parse = follower.parse().clone();
                            parse
                                .changed(ChangeBatch {
                                    paths,
                                    secrets,
                                    ..Default::default()
                                })
                                .await;
                        }
                        run.follow_now().await;
                        let _ = reply.send(());
                    }
                    #[cfg(test)]
                    Some(Control::FrontendReadyTimeout(timeout, reply)) => {
                        run.frontend_ready_timeout = timeout;
                        let _ = reply.send(());
                    }
                    #[cfg(test)]
                    Some(Control::Given(name, reply)) => {
                        let given = run.service_exec(&name).map(|exec| {
                            (exec.gateway_urls().clone(), exec.frontend_origins().clone())
                        });
                        let _ = reply.send(given);
                    }
                    Some(Control::Stop(reply)) => break Some(reply),
                    Some(Control::StopBecause(why, reply)) => {
                        run.out.notice(why).await;
                        break Some(reply);
                    }
                    None => break None,
                }
                }
            }
            // Serving was asked for while the source did not parse, and a
            // reload has just fixed it.
            if run.serve_wanted && !run.serving && run.parse_failure.is_none() {
                let watch = run.watch;
                if let Err(err) = serve(
                    run,
                    &mut gateway_tasks,
                    &mut proxy_task,
                    &mut db_proxy_task,
                    watch,
                )
                .await
                {
                    error = Some(err);
                    break None;
                }
            }
            // A reload may have changed what serves a gateway: a stock one now
            // hosted by a service, a program's service, a stock one's routes.
            // (An arm that `continue`s skips this, but no reload happens in one.)
            if run.serving && std::mem::take(&mut run.gateways_changed) {
                run.reconcile_gateways(&mut gateway_tasks).await;
            }
            // Whether the parse is to parse a change at once for this run:
            // while it has a client, or keeps something up itself.
            run.update_eager();
        }
    };

    state = State::Stopped;
    // One signal tears the run down: it stops the proxy (which then drains) and
    // makes any in-flight off-task readier abandon its readiness wait, so the
    // readier drops its `manager` clone promptly instead of running to timeout
    // and holding the event stream (and thus the run's output) open.
    run.cancel.cancel();
    // Downloads go on (a prefetch outlives the run), but are no longer said
    // in its output, which is about to say the run stopped.
    run.components_feed = None;
    let drain_proxies = async {
        for task in [proxy_task, db_proxy_task].into_iter().flatten() {
            let _ = task.await;
        }
    };
    let stop_services = async {
        // Flush the last process metrics before stopping the services.
        if let Some(metrics) = run.process_metrics.take() {
            let flush =
                tokio::time::timeout(encore_gateway::edge::FLUSH_BUDGET, metrics.shutdown());
            if flush.await.is_err() {
                tracing::warn!("stopped before the last process metrics were exported");
            }
        }
        let _ = run.manager.shutdown().await;
    };
    if cfg!(windows) {
        // Close admission before signalling services. Requests already in
        // flight can wait for that signal, so drain them concurrently.
        if let Some(closed) = run.proxy_listeners_closed.take() {
            let _ = closed.await;
        }
        tokio::join!(drain_proxies, stop_services);
    } else {
        drain_proxies.await;
        stop_services.await;
    }
    // Then the processes' last lines (a crash's included) reach the client,
    // unless it has stopped reading: the run is stopped, and holds no less
    // for its reader holding the stream.
    let out = run.out.closing();
    if let Some(logs) = run.logs.take() {
        drain_logs(&run.manager, logs, &out).await;
    }
    out.status(format!("==> {}", state.describe())).await;
    // Reply only now that teardown is complete, so `stop()` callers know the
    // run has fully stopped when their call returns.
    if let Some(reply) = reply {
        let _ = reply.send(());
    }
    match error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Where what the namespace's Pub/Sub broker reports goes while the session
/// serves it: to the run ([`Run::broker_event`]), in the order reported, so
/// that a delivery's end follows its start. What it has no use for — a
/// publish, which the deliveries it leads to show — is dropped here.
fn broker_sink(ctrl: mpsc::WeakSender<Control>) -> resources::BrokerSink {
    use encore_infra_emu::nsq::Event;
    Arc::new(move |event: Event| {
        let ctrl = ctrl.clone();
        Box::pin(async move {
            if matches!(event, Event::Published { .. }) {
                return;
            }
            // The run has ended if the handle is gone; nothing to tell.
            if let Some(ctrl) = ctrl.upgrade() {
                let _ = ctrl.send(Control::Broker(event)).await;
            }
        })
    })
}

/// The first id a delivery is shown under as a request: far above any the
/// proxy hands out, which count from zero.
const FIRST_DELIVERY_ID: u64 = 1 << 62;

/// How long a delivery the run follows goes without an end before the run
/// asks the broker whether it is still in flight.
/// Shorter in tests, which wait it out.
const LOST_DELIVERY_AGE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(100)
} else {
    std::time::Duration::from_secs(60)
};

/// A delivery attempt in flight, as the feed shows it.
struct ShownDelivery {
    /// The request id it is shown under.
    id: u64,
    service: String,
    started: std::time::Instant,
}

/// The id of the problem a parse error is reported under. There is only ever
/// one: the app parses or it doesn't.
const PARSE_PROBLEM: &str = "parse";

/// The id of the problem the app's config values have, when they have one.
const CONFIG_PROBLEM: &str = "config";

/// How long a database's failed start answers further connections, before one
/// starts it again. Long enough to take a burst of connections, short enough
/// that whoever fixed the cause and tries again is not told the old news.
/// Shorter in tests, which wait it out.
const FAILED_START_HOLD: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(300)
} else {
    std::time::Duration::from_secs(5)
};

/// Why a start of service `name` failed whose process came up and then
/// exited before the run heard it was up.
fn exited_as_it_started(name: &str) -> ResolveError {
    ResolveError::StartFailed {
        service: name.to_string(),
        detail: "it exited as it started".to_string(),
    }
}

/// The id of the problem a database that failed to start is reported under.
/// The problem of the app's cluster running on an earlier build of Postgres.
const EARLIER_POSTGRES_PROBLEM: &str = "postgres/earlier-build";

fn database_problem(name: &str) -> String {
    format!("database/{name}")
}

/// A reference to the app's resource of `kind` named `name`.
fn resource_ref(kind: RunResourceKind, name: &str) -> RunResourceRef {
    RunResourceRef {
        kind: kind as i32,
        name: name.to_string(),
        parent: String::new(),
    }
}

/// What a reload came to.
#[derive(Default)]
struct ReloadOutcome {
    /// The running services and frontends it left stale.
    affected: Vec<String>,
    /// How many of `affected` are file-declared frontends.
    affected_frontends: u32,
    /// How many errors the change has. Non-zero means it was not applied.
    errors: u32,
    /// Whether it changed the frontends: added or removed one. A rebuild
    /// applies that.
    frontends_changed: bool,
}

/// What the parse published next, or never while the run follows none — so
/// it can be a `tokio::select!` branch either way. `None` once the parse has
/// ended.
async fn next_update(follower: &mut Option<Follower>) -> Option<Update> {
    match follower {
        Some(follower) => follower.next().await,
        None => std::future::pending().await,
    }
}

/// Turns the outcome of a proxy task into the error that ends the run when that
/// proxy (named `what`) stops before it was asked to.
/// A proxy server's task.
type ProxyTask = JoinHandle<anyhow::Result<()>>;

/// What a task ended with, or never when there is no task yet: for the run
/// loop to watch a proxy that may not have been started.
async fn finished(
    task: &mut Option<ProxyTask>,
) -> Result<anyhow::Result<()>, tokio::task::JoinError> {
    let result = match task.as_mut() {
        Some(task) => task.await,
        None => std::future::pending().await,
    };
    *task = None;
    result
}

/// Opens the app: follows its checkout's parse, and takes the revision it
/// is at. The first half of serving it. Errors in the source leave the run
/// open with them, following the parse for an edit to fix; a parse that
/// left nothing to work with (no source at all, a parse that panicked) ends
/// it. A no-op once open, and for a run started with its metadata.
async fn open(run: &mut Run) -> anyhow::Result<()> {
    if run.follower.is_some() || run.meta.is_some() {
        return Ok(());
    }
    let parse = match run.parse.take() {
        Some(parse) => parse,
        // Handed none: one of its own, nobody else's to read.
        None => Parse::start(
            run.app_root.clone(),
            parser::Options {
                watch: run.watch,
                idle: OWN_PARSE_IDLE,
                shutdown: run.cancel.clone(),
            },
        ),
    };
    let mut follower = parse
        .follow()
        .ok_or_else(|| anyhow::anyhow!(parse.why_ended()))?;
    // Caught up with the source as it is now: a parse that was there
    // already may have changes noted that nobody needed parsed yet. The
    // follower is then handed every revision since it followed, and takes
    // the last.
    parse.sync().await;
    let first = follower
        .next()
        .await
        .and_then(|update| update.revision)
        .ok_or_else(|| anyhow::anyhow!(parse.why_ended()))?;
    run.follower = Some(follower);
    if let Err(err) = run.take_first(first).await {
        run.follower = None;
        return Err(err);
    }
    if run.watch {
        run.out.status("watching for file changes").await;
    }
    Ok(())
}

/// Serves the app: enters its namespace, and brings up its proxies,
/// gateways and emulators, and what the attached clients keep up. A no-op
/// once serving.
///
/// A run whose app, caught up with its source, still does not parse cannot
/// serve. If it may `defer`, it stays as it is, with the errors, and serves
/// once a reload fixes them; otherwise that fails it.
async fn serve(
    run: &mut Run,
    gateway_tasks: &mut GatewayTasks,
    proxy_task: &mut Option<ProxyTask>,
    db_proxy_task: &mut Option<ProxyTask>,
    defer: bool,
) -> anyhow::Result<()> {
    if run.serving {
        return Ok(());
    }
    // What changed while the app was only open: it may be what fixes it, or
    // what breaks it.
    run.catch_up().await;
    // The source as it is now must parse. The metadata of an older version,
    // kept while it does not, is for a run already serving to go on with.
    if let Some(why) = run.parse_failure.clone() {
        if defer && run.follower.is_some() {
            run.serve_wanted = true;
            return Ok(());
        }
        anyhow::bail!(why);
    }
    if run.meta.is_none() {
        anyhow::bail!("application has not been parsed");
    }
    run.serving = true;
    run.serve_wanted = false;

    if let Some(warning) = run.secrets.prime().await {
        run.out.error(format!("warning: {warning}")).await;
    }
    // The namespace is forked, if it is new, before anything of the run's
    // reaches its data, and then kept from being forked over, emptied or
    // deleted until the run is done with it.
    // A test session reaches none of the namespace's data: its stores are
    // its own, and its databases are in the test cluster, started fresh.
    if run.mode.is_test() {
        // Its secrets' test values are the app's, committed: a file of them
        // that does not parse fails the session rather than leaving every
        // test to fail on a value that only looks wrong.
        if let Err(err) = run.secrets.for_tests() {
            anyhow::bail!("{err}");
        }
    } else {
        let (first, in_use) =
            crate::daemon::namespaces::enter(&run.app_root, &run.cluster_id).await;
        match first {
            Some(first @ crate::daemon::namespaces::FirstUse::Forked(_)) => {
                run.out
                    .notice(first.notice(&run.cluster_id.namespace))
                    .await;
            }
            Some(first) => run.out.error(first.notice(&run.cluster_id.namespace)).await,
            None => {}
        }
        run.namespace_use = in_use;
    }

    run.out
        .status(format!("==> {}", State::Running.describe()))
        .await;
    // The proxy first, since the gateways forward to it. Starting it before
    // `RunStarted` ensures `proxy_addr` is bound to a concrete port even if
    // the early bind of port 0 fell back to `start_proxy`.
    *proxy_task = Some(run.start_proxy().await?);
    // The first structured event of a serving run: its identity and entry
    // point. A workspace that is open but not serving has not sent it.
    run.out
        .started(RunStarted {
            app: namespace::app_dir_name(&run.app_root),
            namespace: run.cluster_id.namespace.clone(),
            watch: run.watch,
            proxy_url: run.app_base(),
            dashboard_url: run.dashboard_url.clone().unwrap_or_default(),
            service_idle_ms: run.idle.map_or(0, |idle| idle.as_millis() as u64),
            external_databases: run.external_databases(),
            external_topics: run.external_topics(),
        })
        .await;
    // Unlike a gateway the app port routes to *every* service, exposed or
    // not, so a non-loopback bind puts all of them on the network.
    if listen::is_externally_reachable(run.proxy_addr) {
        run.out
            .error(format!(
                "warning: the app port on {} is reachable from your network — \
                 it serves every service, and local runs require no authentication",
                run.proxy_addr
            ))
            .await;
    }

    // The database proxy routes app SQL connections, starting the backing
    // database on demand.
    *db_proxy_task = Some(run.start_db_proxy().await?);
    // The ClickHouse proxy, which the services' ClickHouse config names.
    run.start_clickhouse_proxy().await?;
    // The database units grant from what the app declares.
    run.publish_sql_access().await;
    run.publish_clickhouse_access().await;
    // The local telemetry receiver next: the gateways export their edge
    // spans to it, and services' configs name it.
    run.start_telemetry_receiver().await?;
    let declared = run.last_gateways.clone();
    let default = run.last_default_gateway.clone();
    run.start_gateways(gateway_tasks, &declared, default)
        .await?;
    // The gateways just started are the ones the app declares.
    run.gateways_changed = false;
    // The emulators before any service, so their endpoints are in the
    // services' configs.
    run.start_objects().await?;
    run.start_pubsub().await?;
    run.start_cache().await?;
    run.clear_binaries();
    run.align_sdks().await;
    // Say what the app is made of before any of it starts, so what is never
    // started still shows — as cold.
    run.announce_cold().await;
    // Each web surface's stable port, which starts it on the first
    // connection.
    run.bind_fronts().await;
    // What the run itself keeps up, if it was started with a service set or
    // frontends of its own. A workspace starts nothing here: each client
    // says what it wants.
    run.start_own_pin().await?;
    // What the clients that attached while the source did not parse asked
    // to have kept up.
    run.start_pins(false).await;
    run.started = true;
    Ok(())
}

fn proxy_exit_error(
    res: Result<anyhow::Result<()>, tokio::task::JoinError>,
    what: &str,
) -> anyhow::Error {
    match res {
        Ok(Ok(())) => anyhow::anyhow!("{what} stopped unexpectedly"),
        Ok(Err(err)) => err.context(format!("{what} failed")),
        Err(err) => anyhow::anyhow!("{what} task failed: {err}"),
    }
}

/// The total number of infrastructure resources across all kinds.
fn resource_count(r: &Resources) -> usize {
    r.sql_databases.len()
        + r.clickhouse_databases.len()
        + r.buckets.len()
        + r.pubsub_topics.len()
        + r.pubsub_subscriptions.len()
        + r.redis_databases.len()
        + r.cron_jobs.len()
        + r.metrics.len()
        + r.secrets.len()
        + r.configs.len()
}

/// Brings a database up on demand for the database proxy: starts the database
/// `unit` through the manager (its required cluster activates first, then the
/// database provisions and migrates inline), then reads the resolved backend
/// connection from the shared infrastructure outputs.
///
/// Run off the driver loop because provisioning and migrations can be slow; the
/// `cancel` token lets it abandon a slow startup promptly when the run is
/// tearing down rather than block teardown.
async fn start_database(
    manager: Manager,
    outputs: SharedOutputs,
    db_name: String,
    unit: String,
    roles: bool,
    cancel: CancellationToken,
) -> Result<DatabaseBackend, DbResolveError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(DbResolveError::Shutdown),
        res = manager.start(unit.as_str()) => {
            res.map_err(|err| DbResolveError::StartFailed {
                database: db_name.clone(),
                detail: err.to_string(),
                migration: failed_migrating(&err),
            })?;
        }
    }

    let out = outputs.lock().unwrap();
    let cluster = out
        .sql_cluster
        .as_ref()
        .ok_or_else(|| DbResolveError::StartFailed {
            database: db_name.clone(),
            detail: "the SQL cluster is not available".to_string(),
            migration: false,
        })?;
    let conn = out
        .sql_databases
        .get(&db_name)
        .ok_or_else(|| DbResolveError::StartFailed {
            database: db_name.clone(),
            detail: "the database was not provisioned".to_string(),
            migration: false,
        })?;
    Ok(DatabaseBackend {
        host: cluster.host.clone(),
        superuser_username: conn.username.clone(),
        superuser_password: conn.password.clone(),
        tls: cluster.tls,
        cloud_name: conn.cloud_name.clone(),
        roles,
    })
}

/// The services `meta` declares.
fn declared_services(meta: Option<&AppProto>) -> BTreeSet<String> {
    meta.and_then(|m| m.data.resources.as_ref())
        .map(|r| r.services.keys().cloned().collect())
        .unwrap_or_default()
}

/// The SQL databases `meta` declares.
fn declared_databases(meta: Option<&AppProto>) -> BTreeSet<String> {
    meta.and_then(|m| m.data.resources.as_ref())
        .map(|r| r.sql_databases.keys().cloned().collect())
        .unwrap_or_default()
}

/// How database `name` is declared in `meta`: its migrations among it.
fn database_def<'a>(
    meta: Option<&'a AppProto>,
    name: &str,
) -> Option<&'a encore_lib::metapb::SqlDatabaseDef> {
    meta?
        .data
        .resources
        .as_ref()?
        .sql_databases
        .get(name)?
        .def
        .as_ref()
}

/// Whether `err` comes down to a database's migrations failing: to apply, or
/// to be read.
fn failed_migrating(err: &(dyn std::error::Error + 'static)) -> bool {
    use crate::daemon::infra::postgres::setup::SetupError;
    let mut cause = Some(err);
    while let Some(err) = cause {
        if let Some(setup) = err.downcast_ref::<SetupError>() {
            return matches!(
                setup,
                SetupError::Migration { .. } | SetupError::MigrationSource { .. }
            );
        }
        cause = err.source();
    }
    false
}

impl Run {
    /// Takes the first revision of the checkout's parse: the metadata and
    /// fingerprints the run starts from.
    ///
    /// The diagnostics are rendered (rustc-style, colored when the client asked
    /// for it) and streamed to the client as stderr. Errors in them leave the
    /// run open with them (`parse_failure`): a later revision may fix them,
    /// and serving waits for one that does. A source with no files at all is
    /// an error that ends the run.
    async fn take_first(&mut self, revision: Arc<Revision>) -> anyhow::Result<()> {
        let digest = self.digest(&revision, true).await?;
        if let Some(needs) = digest.needs.clone() {
            self.fetch_components(needs);
        }

        if revision.is_empty() {
            anyhow::bail!("no source files found in {}", self.app_root.display());
        }
        let Digest {
            parse_out,
            fingerprints,
            frontends,
            gateways,
            default_gateway,
            routes,
            services,
            launch_envs,
            launch_env_errors,
            ..
        } = digest;

        self.stream_diagnostics(&parse_out, true).await;
        self.report_policies(&parse_out).await;
        self.launch_envs = launch_envs;
        if parse_out.error_count > 0 {
            self.report_parse_problem(&parse_out).await;
            // Kept, with what is wrong, so that an edit can fix it: a run
            // that is only open stays open with the errors, and serving
            // catches up with the source first.
            self.parse_error = revision.error_message();
            self.parse_failure = Some(format!(
                "the application has {} error(s)",
                parse_out.error_count
            ));
            return Ok(());
        }
        for w in revision.clients_warnings.iter() {
            self.out.error(format!("generated clients: {w}")).await;
        }
        for err in launch_env_errors {
            self.out.error(err).await;
        }

        self.services = services;

        let resources = parse_out.meta.data.resources.as_ref();
        let svc_count = resources.map(|r| r.services.len()).unwrap_or(0);
        let resource_count = resources.map(resource_count).unwrap_or(0);
        // Frontends are reported only when present, keeping the familiar
        // two-count summary for apps without any.
        let fe_count = resources.map(|r| r.frontends.len()).unwrap_or(0);
        let fe_suffix = if fe_count > 0 {
            format!(", {fe_count} frontend(s)")
        } else {
            String::new()
        };
        self.out
            .status(format!(
                "parsed application: {svc_count} service(s), {resource_count} resource(s){fe_suffix}"
            ))
            .await;
        self.meta = Some(Arc::new(parse_out.meta));
        // Before any service starts, so the first is given the values.
        if let Some(configs) = revision.configs(&self.mode.config_target()) {
            self.refresh_configs(configs).await;
        }
        self.publish_sql_access().await;
        // A gateway whose services answer CORS trusts no origin of another
        // page to write unless its CSRF check lists it (gateway ADR 0010),
        // which an app that took CORS out of the gateway may not expect.
        for gw in gateways
            .iter()
            .filter(|gw| gw.cors_off() && gw.csrf.is_none())
        {
            let file = match gw.host {
                ir::GatewayHost::Service(_) => "encore.service.json",
                _ => "encore.gateway.json",
            };
            let file = std::path::Path::new(&gw.root_dir).join(file);
            let summary = format!(
                "gateway {}: cross-origin POST, PUT, PATCH and DELETE requests are refused",
                gw.name
            );
            let rendered = format!(
                "warning: {summary}\n  --> {file}\n   = note: its CORS is off, so its CSRF check \
                 trusts only the origins listed in `csrf.trusted_origins`, of which there are \
                 none: a page of another origin gets 403 before the service sees its request\n   \
                 = help: list your frontends' origins in `\"csrf\": {{ \"trusted_origins\": \
                 [...] }}`, set `\"csrf\": false` if your services check where requests come \
                 from themselves, or give `\"csrf\": {{}}` to keep the check as it is\n",
                file = file.display(),
            );
            self.out.diagnostic(true, summary, rendered, false).await;
        }
        self.last_fingerprints = fingerprints;
        self.last_frontends = frontends;
        self.hosted_gateways.set(&gateways);
        self.last_gateways = gateways;
        self.last_default_gateway = default_gateway;
        self.set_routes(routes).await;
        Ok(())
    }

    /// What the run makes of `revision` ([`Digest`]), on the blocking pool.
    async fn digest(&mut self, revision: &Arc<Revision>, first: bool) -> anyhow::Result<Digest> {
        let (revision, app_root, color) = (revision.clone(), self.app_root.clone(), self.color);
        let previous = self.meta.clone();
        tokio::task::spawn_blocking(move || {
            Digest::of(&revision, &app_root, color, first, previous.as_deref())
        })
        .await
        .context("parser task panicked")
    }

    /// Starts installing the components the app needs and doesn't have, in
    /// the background, so that the first database or build that needs one
    /// doesn't wait for it; and says in the feed what is downloaded while the
    /// run lasts, whoever started it.
    fn fetch_components(&mut self, needs: std::collections::BTreeMap<String, String>) {
        let installer = crate::components::Installer::global();
        let host = encore_lib::components::Platform::host();
        // Not one the installation has, or a variable names
        // (ENCORE_POSTGRES_ROOT, say), which the store's would not be used
        // for.
        let provided = |name: &str| {
            crate::components::runtimes::local(name, host)
                || crate::components::runtimes::available(name)
        };
        for name in needs.keys().filter(|name| !provided(name)) {
            installer.prefetch(name, host);
        }
        if self.components_feed.is_some() {
            return;
        }
        let out = self.out.clone();
        self.components_feed = Some(crate::components::feed::follow(&installer, move |line| {
            let out = out.clone();
            async move {
                match line {
                    crate::components::feed::Line::Note(text) => out.notice(text).await,
                    crate::components::feed::Line::Error(text) => out.error(text).await,
                }
            }
        }));
    }

    /// Reports what the app's policies make of a parse, when it is not what
    /// was last reported: findings appearing, changing, or going away. A
    /// policy never fails the parse, so this is reported whether it parsed
    /// or not, beside its diagnostics rather than among them.
    async fn report_policies(&mut self, out: &parser::ParseOutput) {
        if out.policy == self.policy_report {
            return;
        }
        self.policy_report = out.policy.clone();
        self.out.policy_report(out.policy.clone()).await;
    }

    /// Reports a parse's errors as a problem too: one stays wrong until the
    /// code is fixed, however far the feed scrolls on. The problem says
    /// whether the previous build keeps serving meanwhile.
    async fn report_parse_problem(&mut self, out: &parser::ParseOutput) {
        let detail = out
            .diagnostics
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n\n");
        self.out
            .problem(RunProblem {
                id: PARSE_PROBLEM.to_string(),
                kind: RunProblemKind::Parse as i32,
                summary: match out.error_count {
                    1 => "1 error".to_string(),
                    n => format!("{n} errors"),
                },
                detail,
                previous_build: self.serving,
                ..Default::default()
            })
            .await;
    }

    /// Streams a parse's warnings, rendered diagnostics, and explain-footer to
    /// the client as stderr. Shared by the initial [`parse`](Self::parse) and
    /// each [`reload`](Self::reload). Takes `&mut self` (though it only reads) so
    /// the surrounding future stays `Send` despite the `!Sync` salsa database
    /// the run now holds.
    ///
    /// `fatal` marks whether these errors prevent the app from running (the
    /// initial parse) or the previous version keeps running (a reload); the TUI
    /// uses it to choose the full Problems view vs a banner.
    async fn stream_diagnostics(&mut self, out: &parser::ParseOutput, fatal: bool) {
        for warning in &out.warnings {
            self.out
                .diagnostic(true, warning.to_string(), String::new(), false)
                .await;
        }
        for diagnostic in &out.diagnostics {
            let rendered = diagnostic.to_string();
            let summary = rendered.lines().next().unwrap_or_default().to_string();
            self.out.diagnostic(false, summary, rendered, fatal).await;
        }
        // The "try `encore explain ENC####`" trailer, shown after the snippets.
        // A pointer, not a further error.
        if let Some(footer) = &out.footer {
            self.out.notice(footer).await;
        }
    }

    /// Takes the app's config values as the session resolved them, rewriting
    /// the live file its services watch if they changed, and reports what is
    /// wrong with them — as diagnostics, and as a problem until it is fixed. A
    /// config whose value is wrong keeps the last right one it had in running
    /// services.
    async fn refresh_configs(&mut self, resolution: &encore_appconfig::files::Resolution) {
        let refresh = self.configs.refresh(resolution);
        if let Some(err) = refresh.write_error {
            self.out.error(format!("config: {err}")).await;
        }
        if let Some(diagnostics) = refresh.diagnostics {
            use encore_appconfig::files::Severity;
            let mut errors = Vec::new();
            for diagnostic in &diagnostics {
                let (summary, rendered) = crate::daemon::config::render(diagnostic);
                let warning = diagnostic.severity == Severity::Warning;
                if !warning {
                    errors.push(rendered.clone());
                }
                self.out.diagnostic(warning, summary, rendered, false).await;
            }
            if errors.is_empty() {
                if std::mem::take(&mut self.config_problem) {
                    self.out.problem_resolved(CONFIG_PROBLEM).await;
                }
            } else {
                self.out
                    .problem(RunProblem {
                        id: CONFIG_PROBLEM.to_string(),
                        kind: RunProblemKind::Config as i32,
                        summary: match errors.len() {
                            1 => "1 config error".to_string(),
                            n => format!("{n} config errors"),
                        },
                        detail: errors.join("\n"),
                        // Running services keep the last valid values.
                        previous_build: true,
                        ..Default::default()
                    })
                    .await;
                self.config_problem = true;
            }
        }
        for key in refresh.updated {
            self.out
                .notice(format!("config {key} updated in running services"))
                .await;
        }
    }

    /// Takes what the parse published: a secret's change, config values, a
    /// revision to reload from.
    async fn follow(&mut self, update: Update) {
        // A secret's value changing needs no parse: what runs is compared
        // with what it started with. The app may have been linked to Encore
        // Cloud, or unlinked, too: its values are then another app's.
        if update.secrets {
            self.relink_secrets();
            self.refresh_stale().await;
        }
        let Some(revision) = update.revision.clone() else {
            return;
        };
        if update.reparsed {
            self.reload(update).await;
            return;
        }
        // Only config files taken in: their values reach running services
        // through their live file. While the source doesn't parse, the run
        // goes on with the values of the last parse that did, as with its
        // build.
        if self.parse_error.is_none()
            && let Some(configs) = revision.configs(&self.mode.config_target())
        {
            self.refresh_configs(configs).await;
        }
    }

    /// Follows the app being linked to Encore Cloud, or unlinked, while it
    /// runs ([`SecretsForRun::relink`](crate::daemon::secrets::SecretsForRun::relink)).
    /// Returns whether it was: what a service would start with is then
    /// another app's values, as far as they are known. The rest are fetched
    /// without holding the run up, and the manager tells the run when they
    /// change what is known, as it does for a sync.
    fn relink_secrets(&self) -> bool {
        if !self.secrets.relink() {
            return false;
        }
        let secrets = Arc::clone(&self.secrets);
        let out = self.out.closing();
        tokio::spawn(async move {
            if let Some(warning) = secrets.prime().await {
                out.error(format!("warning: {warning}")).await;
            }
        });
        true
    }

    /// Puts a fence in the output, after everything the run has reported so
    /// far, returning which one it is: the first is 1. A reader that has read
    /// that many has read all of what came before ([`super::fence`]).
    async fn fence(&mut self) -> u64 {
        self.fences += 1;
        self.out.send(super::fence()).await;
        self.fences
    }

    /// Takes whatever the parse has published that the run has not taken.
    async fn follow_now(&mut self) {
        let update = self.follower.as_mut().and_then(Follower::try_next);
        if let Some(update) = update {
            self.follow(update).await;
        }
    }

    /// Lets go of a parse that has ended: the run goes on with the last
    /// revision it took, and is stale on no change from here on.
    async fn unfollow(&mut self) {
        let Some(follower) = self.follower.take() else {
            return;
        };
        self.out
            .error(format!(
                "reload: {}; changes to the source are no longer followed",
                follower.parse().why_ended()
            ))
            .await;
    }

    /// Tells the parse whether to parse a change at once for this run:
    /// while a client is attached, or the run keeps something up itself.
    /// Otherwise a change is noted, and parsed when someone needs it.
    fn update_eager(&mut self) {
        let eager = !self.clients.is_empty() || self.own_pin.is_some();
        if let Some(follower) = &mut self.follower {
            follower.set_eager(eager);
        }
    }

    /// Has the parse take in what changed while nobody needed it, if
    /// anything did, and takes the revision. Called wherever the app's
    /// metadata is about to be used on someone's behalf: a client attaching,
    /// a cold service starting, a rebuild.
    async fn catch_up(&mut self) {
        let Some(parse) = self.follower.as_ref().map(|f| f.parse().clone()) else {
            return;
        };
        parse.catch_up().await;
        self.follow_now().await;
    }

    /// Test-only: has the parse re-parse `paths` now, and takes the
    /// revision.
    #[cfg(test)]
    async fn reparse(&mut self, paths: Vec<PathBuf>) {
        let Some(parse) = self.follower.as_ref().map(|f| f.parse().clone()) else {
            return;
        };
        parse.reparse(paths).await;
        self.follow_now().await;
    }

    /// Takes a revision of the parse that re-parsed the source: works out
    /// which running services the change left stale. Nothing is rebuilt or
    /// restarted — that is for a client to ask for ([`rebuild`](Self::rebuild))
    /// — and a stale service goes on answering from the build it has. Never
    /// ends the run: on a parse error nothing changes and the diagnostics are
    /// streamed.
    ///
    /// The whole of it is bracketed by a pair of [`RunReload`] messages, so a
    /// client can show what the change set off as one piece.
    async fn reload(&mut self, update: Update) {
        let Some(revision) = update.revision else {
            return;
        };
        self.reload_seq += 1;
        let id = self.reload_seq;
        let paths = update
            .paths
            .iter()
            .map(|p| {
                p.strip_prefix(&self.app_root)
                    .unwrap_or(p)
                    .display()
                    .to_string()
            })
            .collect();
        self.out
            .reload(RunReload {
                id,
                paths,
                ..Default::default()
            })
            .await;
        let outcome = self.apply_reload(revision).await;
        let total = self
            .meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .map_or(0, |r| r.services.len() as u32);
        self.out
            .reload(RunReload {
                id,
                ended: true,
                affected: outcome.affected,
                affected_frontends: outcome.affected_frontends,
                total,
                errors: outcome.errors,
                frontends_changed: outcome.frontends_changed,
                ..Default::default()
            })
            .await;
    }

    /// The body of [`reload`](Self::reload): take the revision, then mark
    /// what changed.
    async fn apply_reload(&mut self, revision: Arc<Revision>) -> ReloadOutcome {
        let digest = match self.digest(&revision, false).await {
            Ok(digest) => digest,
            Err(err) => {
                // The run keeps serving the last good build.
                self.out.error(format!("reload: {err}")).await;
                return ReloadOutcome {
                    errors: 1,
                    ..Default::default()
                };
            }
        };
        let Digest {
            parse_out,
            fingerprints,
            frontends,
            gateways,
            default_gateway,
            routes,
            services,
            launch_envs,
            launch_env_errors,
            ..
        } = digest;
        self.launch_envs = launch_envs;
        self.services = services;
        for err in launch_env_errors {
            self.out.error(format!("reload: {err}")).await;
        }

        self.stream_diagnostics(&parse_out, false).await;
        self.report_policies(&parse_out).await;
        if parse_out.error_count > 0 {
            self.report_parse_problem(&parse_out).await;
            let errors = parse_out.error_count as u32;
            self.parse_error = revision.error_message();
            self.parse_failure = Some(format!("the application has {errors} error(s)"));
            return ReloadOutcome {
                errors,
                ..Default::default()
            };
        }
        self.parse_failure = None;
        if self.parse_error.take().is_some() {
            self.out.problem_resolved(PARSE_PROBLEM).await;
        }
        for w in revision.clients_warnings.iter() {
            self.out.error(format!("generated clients: {w}")).await;
        }
        // A database that is up has pending what was added to its migrations,
        // or no longer what was taken away.
        let moved: Vec<String> = self
            .db_backends
            .keys()
            .filter(|name| {
                database_def(self.meta.as_deref(), name)
                    != database_def(Some(&parse_out.meta), name)
            })
            .cloned()
            .collect();
        let hosts_before: BTreeSet<String> = self.frontend_hosts().into_iter().collect();
        // What the change took out of the app, to be forgotten below.
        let gone_services: Vec<String> = declared_services(self.meta.as_deref())
            .difference(&declared_services(Some(&parse_out.meta)))
            .cloned()
            .collect();
        let gone_databases: Vec<String> = declared_databases(self.meta.as_deref())
            .difference(&declared_databases(Some(&parse_out.meta)))
            .cloned()
            .collect();
        let clickhouse_before: BTreeSet<String> = self
            .meta
            .as_deref()
            .map(crate::daemon::infra::clickhouse::database_names)
            .unwrap_or_default()
            .into_iter()
            .collect();
        self.meta = Some(Arc::new(parse_out.meta));
        // The change may declare a config, or change one's schema.
        if let Some(configs) = revision.configs(&self.mode.config_target()) {
            self.refresh_configs(configs).await;
        }
        self.check_migrations(moved);
        self.publish_sql_access().await;
        self.last_fingerprints = fingerprints;
        // The gateways a service hosts are served by its process, which is
        // stale when what it serves them with changes. The run loop then
        // reconciles the listeners with the gateways read here
        // (`reconcile_gateways`); until it has, a listener whose gateway its
        // service no longer hosts refuses its requests rather than hand them
        // to the service without the gateway's routes and Middleware.
        self.hosted_gateways.set(&gateways);
        self.last_gateways = gateways;
        self.last_default_gateway = default_gateway;
        self.gateways_changed = true;
        self.set_routes(routes).await;
        // The change may be what makes a database start: its last failure
        // is no answer to the next connection.
        self.db_failed.clear();

        // Stop services that no longer exist in the app: whatever the run holds
        // of one — a process up or on its way, a new build beside it, the
        // address it was given — so that nothing routes to it or starts it
        // again. A service is gone for good; its address goes with it, which
        // is what a request would otherwise start it at.
        let running: BTreeSet<String> = self
            .ready
            .iter()
            .chain(self.starting.keys())
            .chain(self.candidates.keys())
            .chain(self.addrs.keys())
            .filter(|name| !self.is_known_service(name))
            .cloned()
            .collect();
        for name in &running {
            let was_up = self.ready.contains(name)
                || self.starting.contains_key(name)
                || self.candidates.contains_key(name);
            self.stop_service(name).await;
            if was_up {
                self.out
                    .notice(format!("stopped removed service {name}"))
                    .await;
            }
        }
        let forgotten: BTreeSet<String> = running.into_iter().chain(gone_services).collect();
        for name in forgotten {
            // Its unit goes too, with any instance still on its way down
            // seen out in the background.
            if self.units.remove(&UnitName::from(name.as_str())).is_some() {
                let _ = self.manager.retire(name.as_str()).await;
            }
            self.activity.lock().unwrap().remove(&name);
            self.out.service_removed(name, false).await;
        }
        for name in gone_databases {
            self.forget_database(&name).await;
        }
        self.clickhouse_reloaded(clickhouse_before).await;
        // Workers gone from the source, or whose service is.
        self.retire_undeclared_workers().await;

        // The frontends as the source now declares them. Their units are left
        // as they are until a rebuild: one added or removed is applied then,
        // and a running one launched otherwise now is stale until then
        // (`refresh_stale`). Never on source edits (their dev servers
        // self-watch), and never without being asked.
        let hosts_after: BTreeSet<String> = self.frontend_hosts().into_iter().collect();
        let frontends_changed = hosts_before != hosts_after || self.frontends_differ(&frontends);
        self.pending_frontends = Some(frontends);
        // A change may have declared the app's first bucket, topic or Redis
        // database. Their servers are started as the first parse starts them,
        // before anything is rebuilt: a service is given what is running when
        // its unit is built, and one built without the object storage
        // emulator, say, has no buckets at all. One already running is left
        // as it is.
        if self.serving {
            self.start_declared_infra().await;
        }
        // A change may have added services or databases; show them, cold.
        self.announce_cold().await;
        // And services a client's service set now selects, or no longer can.
        self.refresh_pins().await;

        // Which running services and frontends are now behind the source?
        let stale = self.refresh_stale().await;
        let frontends = stale
            .iter()
            .filter(|name| !self.declares_service(name))
            .count();
        self.out
            .status(match (stale.len() - frontends, frontends) {
                (0, 0) => "reloaded: no running services affected".to_string(),
                (n, 0) => format!("reloaded: {n} running service(s) are stale"),
                (0, f) => format!("reloaded: {f} running frontend(s) are stale"),
                (n, f) => {
                    format!("reloaded: {n} running service(s) and {f} frontend(s) are stale")
                }
            })
            .await;
        ReloadOutcome {
            affected: stale,
            affected_frontends: frontends as u32,
            errors: 0,
            frontends_changed,
        }
    }

    /// Whether `new` differs from the frontends the run serves in what a
    /// rebuild would act on beside the stale ones: one added or removed,
    /// which gains or loses its front. A running one launched otherwise is
    /// stale ([`refresh_stale`](Self::refresh_stale)).
    fn frontends_differ(&self, new: &[ir::Frontend]) -> bool {
        let names = |fes: &[ir::Frontend]| -> BTreeSet<String> {
            fes.iter().map(|fe| fe.name.clone()).collect()
        };
        names(&self.last_frontends) != names(new)
    }

    /// The file-declared frontend `name` as the source declares it now: as
    /// the last parse read it, which a rebuild has yet to apply, if one
    /// has not.
    fn declared_frontend(&self, name: &str) -> Option<&ir::Frontend> {
        self.declared_frontends().iter().find(|fe| fe.name == name)
    }

    /// The file-declared frontends as the source declares them now
    /// ([`declared_frontend`](Self::declared_frontend)).
    fn declared_frontends(&self) -> &[ir::Frontend] {
        self.pending_frontends
            .as_deref()
            .unwrap_or(&self.last_frontends)
    }

    /// [`rebuild`](Self::rebuild), for a caller that wants to hear how it came
    /// out: which new builds took over and which failed. It hears of every
    /// build of the services it asked about that is in flight when it asks —
    /// the ones this call started, and any that another client's did.
    async fn rebuild_watched(&mut self, only: &[String]) -> super::Rebuilding {
        self.rebuilt_frontends.clear();
        let started = self.rebuild(only).await;
        let wanted = |name: &String| only.is_empty() || only.contains(name);
        let mut pending: HashSet<String> = self
            .candidates
            .keys()
            .chain(&self.worker_rebuilds)
            .filter(|n| wanted(n))
            .cloned()
            .collect();
        // The frontends it restarted, each until its new dev server takes
        // over or fails. One that could not even start has failed.
        let mut frontends_failed = Vec::new();
        for name in std::mem::take(&mut self.rebuilt_frontends) {
            match self.frontend_starts.contains_key(&name) {
                true => {
                    pending.insert(name);
                }
                false => frontends_failed.push(name),
            }
        }
        // A build that already failed from this source is not tried again,
        // and has not got any better.
        let mut failed: Vec<String> = self
            .stale
            .iter()
            .map(|stale| &stale.service)
            .filter(|name| wanted(name) && !pending.contains(*name))
            .filter(|name| self.failed_rebuilds.contains(*name))
            .cloned()
            .collect();
        failed.extend(frontends_failed);
        failed.sort();
        failed.dedup();
        let (done, outcome) = oneshot::channel();
        if pending.is_empty() {
            let _ = done.send(failed);
        } else {
            self.rebuild_waiters.push(RebuildWaiter {
                pending,
                failed,
                done,
            });
        }
        super::Rebuilding { started, outcome }
    }

    /// Tells whoever is waiting on a rebuild of service `name` how it came
    /// out. One whose every build has now come out one way or the other is
    /// answered.
    /// A frontend's dev server is waited on by the frontend's name: services
    /// and frontends are one namespace.
    fn rebuild_settled(&mut self, name: &str, ok: bool) {
        let mut waiting = Vec::new();
        for mut waiter in std::mem::take(&mut self.rebuild_waiters) {
            if waiter.pending.remove(name) && !ok {
                waiter.failed.push(name.to_string());
            }
            if waiter.pending.is_empty() {
                waiter.failed.sort();
                waiter.failed.dedup();
                let _ = waiter.done.send(waiter.failed);
            } else {
                waiting.push(waiter);
            }
        }
        self.rebuild_waiters = waiting;
    }

    /// The fingerprint of service `name`'s source in the latest parse.
    fn fingerprint(&self, name: &str) -> Option<u64> {
        self.last_fingerprints
            .entries
            .iter()
            .find(|f| f.service == name)
            .map(|f| f.hash)
    }

    /// Works out which running services are behind, and why, and reports
    /// that if it is not what was last reported. Returns the services.
    ///
    /// A service is behind on its source when it is on a build older than
    /// the source, and on its config when a frontend or gateway it is given
    /// (those its code names, and those it hosts) came, went or moved. A
    /// service hosting a gateway is behind on its config too when the routes
    /// or CORS policy its gateway would be served with changed. A service hosting a frontend gets the same self-watching
    /// treatment as a frontend: its fingerprint changing (any source edit)
    /// does not make it stale. It is only when what the daemon *injects* into
    /// it (runtime config, run command, the variables the app's `.env` files
    /// set) differs, e.g. a resource was added.
    ///
    /// A file-declared frontend's dev server is behind on its config when the
    /// source declares it launched otherwise (another `dev` command or hooks,
    /// root or gateways), or the variables the app root's `.env`
    /// files set changed: the dev server follows its own source, but reads
    /// its command and environment once, as it starts. Its reason says which
    /// (`changed`).
    ///
    /// Either is behind on its secrets when one it uses has a different value
    /// now from the one its process started with: a service reads its
    /// secrets once, as it starts.
    async fn refresh_stale(&mut self) -> Vec<String> {
        // What a service starting now would be given, read once for all.
        let secrets_now = self.secrets.current();
        let databases_now = self.secrets.external_databases();
        let mut stale: Vec<RunStaleReasons> = self
            .ready
            .iter()
            .filter_map(|name| {
                let mut reasons = Vec::new();
                let behind = if self.hosts_frontend(name) {
                    (self.built.contains_key(name)
                        && (self.service_injection_changed(name)
                            || self.unit_env_changed(name, Some(name))))
                    .then_some(RunStaleKind::Config)
                } else {
                    match (self.built.get(name), self.fingerprint(name)) {
                        (Some(built), Some(now)) if *built != now => Some(RunStaleKind::Source),
                        _ => self
                            .components_changed(name)
                            .then_some(RunStaleKind::Config),
                    }
                };
                if let Some(kind) = behind {
                    reasons.push(RunStaleReason {
                        kind: kind as i32,
                        secrets: Vec::new(),
                        changed: Vec::new(),
                    });
                }
                let secrets = self.secrets_changed(name, &secrets_now);
                if !secrets.is_empty() {
                    reasons.push(RunStaleReason {
                        kind: RunStaleKind::Secrets as i32,
                        secrets,
                        changed: Vec::new(),
                    });
                }
                // What its process was given, as its executor saw; else what
                // there was when it came up.
                let started = self
                    .service_exec(name)
                    .and_then(|exec| exec.started_databases())
                    .or_else(|| self.ready_databases.get(name).cloned());
                reasons.extend(self.databases_changed(name, started, &databases_now));
                // And its Workers': one may have started before it, on what
                // the team pointed at then.
                for started in self.worker_started_databases(name) {
                    reasons.extend(self.databases_changed(name, Some(started), &databases_now));
                }
                reasons.dedup();
                (!reasons.is_empty()).then(|| RunStaleReasons {
                    service: name.clone(),
                    reasons,
                })
            })
            .collect();
        // A service whose main process is not up, with Workers that are: its
        // Workers are behind on its source, or on the secrets they started
        // with.
        stale.extend(
            self.worker_builds
                .iter()
                .filter(|(name, _)| !self.ready.contains(*name))
                .filter_map(|(name, built)| {
                    let mut reasons = Vec::new();
                    if matches!((built, self.fingerprint(name)), (Some(built), Some(now)) if *built != now)
                    {
                        reasons.push(RunStaleReason {
                            kind: RunStaleKind::Source as i32,
                            secrets: Vec::new(),
                            changed: Vec::new(),
                        });
                    }
                    let secrets = self.worker_secrets_changed(name, &secrets_now);
                    if !secrets.is_empty() {
                        reasons.push(RunStaleReason {
                            kind: RunStaleKind::Secrets as i32,
                            secrets,
                            changed: Vec::new(),
                        });
                    }
                    for started in self.worker_started_databases(name) {
                        reasons.extend(self.databases_changed(name, Some(started), &databases_now));
                    }
                    reasons.dedup();
                    (!reasons.is_empty()).then(|| RunStaleReasons {
                        service: name.clone(),
                        reasons,
                    })
                }),
        );
        stale.extend(self.last_frontends.iter().filter_map(|fe| {
            let changed = self.frontend_changes(&fe.name);
            (!changed.is_empty()).then(|| RunStaleReasons {
                service: fe.name.clone(),
                reasons: vec![RunStaleReason {
                    kind: RunStaleKind::Config as i32,
                    secrets: Vec::new(),
                    changed,
                }],
            })
        }));
        stale.sort_by(|a, b| a.service.cmp(&b.service));
        if stale != self.stale {
            self.stale.clone_from(&stale);
            self.out.stale(stale.clone()).await;
        }
        stale.into_iter().map(|s| s.service).collect()
    }

    /// How file-declared frontend `name`'s dev server, serving or on its way
    /// up, was started otherwise than one started now would be: the
    /// declaration it was launched from against the source's
    /// ([`frontend_launch_changes`]), then `dotenv` if it started in another
    /// environment. Empty for one that is current, or not up.
    ///
    /// The one on its way up stands for the frontend, since it takes over;
    /// with none, the one serving does. One whose replacement failed is
    /// still serving as it started, so it stays stale, and a rebuild tries
    /// again. One the source no longer declares is not behind: a rebuild
    /// stops it.
    fn frontend_changes(&self, name: &str) -> Vec<String> {
        let (started_in, launched) = match (
            self.frontend_starts.get(name),
            self.frontend_serving.get(name),
        ) {
            (Some(start), _) => (&start.env, &start.launched),
            (None, Some(serving)) => (&serving.env, &serving.launched),
            (None, None) => return Vec::new(),
        };
        let Some(declared) = self.declared_frontend(name) else {
            return Vec::new();
        };
        let mut changed = frontend_launch_changes(launched, declared);
        if *started_in != self.unit_env(None) {
            changed.push("dotenv".to_string());
        }
        changed
    }

    /// Whether service `name`'s process knows the run's gateways and
    /// frontends otherwise than they are: the gateway it hosts would be
    /// served differently (with other routes, because what the services
    /// expose on it changed, or another CORS policy), or one of the gateways
    /// or frontends its app metadata lists came, went or moved. It lists
    /// only those its code names and those it hosts, so one it does not name
    /// coming or going leaves it as it is. A process reads them once, as it
    /// starts.
    fn components_changed(&self, name: &str) -> bool {
        let Some(exec) = self.service_exec(name) else {
            return false;
        };
        exec.gateway() != self.hosted_gateway(name).as_ref()
            || *exec.gateway_urls() != self.service_gateway_urls(name)
            || *exec.frontend_origins() != self.service_frontend_origins(name)
    }

    /// The secrets service `name` uses whose values are not what its process
    /// started with, by name, sorted. None for a service that has not started.
    fn secrets_changed(
        &self,
        name: &str,
        now: &encore_lib::secrets_user::UserSecrets,
    ) -> Vec<String> {
        let (exec, Some(meta)) = (self.service_exec(name), self.meta.as_ref()) else {
            return Vec::new();
        };
        // What its process was given, as its executor saw; else what there was
        // when it came up.
        let Some(started) = exec
            .and_then(|exec| exec.started_secrets())
            .or_else(|| self.ready_secrets.get(name).cloned())
        else {
            return Vec::new();
        };
        Self::changed_secrets(meta, name, &started, now)
    }

    /// The secrets service `name`'s running Workers use whose values differ
    /// now from those they started with, sorted: a Worker reads its secrets
    /// once, as it starts, as its service does. One a client stopped is not
    /// running, and a rebuild leaves it stopped, so it is not counted.
    fn worker_secrets_changed(
        &self,
        name: &str,
        now: &encore_lib::secrets_user::UserSecrets,
    ) -> Vec<String> {
        let Some(meta) = self.meta.as_ref() else {
            return Vec::new();
        };
        let mut changed: Vec<String> = self
            .workers_of(name)
            .iter()
            .filter_map(|w| {
                let unit = stub::worker_unit(name, &w.name);
                if self.stopped_workers.contains(&unit) {
                    return None;
                }
                let unit = self.units.get(&UnitName::from(unit.as_str()))?;
                unit.exec
                    .as_any()
                    .downcast_ref::<stub::ServiceExec>()?
                    .started_secrets()
            })
            .flat_map(|started| Self::changed_secrets(meta, name, &started, now))
            .collect();
        changed.sort();
        changed.dedup();
        changed
    }

    /// Why service `name`'s process, or a Worker of it, started with the
    /// databases the app's team points elsewhere in `started` is behind
    /// `now`: one reason naming each database it uses that the team has
    /// since pointed elsewhere, or back, sorted (see
    /// [`crate::daemon::external_databases`]). A database `[resources.postgres]`
    /// remaps is where the settings say, whatever the team's is. None for one
    /// that has not started.
    fn databases_changed(
        &self,
        name: &str,
        started: Option<BTreeMap<String, String>>,
        now: &BTreeMap<String, String>,
    ) -> Option<RunStaleReason> {
        let started = started?;
        let mut changed: Vec<String> = self
            .service_databases(name)
            .into_iter()
            .filter(|db| !self.resource_bindings.postgres.contains_key(db))
            .filter(|db| started.get(db) != now.get(db))
            .map(|db| format!("external database {db}"))
            .collect();
        changed.sort();
        changed.dedup();
        (!changed.is_empty()).then(|| RunStaleReason {
            kind: RunStaleKind::Config as i32,
            secrets: Vec::new(),
            changed,
        })
    }

    /// What each of service `name`'s running Workers started with of the
    /// databases the app's team points elsewhere. One a client stopped is
    /// not running, and a rebuild leaves it stopped, so it is not counted.
    fn worker_started_databases(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.workers_of(name)
            .iter()
            .filter_map(|w| {
                let unit = stub::worker_unit(name, &w.name);
                if self.stopped_workers.contains(&unit) {
                    return None;
                }
                let unit = self.units.get(&UnitName::from(unit.as_str()))?;
                unit.exec
                    .as_any()
                    .downcast_ref::<stub::ServiceExec>()?
                    .started_databases()
            })
            .collect()
    }

    /// The secrets service `name` uses whose values differ in `now` from
    /// those in `started`, sorted.
    fn changed_secrets(
        meta: &AppProto,
        name: &str,
        started: &encore_lib::secrets_user::UserSecrets,
        now: &encore_lib::secrets_user::UserSecrets,
    ) -> Vec<String> {
        let mut changed: Vec<String> = secrets_used_by(meta, name)
            .into_iter()
            .filter(|(secret, own)| {
                secret_value(started, secret, own.as_deref())
                    != secret_value(now, secret, own.as_deref())
            })
            .map(|(secret, _)| secret)
            .collect();
        changed.sort();
        changed.dedup();
        changed
    }

    /// The executor of service `name`'s serving build, if it has one: what its
    /// process was started with.
    fn service_exec(&self, name: &str) -> Option<&stub::ServiceExec> {
        self.builds
            .get(name)
            .map(|build| &build.definition)
            .and_then(|u| u.exec.as_any().downcast_ref::<stub::ServiceExec>())
    }

    /// Replaces stale services with a build of the source as it is now, and
    /// stale frontends with a dev server launched as they are declared now:
    /// what a client asks for with [`RunCommand`]'s rebuild. `only` names the
    /// services and frontends to rebuild; empty means every stale one.
    /// Frontends added or removed are applied whatever `only` names. Returns
    /// the services and frontends whose new build or dev server is now on its
    /// way.
    ///
    /// Each new build comes up beside the one that is serving and takes over
    /// when it is ready ([`restart_service`](Self::restart_service)). A service
    /// whose new build is already on its way, or already failed, from the same
    /// source is left alone — so several clients asking about one change is
    /// one build, and asking again about source that does not build is not a
    /// retry (that is [`retry`](Self::retry)).
    async fn rebuild(&mut self, only: &[String]) -> Vec<String> {
        self.catch_up().await;
        // The services that host a frontend before the change is applied.
        let hosting: HashSet<String> = self
            .fronts
            .iter()
            .filter(|(_, bound)| !bound.frontend)
            .map(|(name, _)| name.clone())
            .collect();

        // The frontends first: one that was added gets a front, one removed
        // is stopped and loses its front. A running one launched otherwise
        // now is stale, and restarted below with the services.
        let mut frontends_changed = false;
        if let Some(frontends) = self.pending_frontends.take() {
            frontends_changed = self.reconcile_frontends(frontends).await;
        }
        // A service may have taken up hosting a frontend, or given it up.
        self.bind_fronts().await;
        // One that took it up is kept up, if the frontends are. One that
        // hosted one already is left as it is: stopped, if it was stopped.
        if self.frontends_wanted() {
            let took_up = self
                .frontend_hosts()
                .into_iter()
                .filter(|name| !hosting.contains(name))
                .collect();
            self.start_hosts(took_up).await;
        }

        let stale = self.refresh_stale().await;
        let mut rebuilding = Vec::new();
        for name in stale {
            if !only.is_empty() && !only.contains(&name) {
                continue;
            }
            if !self.declares_service(&name) {
                // A frontend's dev server: a new one comes up beside it.
                let why = self
                    .stale
                    .iter()
                    .find(|stale| stale.service == name)
                    .map(crate::run_ui::stale_because)
                    .unwrap_or_default();
                self.out
                    .status(format!("reloading frontend {name} ({why})"))
                    .await;
                self.restart_frontend(&name).await;
                self.rebuilt_frontends.push(name.clone());
                rebuilding.push(name);
                continue;
            }
            // Only its Workers run: they are replaced.
            if !self.ready.contains(&name) && self.worker_builds.contains_key(&name) {
                self.out
                    .status(format!("reloading the workers of service {name}"))
                    .await;
                self.restart_workers(&name, true).await;
                rebuilding.push(name);
                continue;
            }
            let source = self.fingerprint(&name);
            let on_its_way = self
                .candidates
                .get(&name)
                .is_some_and(|c| c.fingerprint == source);
            let failed_already = self.failed_rebuilds.contains(&name)
                && self.failed_at.get(&name).copied() == source;
            if on_its_way || failed_already {
                continue;
            }
            // One hosting a frontend is stale only when what it is given
            // changed: its dev server reloads its own source.
            let why = match self.hosts_frontend(&name) {
                true => " (injected config changed)",
                false => "",
            };
            self.out
                .status(format!("reloading service {name}{why}"))
                .await;
            self.restart_service(&name, StartCause::other("reload"))
                .await;
            rebuilding.push(name);
        }
        if rebuilding.is_empty() && !frontends_changed {
            self.out.status("rebuild: nothing to do").await;
        } else if !rebuilding.is_empty() {
            self.out
                .status(format!(
                    "rebuilding {} service(s) on new ports",
                    rebuilding.len()
                ))
                .await;
        }
        rebuilding
    }

    /// Carries out something the attached client asked for.
    async fn command(&mut self, command: RunCommand) {
        match command.cmd {
            Some(run_command::Cmd::Warm(warm)) => {
                let mut names: Vec<String> = match warm.service.as_str() {
                    "" => self
                        .meta
                        .as_ref()
                        .and_then(|m| m.data.resources.as_ref())
                        .map(|r| r.services.keys().cloned().collect())
                        .unwrap_or_default(),
                    one => vec![one.to_string()],
                };
                names.sort();
                for name in names {
                    if self.ready.contains(&name) {
                        continue;
                    }
                    let (reply, _rx) = oneshot::channel();
                    self.ensure_service(name, StartCause::other("warm"), reply)
                        .await;
                }
            }
            Some(run_command::Cmd::Retry(retry)) => self.retry(&retry.unit).await,
            Some(run_command::Cmd::Migrate(migrate)) => {
                for name in migrate.databases {
                    let (reply, _rx) = oneshot::channel();
                    self.migrate_database(name, reply).await;
                }
                for name in migrate.clickhouse_databases {
                    let (reply, _rx) = oneshot::channel();
                    self.migrate_clickhouse(name, reply).await;
                }
            }
            Some(run_command::Cmd::Stop(RunStop { unit })) => self.stop_unit(&unit).await,
            Some(run_command::Cmd::Restart(restart)) => self.restart_unit(&restart.unit).await,
            Some(run_command::Cmd::Rebuild(rebuild)) => {
                self.rebuild(&rebuild.services).await;
            }
            // A reset needs the environment of the client that asks, which the
            // command does not carry: whoever relays commands sends
            // `Control::Reset` instead.
            Some(run_command::Cmd::Reset(_)) => {}
            // A fetched trace is an answer to one client, not something the
            // run did: whoever relays commands answers it (the CLI asks
            // `Telemetry.GetTrace`) rather than putting it on the output every
            // client reads.
            Some(run_command::Cmd::FetchTrace(_)) => {}
            None => {}
        }
    }

    /// Takes in what the namespace's Pub/Sub broker reported. A subscription
    /// with messages waiting and nothing consuming them starts its service
    /// ([`Self::delivery`]). Each delivery attempt is shown as a request to
    /// the subscriber's service, and counts as one in flight, so the service
    /// is not stopped as idle mid-handler. A message that became a dead
    /// letter, and a pause, discard or release made by any client, is said.
    async fn broker_event(&mut self, event: encore_infra_emu::nsq::Event) {
        use encore_infra_emu::nsq::{Change, DeliveryState, Event, Outcome};
        match event {
            Event::Waiting { topic, channel } => self.delivery(&topic, &channel).await,
            Event::AttemptStarted {
                topic,
                channel,
                id,
                attempt,
                ..
            } => {
                let (topic_name, _, service) = self.subscription_names(&topic, &channel);
                let shown = self.next_delivery_id;
                self.next_delivery_id += 1;
                {
                    let now = std::time::Instant::now();
                    let mut activity = self.activity.lock().unwrap();
                    let a = activity.entry(service.clone()).or_insert(ServiceActivity {
                        in_flight: 0,
                        last: now,
                    });
                    a.in_flight += 1;
                    a.last = now;
                }
                self.deliveries.insert(
                    (topic, channel, id, attempt),
                    ShownDelivery {
                        id: shown,
                        service: service.clone(),
                        started: std::time::Instant::now(),
                    },
                );
                self.out.delivery_started(shown, topic_name, service).await;
            }
            Event::AttemptEnded {
                topic,
                channel,
                id,
                key,
                attempt,
                outcome,
                next,
                ..
            } => {
                let shown =
                    self.deliveries
                        .remove(&(topic.clone(), channel.clone(), id.clone(), attempt));
                if let Some(shown) = shown {
                    if let Some(a) = self.activity.lock().unwrap().get_mut(&shown.service) {
                        a.in_flight = a.in_flight.saturating_sub(1);
                        a.last = std::time::Instant::now();
                    }
                    // A delivery has no HTTP status; the feed reads these.
                    let status = match outcome {
                        Outcome::Acked => 200,
                        Outcome::Failed => 500,
                        Outcome::TimedOut => 504,
                        Outcome::Interrupted => 0,
                    };
                    self.out
                        .request_ended(RunRequestEnded {
                            id: shown.id,
                            status,
                            duration_ms: shown.started.elapsed().as_millis() as u64,
                            error: matches!(outcome, Outcome::Failed | Outcome::TimedOut),
                            ..Default::default()
                        })
                        .await;
                }
                if next == DeliveryState::Dead {
                    let (topic_name, sub_name, _) = self.subscription_names(&topic, &channel);
                    self.out
                        .notice(format!(
                            "{topic_name} → {sub_name}: message {} is a dead letter after {attempt} \
                             attempt(s); run `encore pubsub release {topic_name} {sub_name}` to \
                             redeliver it",
                            key.unwrap_or(id)
                        ))
                        .await;
                }
            }
            Event::Changed {
                topic,
                channel,
                change,
            } => {
                let what = match &channel {
                    Some(channel) => {
                        let (topic_name, sub_name, _) = self.subscription_names(&topic, channel);
                        format!("{topic_name} → {sub_name}")
                    }
                    None => format!(
                        "all subscriptions of {}",
                        self.subscription_names(&topic, "").0
                    ),
                };
                let said = match change {
                    Change::Paused => format!("paused {what}"),
                    Change::Resumed => format!("resumed {what}"),
                    Change::Discarded(n) => format!("discarded {n} message(s) from {what}"),
                    Change::Released(n) => {
                        format!("released {n} dead-letter message(s) for {what}")
                    }
                    Change::Expired(n) => {
                        format!("{n} message(s) for {what} expired after exceeding retention")
                    }
                };
                self.out.notice(said).await;
            }
            Event::Published { .. } => {}
        }
    }

    /// Lets go of the deliveries the run is following whose ends it will
    /// never hear of: missed while it lagged behind the broker, or cut off
    /// when the Pub/Sub unit stopped. Each would otherwise keep its service
    /// counted busy, never stopped as idle, and its feed row open. A delivery
    /// is only let go once the broker no longer has it in flight, which a
    /// long handler that keeps its message alive can be for any time.
    async fn forget_lost_deliveries(&mut self) {
        use encore_infra_emu::nsq::DeliveryState;
        let mut suspects: BTreeMap<(String, String), Vec<(String, u16)>> = BTreeMap::new();
        for ((topic, channel, id, attempt), shown) in &self.deliveries {
            if shown.started.elapsed() >= LOST_DELIVERY_AGE {
                suspects
                    .entry((topic.clone(), channel.clone()))
                    .or_default()
                    .push((id.clone(), *attempt));
            }
        }
        if suspects.is_empty() {
            return;
        }
        let nsqd = self.outputs.lock().unwrap().pubsub_nsqd.clone();
        for ((topic, channel), attempts) in suspects {
            let in_flight: HashSet<(String, u16)> = match &nsqd {
                Some(nsqd) => nsqd
                    .queue(
                        &topic,
                        &channel,
                        vec![DeliveryState::InFlight],
                        0,
                        usize::MAX,
                    )
                    .await
                    .map(|page| {
                        page.messages
                            .into_iter()
                            .map(|m| (m.id, m.attempts))
                            .collect()
                    })
                    .unwrap_or_default(),
                // Not served: nothing of it is in flight to this session.
                None => HashSet::new(),
            };
            for (id, attempt) in attempts {
                if in_flight.contains(&(id.clone(), attempt)) {
                    continue;
                }
                let Some(shown) =
                    self.deliveries
                        .remove(&(topic.clone(), channel.clone(), id, attempt))
                else {
                    continue;
                };
                if let Some(a) = self.activity.lock().unwrap().get_mut(&shown.service) {
                    a.in_flight = a.in_flight.saturating_sub(1);
                }
                // Ended, the run cannot say how: as an interrupted one.
                self.out
                    .request_ended(RunRequestEnded {
                        id: shown.id,
                        status: 0,
                        duration_ms: shown.started.elapsed().as_millis() as u64,
                        ..Default::default()
                    })
                    .await;
            }
        }
    }

    /// The Encore names of the topic and subscription the broker knows as
    /// `nsq_topic` and `channel`, and the subscription's service; the
    /// broker's names, and no service, for what the app no longer declares.
    fn subscription_names(&self, nsq_topic: &str, channel: &str) -> (String, String, String) {
        let resources = self.meta.as_ref().and_then(|m| m.data.resources.as_ref());
        let topic = resources
            .and_then(|r| {
                r.pubsub_topics
                    .keys()
                    .find(|t| ensure_valid_nsq_name(t) == nsq_topic)
                    .cloned()
            })
            .unwrap_or_else(|| nsq_topic.to_string());
        let sub = resources.and_then(|r| {
            r.pubsub_subscriptions.values().find(|s| {
                ensure_valid_nsq_name(&s.topic) == nsq_topic
                    && ensure_valid_nsq_name(&s.name) == channel
            })
        });
        match sub {
            Some(sub) => (
                topic,
                sub.name.clone(),
                sub.def
                    .as_ref()
                    .map(|d| d.service_name.clone())
                    .unwrap_or_default(),
            ),
            None => (topic, channel.to_string(), String::new()),
        }
    }

    /// Starts the service of a subscription that messages wait on (its topic
    /// and channel by their NSQ names), if it isn't running. A subscriber left
    /// out of the service set is cold until something needs it, and a message
    /// waiting for it is something needing it — the pubsub analogue of the
    /// proxy starting a service for a request.
    async fn delivery(&mut self, cloud_topic: &str, cloud_channel: &str) {
        let subscribers: Vec<(String, String, Option<String>)> = self
            .meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .map(|r| {
                r.pubsub_subscriptions
                    .values()
                    .filter(|sub| {
                        ensure_valid_nsq_name(&sub.topic) == cloud_topic
                            && ensure_valid_nsq_name(&sub.name) == cloud_channel
                    })
                    .filter_map(|sub| {
                        let def = sub.def.as_ref()?;
                        Some((
                            def.service_name.clone(),
                            sub.topic.clone(),
                            def.worker.clone(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (service, topic, worker) in subscribers {
            // One a Worker consumes starts the Workers of its service.
            if worker.is_some() {
                if self.is_known_service(&service) {
                    self.start_workers(&service, &format!("delivery on {topic}"))
                        .await;
                }
                continue;
            }
            let up = self.ready.contains(&service) || self.starting.contains_key(&service);
            if up {
                // A subscriber with a message to work on is needed, though no
                // request reaches it through the proxy.
                touch(&self.activity, &service);
            }
            if up || !self.is_known_service(&service) {
                continue;
            }
            let (reply, _rx) = oneshot::channel();
            let cause = StartCause::Other(format!("delivery on {topic}"));
            self.ensure_service(service, cause, reply).await;
        }
    }

    /// Whether the app declares a service called `name`.
    fn declares_service(&self, name: &str) -> bool {
        self.meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .is_some_and(|r| r.services.contains_key(name))
    }

    /// Stops the service or frontend called `name`, as a client asked. Either
    /// is left cold, to start again when something needs it: a request, or a
    /// connection to the frontend's front.
    async fn stop_unit(&mut self, name: &str) {
        if let Some((service, worker)) = self.worker_named(name) {
            // That Worker alone, until a client restarts it or its service
            // is stopped and started.
            let unit = stub::worker_unit(&service, &worker.name);
            self.stopped_workers.insert(unit.clone());
            let manager = self.manager.clone();
            tokio::spawn(async move {
                let _ = manager.stop(unit).await;
            });
            self.out.status(format!("stopped worker {name}")).await;
        } else if self.declares_service(name) {
            self.stop_service(name).await;
            self.out.status(format!("stopped service {name}")).await;
        } else if self.last_frontends.iter().any(|fe| fe.name == name) {
            if self.stop_frontend(name).await {
                self.out.frontend_stopped(name.to_string()).await;
            }
            self.out.status(format!("stopped frontend {name}")).await;
        }
    }

    /// Starts the service or frontend called `name` again, as a client asked.
    ///
    /// A running service is replaced by a build of the source as it is now,
    /// beside it, as a rebuild would; one that failed is retried, and one that
    /// is cold is started. A frontend's new dev server comes up beside the
    /// one serving, if one is, and replaces it once it listens.
    async fn restart_unit(&mut self, name: &str) {
        if let Some((service, worker)) = self.worker_named(name) {
            self.restart_worker(&service, &worker).await;
            return;
        }
        if self.declares_service(name) {
            let unit = name;
            let failed = self.manager.status().await.is_ok_and(|status| {
                status
                    .units
                    .iter()
                    .any(|u| u.name.as_str() == unit && u.state == UnitState::Failed)
            });
            if failed || self.failed_rebuilds.contains(name) {
                self.retry(name).await;
            } else if self.ready.contains(name) {
                self.restart_ready_service(name).await;
            } else if self.starting.contains_key(name) {
                // On its way up from the source as it was when it set out.
                self.restart_when_up.insert(name.to_string());
            } else {
                let (reply, _rx) = oneshot::channel();
                self.ensure_service(name.to_string(), StartCause::other("restart"), reply)
                    .await;
            }
            return;
        }
        self.restart_frontend(name).await;
    }

    /// Starts file-declared frontend `name`'s dev server anew, beside the one
    /// serving, if the run serves it: as the source declares it now, which
    /// brings a stale one up to date.
    async fn restart_frontend(&mut self, name: &str) {
        let Some(fe) = self
            .last_frontends
            .iter()
            .find(|fe| fe.name == name)
            .map(|fe| self.declared_frontend(name).unwrap_or(fe))
            .cloned()
        else {
            return;
        };
        self.start_frontend(&fe, "restart", Vec::new()).await;
    }

    /// Replaces the running service `name` with a build of the source as it
    /// is now, beside it. One hosting a frontend keeps its origin: its front
    /// resolves to the new build once it has taken over.
    async fn restart_ready_service(&mut self, name: &str) {
        self.restart_service(name, StartCause::other("restart"))
            .await;
    }

    /// Tries again to start what failed: the unit named `only`, or everything
    /// that is down if it is empty.
    async fn retry(&mut self, only: &str) {
        // A service whose rebuild failed is up, on its previous build; what
        // there is to retry is the rebuild.
        let mut rebuilds: Vec<String> = self
            .failed_rebuilds
            .iter()
            .filter(|name| only.is_empty() || only == name.as_str())
            .cloned()
            .collect();
        rebuilds.sort();
        for name in rebuilds {
            self.restart_service(&name, StartCause::other("reload"))
                .await;
        }

        let Ok(status) = self.manager.status().await else {
            return;
        };
        for unit in status.units {
            if unit.state != UnitState::Failed {
                continue;
            }
            // A Worker is started again, as its service would start it.
            if let Some((service, worker)) = classify_worker(unit.name.as_str()) {
                let id = ir::Worker::id(&service, &worker);
                if only.is_empty() || only == id || only == service {
                    // A start of its own, which readiness waits on from here.
                    let manager = self.manager.clone();
                    let unit = unit.name.clone();
                    let (done, outcome) = watch::channel(None);
                    self.worker_starts
                        .insert(unit.as_str().to_string(), outcome);
                    tokio::spawn(async move {
                        let result = manager.start_because(unit, "retry").await;
                        let _ = done.send(Some(result.map_err(|err| err.to_string())));
                    });
                }
                continue;
            }
            let Some((name, frontend)) = classify_service(unit.name.as_str()) else {
                continue;
            };
            if !only.is_empty() && only != name {
                continue;
            }
            if frontend {
                // As a restart starts it: the run hears when it is up, and
                // then keeps track of it.
                let Some(fe) = self
                    .last_frontends
                    .iter()
                    .find(|fe| fe.name == name)
                    .cloned()
                else {
                    continue;
                };
                self.start_frontend(&fe, "retry", Vec::new()).await;
            } else {
                // A service that crashed is still marked ready; it isn't.
                self.ready.remove(&name);
                let (reply, _rx) = oneshot::channel();
                self.ensure_service(name, StartCause::other("retry"), reply)
                    .await;
            }
        }
    }

    /// Replaces a running service with the freshly-parsed build, without taking
    /// it down first.
    ///
    /// The new build is a unit of its own, on a fresh port, built and started
    /// beside the one that is serving. Only once it accepts connections does
    /// the service switch over to it ([`candidate_ready`]) — the reverse proxy
    /// resolves each request through [`ensure_service`], which hands out
    /// `addrs[name]` — and only then is the old one stopped. If the new build
    /// fails to compile or to come up, nothing has been touched: the old build
    /// keeps serving, and the failure is reported as a problem.
    ///
    /// [`candidate_ready`]: Self::candidate_ready
    /// [`ensure_service`]: Self::ensure_service
    async fn restart_service(&mut self, name: &str, cause: StartCause) {
        // Its Workers are replaced from the same source; its own rebuild is
        // what is waited on.
        self.restart_workers(name, false).await;
        // A build already on its way up is out of date now; this one replaces
        // it.
        if let Some(stale) = self.candidates.remove(name) {
            self.retire_instance(stale.build.instance).await;
        }
        if let Err(err) = self.align_sdk(name).await {
            self.out
                .error(format!("failed to reload service {name}: {err}"))
                .await;
            return;
        }
        let port = match proc::ReservedPort::any() {
            Ok(port) => port,
            Err(err) => {
                self.out
                    .error(format!(
                        "failed to reload service {name}: could not allocate a local port: {err}"
                    ))
                    .await;
                return;
            }
        };
        let addr = port.addr();
        let build = match self.install_build(name, port, true).await {
            Ok(build) => build,
            Err(err) => {
                self.out
                    .error(format!("failed to reload service {name}: {err}"))
                    .await;
                return;
            }
        };
        self.attempts += 1;
        let attempt = self.attempts;
        let instance = build.instance;
        self.candidates.insert(
            name.to_string(),
            Candidate {
                build,
                attempt,
                fingerprint: self.fingerprint(name),
            },
        );

        let readier = self.readier.clone();
        let manager = self.manager.clone();
        let cancel = self.cancel.clone();
        let ctrl = self.ctrl_self.clone();
        let name = name.to_string();
        let cause = cause.encode();
        tokio::spawn(async move {
            let result = readier
                .ready(name.clone(), instance, addr, cause, manager, cancel)
                .await;
            if let Some(ctrl) = ctrl.upgrade() {
                let _ = ctrl
                    .send(Control::CandidateReady(name, attempt, result))
                    .await;
            }
        });
    }

    /// Records how a new build of service `name` turned out: switches the
    /// service over to it if it came up, discards it if it didn't.
    async fn candidate_ready(
        &mut self,
        name: String,
        attempt: u64,
        result: Result<Upstream, ResolveError>,
    ) {
        // A newer reload may have replaced this build while it was coming up
        // (and already discarded it).
        let current = self
            .candidates
            .get(&name)
            .is_some_and(|c| c.attempt == attempt);
        if !current {
            return;
        }
        let candidate = self.candidates.remove(&name).expect("checked above");
        let instance = candidate.build.instance;
        // Asked whatever the result, so that what it noted goes with it.
        let down = self.went_down_early(instance);
        let result = result.and_then(|upstream| match down {
            true => Err(exited_as_it_started(&name)),
            false => Ok(upstream),
        });
        match result {
            Ok(_) => {
                // Switch first, stop second: from here every request — and
                // every connection to a frontend it hosts — resolves to the new
                // build, so the old one can go.
                self.addrs.insert(name.clone(), candidate.build.addr);
                let old = self.builds.insert(name.clone(), candidate.build);
                self.ready.insert(name.clone());
                self.ready_secrets
                    .insert(name.clone(), self.secrets.current());
                self.ready_databases
                    .insert(name.clone(), self.secrets.external_databases());
                if let Some(fact) = self.facts.lock().unwrap().instances.get_mut(&instance) {
                    fact.replacing = false;
                }
                self.failed_rebuilds.remove(&name);
                self.failed_at.remove(&name);
                match candidate.fingerprint {
                    Some(fingerprint) => self.built.insert(name.clone(), fingerprint),
                    None => self.built.remove(&name),
                };
                touch(&self.activity, &name);
                if let Some(old) = old {
                    self.retire_instance(old.instance).await;
                }
                let lang = self.service_lang(&name);
                self.out.service_replaced(name.clone(), lang).await;
                self.out.status(format!("started service {name}")).await;
                // It is stale still if the source moved on while it was
                // coming up.
                self.refresh_stale().await;
                self.rebuild_settled(&name, true);
            }
            Err(err) => {
                // Not retired: its failure is still to be reported as the
                // service's — the previous build carrying on, the problem, the
                // end of the start — which a retired instance's changes are
                // not. It is down already, or on its way, so this stops
                // nothing that serves.
                let _ = self.manager.begin_stop_instance(instance).await;
                stub::release_port(&candidate.build.definition);
                // Routine narration: the failure itself is reported as a
                // problem, with the evidence.
                if self.builds.contains_key(&name) {
                    self.failed_rebuilds.insert(name.clone());
                    match candidate.fingerprint {
                        Some(fingerprint) => self.failed_at.insert(name.clone(), fingerprint),
                        None => self.failed_at.remove(&name),
                    };
                    self.out
                        .status(format!(
                            "reload: {err}; the previous build of {name} keeps serving"
                        ))
                        .await;
                } else {
                    // The build it was to replace went down meanwhile: the
                    // service failed to start, and starts cold when next
                    // needed.
                    self.out.status(format!("reload: {err}")).await;
                }
                self.rebuild_settled(&name, false);
            }
        }
    }

    /// Instance `instance` of unit `unit` went down without being asked to. If
    /// it was what served its service or frontend, that is not up any more:
    /// the next request, or connection to its front, starts it again — a
    /// service at the address it had — instead of being handed a port nothing
    /// listens on.
    ///
    /// One on its way up, that the run has yet to hear is up, never comes
    /// up: its start fails when it reports, rather than handing out a port
    /// nothing listens on.
    fn unit_down(&mut self, unit: &str, instance: InstanceId) {
        let Some((name, frontend)) = classify_service(unit) else {
            return;
        };
        // The one on its way up beside the one serving, if that went down:
        // it replaces nothing now.
        let mut replacing = None;
        let coming_up = if frontend {
            if self.frontend_serving.get(&name).map(|s| s.instance) == Some(instance) {
                self.frontend_serving.remove(&name);
                replacing = self.frontend_starts.get(&name).map(|s| s.instance);
            }
            self.frontend_starts.get(&name).map(|s| s.instance) == Some(instance)
        } else {
            if self.builds.get(&name).map(|b| b.instance) == Some(instance) {
                self.builds.remove(&name);
                self.ready.remove(&name);
                replacing = self.candidates.get(&name).map(|c| c.build.instance);
            }
            let starting = self.starting.get(&name).and_then(|s| s.build.as_ref());
            let candidate = self.candidates.get(&name).map(|c| &c.build);
            [starting, candidate]
                .into_iter()
                .flatten()
                .any(|build| build.instance == instance)
        };
        if coming_up {
            self.down_early.insert(instance);
        }
        // Its state changes are the service's own from here: up, it is the
        // service up; failed, the service failed, with no build before it
        // carrying on.
        if let Some(id) = replacing
            && let Some(fact) = self.facts.lock().unwrap().instances.get_mut(&id)
        {
            fact.replacing = false;
        }
    }

    /// Whether `instance`, said to be up, went down before the run heard so:
    /// as asked once, of its start, whatever the start's outcome.
    fn went_down_early(&mut self, instance: InstanceId) -> bool {
        self.down_early.remove(&instance)
    }

    /// Winds one build of a service, or one dev server of a frontend, down
    /// without holding up the run: one that has been replaced, stopped, or
    /// never came up.
    ///
    /// Stopping a process can take as long as its stop timeout — one that
    /// ignores the request to terminate is only killed when that runs out — and
    /// both the run's loop (which answers the proxy) and the process manager
    /// (which starts everything else) have better things to do than wait. So
    /// the stop is begun and not waited for, and the next instance starts
    /// beside it. From here the instance's state changes are not reported as
    /// the service's, since it no longer is the service.
    ///
    /// What is known of it goes once it is down, when that is told — or, for
    /// one stopped before its start reached the process manager, once the
    /// manager has refused that start: nothing will ever be told of it.
    async fn retire_instance(&mut self, instance: InstanceId) {
        self.down_early.remove(&instance);
        if let Some(fact) = self.facts.lock().unwrap().instances.get_mut(&instance) {
            fact.retired = true;
        }
        match self.manager.begin_stop_instance(instance).await {
            Ok(stopping) => {
                let facts = self.facts.clone();
                let cancel = self.cancel.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        () = forget_if_withdrawn(stopping, instance, facts) => {}
                    }
                });
            }
            Err(err) => {
                self.out
                    .error(format!("failed to stop instance {instance}: {err}"))
                    .await;
            }
        }
    }

    /// Whether the environment the daemon would inject into service `name`
    /// today differs from what its installed unit injects: the run command,
    /// address, or generated runtime config, or the `dev` hooks run around
    /// it. Reads the installed [`ServiceExec`](stub::ServiceExec) back off the
    /// unit; a missing or foreign executor conservatively counts as changed.
    fn service_injection_changed(&self, name: &str) -> bool {
        let Some(&addr) = self.addrs.get(name) else {
            return true;
        };
        let Some(build) = self.builds.get(name) else {
            return true;
        };
        let Some(old) = self.service_exec(name) else {
            return true;
        };
        let fresh_unit = self.build_service_unit(name, addr);
        let Some(new) = fresh_unit.exec.as_any().downcast_ref::<stub::ServiceExec>() else {
            return true;
        };
        let installed = &build.definition;
        !old.same_injection(new)
            || installed.exec_build_pre != fresh_unit.exec_build_pre
            || installed.exec_stop_post != fresh_unit.exec_stop_post
    }

    /// Whether service `name` hosts a frontend (a `frontend` section in its
    /// `encore.service.json`), per the parsed metadata's frontend map.
    fn hosts_frontend(&self, name: &str) -> bool {
        self.meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .and_then(|r| r.frontends.get(name))
            .and_then(|f| f.host.as_ref())
            .is_some_and(|h| matches!(h, encore_lib::metapb::frontend::Host::Service(_)))
    }

    /// Eagerly starts every web surface, for a client — or the run itself —
    /// that keeps the frontends up: the file-declared frontends' dev servers,
    /// and the frontend-hosting services. Nothing keeping them up, each starts
    /// on the first connection to its front instead.
    async fn start_frontends(&mut self) {
        // Start them as the source now declares them.
        if let Some(frontends) = self.pending_frontends.take() {
            self.reconcile_frontends(frontends).await;
        }
        let frontends: Vec<_> = self
            .last_frontends
            .iter()
            .filter(|fe| !self.frontend_up(&fe.name))
            .cloned()
            .collect();
        for fe in &frontends {
            self.start_frontend(fe, "kept up", Vec::new()).await;
        }
        let hosting = self.frontend_hosts();
        self.start_hosts(hosting).await;
    }

    /// Starts those of `hosting`, services that host a frontend, that are not
    /// up or on their way. Frontend-hosting services go through the ordinary
    /// service path (runtime config and all); starting them is just made
    /// eager here.
    async fn start_hosts(&mut self, hosting: Vec<String>) {
        for name in hosting {
            if self.ready.contains(&name) || self.starting.contains_key(&name) {
                continue;
            }
            let (reply, _rx) = oneshot::channel();
            self.ensure_service(name, StartCause::other("hosts a frontend"), reply)
                .await;
        }
    }

    /// Handles a connection to file-declared frontend `name`'s front: replies
    /// with the port of the dev server serving it, starting one if none is.
    /// Like [`ensure_service`](Self::ensure_service) it never holds up the
    /// loop: a start is waited for off it, and its connections with it. While
    /// a new dev server comes up beside the one serving, connections go on to
    /// the one serving.
    ///
    /// `unreachable` is the port the connection could not reach the last time
    /// it asked: a dev server that served there has gone, and is started
    /// again.
    async fn ensure_frontend(
        &mut self,
        name: String,
        unreachable: Option<u16>,
        cause: &'static str,
        reply: oneshot::Sender<Result<u16, String>>,
    ) {
        let serving = self.frontend_serving.get(&name).cloned();
        if let Some(gone) = serving.filter(|s| unreachable == Some(s.port)) {
            self.frontend_serving.remove(&name);
            self.retire_instance(gone.instance).await;
        }
        if let Some(serving) = self.frontend_serving.get(&name) {
            let _ = reply.send(Ok(serving.port));
            return;
        }
        if let Some(start) = self.frontend_starts.get_mut(&name) {
            start.waiters.push(reply);
            return;
        }
        // A frontend about to start starts as the source declares it now, as
        // a service does.
        self.catch_up().await;
        if let Some(frontends) = self.pending_frontends.take() {
            self.reconcile_frontends(frontends).await;
            // Which may have started it.
            if let Some(start) = self.frontend_starts.get_mut(&name) {
                start.waiters.push(reply);
                return;
            }
        }
        let Some(fe) = self
            .last_frontends
            .iter()
            .find(|fe| fe.name == name)
            .cloned()
        else {
            let _ = reply.send(Err(format!("frontend {name:?} not found in this app")));
            return;
        };
        self.start_frontend(&fe, cause, vec![reply]).await;
    }

    /// Whether file-declared frontend `name` is up or on its way.
    fn frontend_up(&self, name: &str) -> bool {
        self.frontend_serving.contains_key(name) || self.frontend_starts.contains_key(name)
    }

    /// Starts a new instance of one file-declared frontend — a dev server on a
    /// port of its own, behind the frontend's front — beside the one serving,
    /// if one is. Off the loop; once it listens it takes over
    /// ([`frontend_ready`](Self::frontend_ready)), `waiters` are answered with
    /// its port, and the instance it replaces is stopped. A start already on
    /// its way is out of date, and this one replaces it, its waiters with it.
    async fn start_frontend(
        &mut self,
        fe: &ir::Frontend,
        cause: &str,
        mut waiters: Vec<oneshot::Sender<Result<u16, String>>>,
    ) {
        let name = fe.name.clone();
        if let Some(stale) = self.frontend_starts.remove(&name) {
            waiters.extend(stale.waiters);
            self.retire_instance(stale.instance).await;
        }
        // Its dev server runs from its packages: a fresh checkout has none.
        if let Err(errors) = self.prepare_packages(Vec::new(), vec![fe.clone()]).await {
            let err = format!("failed to start frontend {name}: {}", errors.join("\n"));
            self.out.error(&err).await;
            answer_frontend_waiters(waiters, &err);
            self.rebuild_settled(&name, false);
            return;
        }
        // Kept from everything else until the dev server is about to start, as
        // a service's is (see `proc::ReservedPort`): a port merely picked is
        // anyone's until it binds it, and what took it would pass for it.
        let reserved = match proc::ReservedPort::any() {
            Ok(port) => port,
            Err(err) => {
                let err = format!(
                    "failed to start frontend {name}: could not allocate a local port: {err}"
                );
                self.out.error(&err).await;
                answer_frontend_waiters(waiters, &err);
                self.rebuild_settled(&name, false);
                return;
            }
        };
        let addr = reserved.addr();
        let port = addr.port();

        let launch = super::strategy::run_strategy(&fe.run).launch(
            &super::strategy::LaunchContext::new(std::path::Path::new(&fe.root_dir)),
        );
        let run = launch.argv().unwrap_or_default().to_vec();
        let build = launch.build().map(<[String]>::to_vec);
        let working_dir = (!fe.root_dir.is_empty()).then(|| PathBuf::from(&fe.root_dir));
        let command = run.join(" ");
        // Its gateways' URLs are their names on the app port, bound before
        // any frontend starts: one not up yet is reached there once it is.
        let gateway_env = super::frontend::gateway_env(fe, |gateway| self.named_url(gateway));
        let mut env = super::frontend::frontend_env(addr);
        env.extend(gateway_env.iter().cloned());
        let mut unit = build_frontend_unit(
            &name,
            addr,
            gateway_env,
            run,
            build,
            &fe.dev_hooks,
            working_dir,
            self.frontend_ready_timeout,
        );
        // A new dev server comes up beside the one serving.
        unit.exclusive = false;
        super::frontend::keep_port(&unit, reserved);
        let unit_name = frontend_unit_name(&name);
        if let Err(err) = self.install_unit(&unit_name, unit, None).await {
            let err = format!("failed to start frontend {name}: {err}");
            self.out.error(&err).await;
            answer_frontend_waiters(waiters, &err);
            self.rebuild_settled(&name, false);
            return;
        }
        let started_in = self
            .units
            .get(&UnitName::from(unit_name.as_str()))
            .and_then(|unit| unit.base_env.clone());
        let instance = self.manager.instance_id();
        self.facts.lock().unwrap().instances.insert(
            instance,
            UnitFact {
                port: Some(port as u32),
                url: self.front_url(&name),
                fallback_url: self.fallback_url(&name),
                lang: String::new(),
                run_command: command.clone(),
                command,
                env,
                replacing: self.frontend_serving.contains_key(&name),
                retired: false,
                log: encore_procmgr::instance_log_name(
                    &UnitName::from(unit_name.as_str()),
                    instance,
                )
                .to_string(),
                binary: None,
            },
        );

        self.starts += 1;
        let attempt = self.starts;
        self.frontend_starts.insert(
            name.clone(),
            FrontendStart {
                attempt,
                instance,
                port,
                waiters,
                env: started_in,
                launched: fe.clone(),
            },
        );
        // Off the loop: a build step can take a while, and so can a dev
        // server's first listen.
        let manager = self.manager.clone();
        let cancel = self.cancel.clone();
        let ctrl = self.ctrl_self.clone();
        let cause = StartCause::other(cause).encode();
        tokio::spawn(async move {
            let started = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                started = manager.start_instance(unit_name.as_str(), instance, Some(cause)) => started,
            };
            // Started means its dev server accepts connections (the unit's
            // readiness probe).
            let result = started.map_err(|err| match err {
                ManagerError::Aborted { .. } => FrontendFailure::Aborted,
                ManagerError::NotReady { .. } => FrontendFailure::NotListening,
                err => FrontendFailure::Other(err.to_string()),
            });
            if let Some(ctrl) = ctrl.upgrade() {
                let _ = ctrl
                    .send(Control::FrontendReady(name, attempt, result))
                    .await;
            }
        });
    }

    /// Records how start `attempt` of frontend `name` came out. One that came
    /// up takes over: the front forwards to it from now on, the connections
    /// waiting for it are given its port, and the instance it replaces is
    /// stopped. One that didn't leaves the one serving, if one is, serving.
    /// The outcome of a start that a newer one replaced, or that was stopped,
    /// is nobody's.
    async fn frontend_ready(
        &mut self,
        name: String,
        attempt: u64,
        result: Result<(), FrontendFailure>,
    ) {
        if self.frontend_starts.get(&name).map(|start| start.attempt) != Some(attempt) {
            return;
        }
        let start = self.frontend_starts.remove(&name).expect("checked above");
        // Asked whatever the result, so that what it noted goes with it.
        let down = self.went_down_early(start.instance);
        let result = result.and_then(|()| match down {
            true => Err(FrontendFailure::Other(
                "its dev server exited as it started".into(),
            )),
            false => Ok(()),
        });
        let mut err = match result {
            Ok(()) => {
                if let Some(fact) = self
                    .facts
                    .lock()
                    .unwrap()
                    .instances
                    .get_mut(&start.instance)
                {
                    fact.replacing = false;
                }
                let serving = FrontendServing {
                    instance: start.instance,
                    port: start.port,
                    env: start.env.clone(),
                    launched: start.launched.clone(),
                };
                if let Some(old) = self.frontend_serving.insert(name.clone(), serving) {
                    self.retire_instance(old.instance).await;
                }
                // Current now, unless the files moved on while it came up.
                self.refresh_stale().await;
                self.rebuild_settled(&name, true);
                // Up from now: the idle clock starts here.
                touch(&self.frontend_activity, &name);
                if let Some(url) = self.front_url(&name) {
                    self.out
                        .notice(format!("frontend {name} running at {url}"))
                        .await;
                }
                for waiter in start.waiters {
                    let _ = waiter.send(Ok(start.port));
                }
                return;
            }
            Err(FrontendFailure::Aborted) => {
                format!("frontend {name} was stopped before it was up")
            }
            Err(FrontendFailure::NotListening) => {
                super::frontend::not_listening_error(&name, start.port, self.frontend_ready_timeout)
            }
            Err(FrontendFailure::Other(err)) => {
                format!("failed to start frontend {name}: {err}")
            }
        };
        // The dev server's last lines come first.
        self.sync.wait().await;
        let unit = UnitName::from(super::frontend::frontend_unit_name(&name).as_str());
        let log = encore_procmgr::instance_log_name(&unit, start.instance);
        if let Some(hint) = self
            .tails
            .get(log.as_str())
            .as_ref()
            .and_then(super::frontend::vite_lock_hint)
        {
            err.push('\n');
            err.push_str(hint);
        }
        self.out.error(&err).await;
        self.rebuild_settled(&name, false);
        // A connection that waited is better off with the one still serving.
        match self.frontend_serving.get(&name) {
            Some(serving) => {
                for waiter in start.waiters {
                    let _ = waiter.send(Ok(serving.port));
                }
            }
            None => answer_frontend_waiters(start.waiters, &err),
        }
    }

    /// Stops file-declared frontend `name`'s dev servers — the one serving
    /// and the one on its way up, if any — begun and not waited for. Their
    /// state changes are no longer the frontend's, so that a start that
    /// follows at once is not reported down when they are: the caller says
    /// what became of the frontend. Whoever waits for it to start is told it
    /// was stopped. The next connection to its front starts it again.
    /// Returns whether it was up.
    async fn stop_frontend(&mut self, name: &str) -> bool {
        let starting = self.frontend_starts.remove(name);
        let serving = self.frontend_serving.remove(name);
        let up = starting.is_some() || serving.is_some();
        if starting.is_some() {
            // It never took over.
            self.rebuild_settled(name, false);
        }
        if let Some(start) = starting {
            let err = format!("frontend {name} was stopped before it was up");
            answer_frontend_waiters(start.waiters, &err);
            self.retire_instance(start.instance).await;
        }
        if let Some(serving) = serving {
            self.retire_instance(serving.instance).await;
        }
        up
    }

    /// The URL a browser opens web surface `name` at: its name on the app
    /// port. Only one with a front, as its fallback.
    fn front_url(&self, name: &str) -> Option<String> {
        self.fronts.get(name).map(|_| self.named_url(name))
    }

    /// Where web surface `name` is where `*.localhost` does not resolve: its
    /// front's port.
    fn fallback_url(&self, name: &str) -> Option<String> {
        self.fronts
            .get(name)
            .map(|bound| super::frontend::local_url(bound.front.port()))
    }

    /// Every web surface's origins, by name: its name on the app port, and
    /// its front, once that is bound. What a service's app metadata lists for
    /// the frontends it is given ([`service_frontend_origins`]): a service
    /// is told the fronts bound when it starts.
    ///
    /// [`service_frontend_origins`]: Self::service_frontend_origins
    fn frontend_origins(&self) -> BTreeMap<String, Vec<String>> {
        self.surface_names()
            .into_iter()
            .map(|name| {
                let mut origins = vec![self.named_url(&name)];
                origins.extend(self.fallback_url(&name));
                (name, origins)
            })
            .collect()
    }

    /// The origins a gateway allowing a web surface allows it at, by name:
    /// its name on the app port. Its front is a `localhost` origin, which
    /// every local gateway allows on any port ([`run_origins`]); left out,
    /// the policy is the same whether or not the fronts are bound yet, as
    /// they are not when the gateways start.
    ///
    /// The surfaces are those the source declares now, a file-declared
    /// frontend a rebuild has yet to serve among them: a gateway is served
    /// anew with each parse (`reconcile_gateways`), and one allowing a
    /// frontend added beside it would otherwise go on refusing it once the
    /// rebuild serves it, until the next change.
    fn frontend_cors_origins(&self) -> BTreeMap<String, Vec<String>> {
        frontend_cors_origins(
            self.declared_frontends()
                .iter()
                .map(|fe| fe.name.clone())
                .chain(self.frontend_hosts()),
            self.proxy_addr.port(),
        )
    }

    /// The web surfaces the app declares: its file-declared frontends and
    /// the services hosting one.
    fn surface_names(&self) -> BTreeSet<String> {
        self.last_frontends
            .iter()
            .map(|fe| fe.name.clone())
            .chain(self.frontend_hosts())
            .collect()
    }

    /// What the app port routes to, as it is now (see [`app_port`]).
    ///
    /// [`app_port`]: super::app_port
    fn directory(&self) -> super::app_port::Directory {
        let resources = self.meta.as_ref().and_then(|m| m.data.resources.as_ref());
        let services: BTreeSet<String> = resources
            .map(|r| r.services.keys().cloned().collect())
            .unwrap_or_default();
        let frontends: BTreeSet<String> = self
            .last_frontends
            .iter()
            .map(|fe| fe.name.clone())
            .collect();
        let running = services
            .iter()
            .filter(|name| self.ready.contains(*name))
            .chain(
                frontends
                    .iter()
                    .filter(|name| self.frontend_serving.contains_key(*name)),
            )
            .cloned()
            .collect();
        super::app_port::Directory {
            // Once there is something to say: until the app is read, a
            // request is routed as a run proxy routes it.
            published: self.meta.is_some(),
            app: self.app_name.clone(),
            port: self.proxy_addr.port(),
            hosts: self.frontend_hosts().into_iter().collect(),
            gateways: self
                .last_gateways
                .iter()
                .map(|gw| {
                    let addr = self.gateways.get(&gw.name).map(|g| g.addr);
                    (gw.name.clone(), addr)
                })
                .collect(),
            fallbacks: self
                .fronts
                .iter()
                .map(|(name, bound)| (name.clone(), bound.front.port()))
                .collect(),
            services,
            frontends,
            running,
            dashboard: self.dashboard_url.clone(),
        }
    }

    /// Has the app port route by what the app is now.
    fn publish_directory(&self) {
        self.app_port.publish(self.directory());
    }

    /// Binds a front for each web surface the app declares — file-declared
    /// frontends and frontend-hosting services — that has none, on its stable
    /// port, and drops the fronts of surfaces it no longer declares. A
    /// surface that changed kind — a service's frontend that became a
    /// file-declared one of the same name, or the other way — is bound again,
    /// since what its connections resolve to changed. Only while the app is
    /// served.
    async fn bind_fronts(&mut self) {
        if !self.serving {
            return;
        }
        let surfaces: Vec<(String, bool)> = self
            .last_frontends
            .iter()
            .map(|fe| (fe.name.clone(), true))
            .chain(self.frontend_hosts().into_iter().map(|name| (name, false)))
            .collect();
        // The port of each front dropped here, for one bound again for the
        // same name to keep: the browser's origin stays what it was.
        let mut released: HashMap<String, u16> = HashMap::new();
        self.fronts.retain(|name, bound| {
            let keep = surfaces
                .iter()
                .any(|(surface, frontend)| surface == name && *frontend == bound.frontend);
            if !keep {
                released.insert(name.clone(), bound.front.port());
            }
            keep
        });
        // A service whose frontend went, its front with it, no longer has a
        // URL: what the run reports of it says so, rather than leaving the
        // old origin, where nothing listens now, to be opened. One the
        // frontends being kept up kept up is not kept up now.
        let pinned = self.pinned_services();
        for name in released.keys() {
            let hosts = surfaces.iter().any(|(surface, _)| surface == name);
            if hosts || !self.declares_service(name) {
                continue;
            }
            let up = self.ready.contains(name) || self.starting.contains_key(name);
            if up && self.frontends_wanted() && !pinned.contains(name) {
                self.stop_service(name).await;
                self.out
                    .status(format!("stopped service {name}: it hosts no frontend now"))
                    .await;
            }
            self.set_surface_url(name, false, None);
            let state = match (self.ready.contains(name), self.starting.contains_key(name)) {
                (true, _) => RunUnitState::Active,
                (false, true) => RunUnitState::Starting,
                (false, false) => RunUnitState::Inactive,
            };
            let lang = self.service_lang(name);
            self.out
                .surface_state(name.clone(), false, state, Default::default(), lang)
                .await;
        }
        for (name, frontend) in surfaces {
            if self.fronts.contains_key(&name) {
                continue;
            }
            // Not probed first: the front just dropped may still hold it, and
            // binding it again waits for that.
            let released_port = released.remove(&name);
            let port = match released_port {
                Some(port) => port,
                None => match self.stable_frontend_port(&name, None).await {
                    Ok(port) => port,
                    Err(err) => {
                        self.out.error(format!("frontend {name}: {err:#}")).await;
                        continue;
                    }
                },
            };
            let (resolver, activity): (Arc<dyn super::front::FrontResolver>, Activity) = if frontend
            {
                let resolver = FrontendResolver {
                    ctrl: self.ctrl_self.clone(),
                    name: name.clone(),
                };
                (Arc::new(resolver), self.frontend_activity.clone())
            } else {
                let resolver = HostResolver {
                    controller: ControllerResolver {
                        ctrl: self.ctrl_self.clone(),
                    },
                    name: name.clone(),
                };
                // Not the service's requests: a connection may stay open
                // for as long as the page does.
                (Arc::new(resolver), self.frontend_activity.clone())
            };
            let mut front = super::front::Front::bind(
                self.listen_plan.base_ip(),
                port,
                resolver.clone(),
                activity.clone(),
                name.clone(),
                &self.cancel,
            )
            .await;
            // Taken since it was found free: another one, once.
            let port = match (&front, released_port) {
                (Err(err), None) if err.kind() == std::io::ErrorKind::AddrInUse => {
                    match self.stable_frontend_port(&name, Some(port)).await {
                        Ok(other) => {
                            front = super::front::Front::bind(
                                self.listen_plan.base_ip(),
                                other,
                                resolver,
                                activity,
                                name.clone(),
                                &self.cancel,
                            )
                            .await;
                            other
                        }
                        Err(_) => port,
                    }
                }
                _ => port,
            };
            let front = match front {
                Ok(front) => front,
                Err(err) => {
                    self.out
                        .error(format!(
                            "frontend {name}: could not listen on port {port}: {err}"
                        ))
                        .await;
                    continue;
                }
            };
            let fallback = super::frontend::local_url(front.port());
            self.fronts
                .insert(name.clone(), BoundFront { front, frontend });
            let url = self.named_url(&name);
            self.publish_directory();
            self.out
                .status(format!("frontend {name} at {url} (or {fallback})"))
                .await;
            let lang = match frontend {
                true => String::new(),
                false => self.service_lang(&name),
            };
            let (ready, starting) = match frontend {
                true => (
                    self.frontend_serving.contains_key(&name),
                    self.frontend_starts.contains_key(&name),
                ),
                false => (
                    self.ready.contains(&name),
                    self.starting.contains_key(&name),
                ),
            };
            // One already up or on its way — a service that just took up
            // hosting a frontend, say — has its instances recorded without the
            // URL: their states from now on carry it, and one that is up says
            // it now.
            self.set_surface_url(&name, frontend, Some((url.clone(), fallback.clone())));
            let state = match (ready, starting) {
                (true, _) => Some(RunUnitState::Active),
                (false, false) => Some(RunUnitState::Inactive),
                (false, true) => None,
            };
            if let Some(state) = state {
                self.out
                    .surface_state(name, frontend, state, (url, fallback), lang)
                    .await;
            }
        }
    }

    /// Records `url` as where a browser opens web surface `name`, and where
    /// its fallback is, with every instance of it that runs or is on its way:
    /// the serving one, one starting, and a new build or dev server coming up
    /// beside it.
    fn set_surface_url(&self, name: &str, frontend: bool, url: Option<(String, String)>) {
        let instances: Vec<InstanceId> = match frontend {
            true => self
                .frontend_serving
                .get(name)
                .map(|s| s.instance)
                .into_iter()
                .chain(self.frontend_starts.get(name).map(|s| s.instance))
                .collect(),
            false => self
                .builds
                .get(name)
                .map(|b| b.instance)
                .into_iter()
                .chain(
                    self.starting
                        .get(name)
                        .and_then(|s| s.build.as_ref())
                        .map(|b| b.instance),
                )
                .chain(self.candidates.get(name).map(|c| c.build.instance))
                .collect(),
        };
        let mut facts = self.facts.lock().unwrap();
        for instance in instances {
            if let Some(fact) = facts.instances.get_mut(&instance) {
                fact.url = url.as_ref().map(|(url, _)| url.clone());
                fact.fallback_url = url.as_ref().map(|(_, fallback)| fallback.clone());
            }
        }
    }

    /// The fallback port for web surface `name`: the persisted one when it
    /// is still free, else the first free port after the app port's
    /// (ADR 0008) that no other surface of the app has, persisted in its
    /// place (with a notice, since the origin change is user-visible).
    async fn stable_frontend_port(
        &mut self,
        name: &str,
        avoid: Option<u16>,
    ) -> anyhow::Result<u16> {
        let ip = self.listen_plan.base_ip();
        if let Some(port) = self.frontend_ports.lookup(name) {
            if Some(port) != avoid && super::front::front_port_free(ip, port) {
                return Ok(port);
            }
            self.out
                .error(format!(
                    "frontend {name}: its port {port} is in use; taking another"
                ))
                .await;
        }
        // The ports the other surfaces have or are to have: not taken here
        // from under one that is not bound yet.
        let mut others: HashSet<u16> = self
            .last_frontends
            .iter()
            .map(|fe| fe.name.clone())
            .chain(self.frontend_hosts())
            .filter(|other| other != name)
            .filter_map(|other| {
                self.fronts
                    .get(&other)
                    .map(|bound| bound.front.port())
                    .or_else(|| self.frontend_ports.lookup(&other))
            })
            .collect();
        others.extend(avoid);
        let port = match first_free_after(ip, self.fronts_after, &others) {
            Some(port) => port,
            None => proc::allocate_port()
                .with_context(|| format!("failed to allocate local port for frontend {name}"))?,
        };
        self.frontend_ports.record(name, port);
        Ok(port)
    }

    /// Reconciles the frontends against a freshly-parsed frontend set: stops
    /// removed frontends and drops their fronts, and binds fronts for added
    /// ones (starting them if the frontends are kept up). A running one
    /// launched otherwise now (its `dev`, root or `gateways`) is left
    /// running: it is stale ([`refresh_stale`](Self::refresh_stale)) until a
    /// rebuild or a restart of it. Source edits leave the definition untouched, so the dev
    /// server's own watcher (HMR) keeps ownership of them; a frontend that is
    /// not running starts as it is now declared when it is next needed.
    /// Returns whether anything was done.
    async fn reconcile_frontends(&mut self, new: Vec<ir::Frontend>) -> bool {
        let old = std::mem::take(&mut self.last_frontends);
        let mut changed_any = false;

        // Stop frontends removed from the app (drop their units and release
        // their address for the run; the persisted port remains for a return).
        for fe in &old {
            if new.iter().any(|n| n.name == fe.name) {
                continue;
            }
            self.stop_frontend(&fe.name).await;
            self.out.service_removed(fe.name.clone(), true).await;
            // Taken out of the configuration, with any instance still on its
            // way down seen out in the background.
            let unit = frontend_unit_name(&fe.name);
            self.units.remove(&UnitName::from(unit.as_str()));
            let _ = self.manager.retire(unit.as_str()).await;
            self.fronts.remove(&fe.name);
            self.out
                .notice(format!("stopped removed frontend {}", fe.name))
                .await;
            changed_any = true;
        }

        // The fronts first: a frontend started below records its front's URL
        // with its unit, and reports it with every state it is in.
        self.last_frontends = new.clone();
        self.bind_fronts().await;

        let wanted = self.frontends_wanted();
        for fe in &new {
            if !old.iter().any(|o| o.name == fe.name) {
                if wanted {
                    self.start_frontend(fe, "kept up", Vec::new()).await;
                }
                changed_any = true;
            }
        }
        changed_any
    }

    /// The environment a unit installed now starts in: see
    /// [`install_unit`](Self::install_unit).
    fn unit_env(&self, service: Option<&str>) -> Option<Arc<BTreeMap<String, String>>> {
        let dotenv = self.unit_dotenv(service).0;
        crate::daemon::with_dotenv(self.env.as_deref(), dotenv).map(Arc::new)
    }

    /// What the app's `.env` files set for a unit of `service`, each secret
    /// they read in place, as the secrets the run gives the service now hold
    /// it ([`crate::daemon::resolve_dotenv`]); and the names of the values
    /// left out, with the secret each has no value for. A frontend's
    /// (`None`) are the app root's, without those reading a secret.
    fn unit_dotenv(
        &self,
        service: Option<&str>,
    ) -> (BTreeMap<String, String>, Vec<(String, String)>) {
        let meta = self.meta.as_ref().map(|meta| &meta.data);
        let dotenv = crate::daemon::meta_dotenv(meta, service);
        if dotenv.values().all(|value| value.as_text().is_some()) {
            return crate::daemon::resolve_dotenv(meta, service, dotenv, None);
        }
        let secrets = self.secrets.current();
        crate::daemon::resolve_dotenv(meta, service, dotenv, Some(&secrets))
    }

    /// Whether the installed unit `unit` started in another environment than
    /// one installed now would: what the app's `.env` files set for it
    /// changed. The client's environment changes only with everything
    /// stopped, so it is the files.
    fn unit_env_changed(&self, unit: &str, service: Option<&str>) -> bool {
        self.units
            .get(&UnitName::from(unit))
            .is_some_and(|installed| installed.base_env != self.unit_env(service))
    }

    /// Installs (or replaces) the desired unit for `name` and reconciles the
    /// manager towards it. Adding a unit leaves running services undisturbed.
    ///
    /// Every unit is stamped with the run's environment here rather than by the
    /// unit builders: this is the one path all of them — services, frontends,
    /// infra — take, so a new kind of unit cannot be added that quietly runs in
    /// the daemon's environment instead of the user's.
    ///
    /// The environment is the client's over what the app's `.env` files set
    /// for the unit, as the latest parse has it: those of the app root, and
    /// `service`'s own over them; with `None` (a frontend), the app root's
    /// alone. An edit to the files leaves the units they set variables for
    /// stale ([`refresh_stale`](Self::refresh_stale)), and a restart installs
    /// them again.
    async fn install_unit(
        &mut self,
        name: &str,
        mut unit: Unit,
        service: Option<&str>,
    ) -> Result<(), ManagerError> {
        unit.base_env = self.unit_env(service);
        for (variable, secret) in self.unit_dotenv(service).1 {
            let reason = match service {
                Some(_) => format!("secret {secret} has no value on this machine"),
                None => {
                    format!("it references secret {secret}, and frontends cannot access secrets")
                }
            };
            self.out
                .notice(format!("{name} starting without {variable}: {reason}"))
                .await;
        }
        self.units.insert(UnitName::from(name), unit);
        self.manager.reload_config(self.units.clone()).await?;
        Ok(())
    }

    /// Ensures a unit for `name` exists, installing one (reserving a port and
    /// recording its address) on first use. Returns the address it listens on.
    ///
    /// The service's databases are not started here: its runtime config points
    /// at the database proxy, which brings each database up on demand when the
    /// service first connects (the SQL analogue of the reverse proxy).
    async fn ensure_unit_installed(&mut self, name: &str) -> Result<ServiceBuild, ResolveError> {
        // Each start is a build of the source as it is, as a rebuild is.
        self.align_sdk(name)
            .await
            .map_err(|detail| ResolveError::StartFailed {
                service: name.to_string(),
                detail,
            })?;
        let port = self.service_port(name)?;
        let addr = port.addr();
        let build = self.install_build(name, port, false).await.map_err(|err| {
            ResolveError::StartFailed {
                service: name.to_string(),
                detail: err.to_string(),
            }
        })?;
        self.addrs.insert(name.to_string(), addr);
        // The build is of the source as it is now.
        match self.fingerprint(name) {
            Some(fingerprint) => self.built.insert(name.to_string(), fingerprint),
            None => self.built.remove(name),
        };
        Ok(build)
    }

    /// Where service `name` is to listen, kept for it until its process
    /// starts: where it did, if it has an address still — it went down on its
    /// own, and comes back where it was — or a fresh OS-allocated port. A
    /// service hosting a frontend too: the origin the browser holds is its
    /// front's.
    ///
    /// An address something else has taken since is not gone back to: its
    /// process could not listen there, and what does would pass for it.
    fn service_port(&self, name: &str) -> Result<proc::ReservedPort, ResolveError> {
        if let Some(&addr) = self.addrs.get(name) {
            // A start of it that never reached its process may keep it yet.
            if let Some(unit) = self.units.get(&UnitName::from(name)) {
                stub::release_port(unit);
            }
            if let Ok(port) = proc::ReservedPort::at(addr) {
                return Ok(port);
            }
        }
        proc::ReservedPort::any().map_err(|err| ResolveError::StartFailed {
            service: name.to_string(),
            detail: format!("could not allocate a local port: {err}"),
        })
    }

    /// Installs the definition of a new build of service `name` listening on
    /// `port`, as its unit's, and takes the id of the instance that is to run
    /// it, with what [`forward_events`] is to report about it. `replacing`: it
    /// comes up beside the build serving, and takes over once it is up.
    ///
    /// The unit keeps `port` while the build is built, and lets go of it when
    /// its process is about to start.
    ///
    /// The unit's instances overlap, so the definition reaches no instance
    /// already running — only the one started next.
    async fn install_build(
        &mut self,
        name: &str,
        port: proc::ReservedPort,
        replacing: bool,
    ) -> Result<ServiceBuild, ManagerError> {
        let addr = port.addr();
        // Its binary is its own: one building never writes over one that
        // runs.
        let instance = self.manager.instance_id();
        let mut unit = self.build_service_unit_at(name, addr, instance);
        unit.name = UnitName::from(name);
        unit.exclusive = false;
        self.install_unit(name, unit.clone(), Some(name)).await?;
        stub::keep_port(&unit, port);
        // The definition as installed: the run's environment stamped on it.
        let unit = self
            .units
            .get(&UnitName::from(name))
            .cloned()
            .unwrap_or(unit);
        self.record_service_fact(name, instance, &unit, addr, replacing);
        Ok(ServiceBuild {
            instance,
            definition: unit,
            addr,
        })
    }

    /// Makes every service's dependency on the SDK this Encore's, and puts
    /// their packages in place (see [`Self::prepare_packages`]), with their
    /// installs side by side: once, before the first of them starts, so that
    /// [`Self::align_sdk`] finds each done. What fails is printed, but leaves
    /// the run up.
    async fn align_sdks(&mut self) {
        if let Err(errors) = self
            .prepare_packages(self.services.clone(), Vec::new())
            .await
        {
            for err in errors {
                self.out.error(err).await;
            }
        }
    }

    /// Makes service `name`'s dependency on the SDK this Encore's, and puts
    /// its packages in place (see [`Self::prepare_packages`]), before it is
    /// built and started. `Err` is why it could not be: a dependency on a
    /// newer SDK, for example.
    async fn align_sdk(&mut self, name: &str) -> Result<(), String> {
        let Some(svc) = self.services.iter().find(|s| s.name == name) else {
            return Ok(());
        };
        self.prepare_packages(vec![svc.clone()], Vec::new())
            .await
            .map_err(|errors| errors.join("\n"))
    }

    /// Makes the dependency on the SDK of `services` this Encore's (see
    /// [`crate::sdk_deps`]), and puts the JavaScript packages of those and of
    /// `frontends` in place where none are installed, as a fresh checkout has
    /// none (see [`crate::sdk_deps::align_and_install`]). `Err` is what
    /// failed, a line each.
    async fn prepare_packages(
        &self,
        services: Vec<ir::Service>,
        frontends: Vec<ir::Frontend>,
    ) -> Result<(), Vec<String>> {
        use crate::daemon::js_install;
        let (app_root, env) = (self.app_root.clone(), self.env.clone());
        let report = tokio::task::spawn_blocking(move || {
            let packages = services
                .iter()
                .filter_map(js_install::of_service)
                .chain(frontends.iter().filter_map(js_install::of_frontend))
                .collect();
            crate::sdk_deps::align_and_install(
                &app_root,
                crate::sdk_deps::services(&services),
                packages,
                env.as_deref(),
            )
        })
        .await
        .map_err(|err| vec![format!("the SDK dependency task panicked: {err}")])?;
        let not_installed = report.not_installed.iter().map(ToString::to_string);
        let errors: Vec<String> = report.errors.into_iter().chain(not_installed).collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Records what [`forward_events`] reports with instance `instance` of
    /// service `name`'s unit: its port, its language, the command that runs
    /// it, and where it writes its output.
    fn record_service_fact(
        &self,
        name: &str,
        instance: InstanceId,
        unit: &Unit,
        addr: SocketAddr,
        replacing: bool,
    ) {
        // What failed is the build when there was one, and the build is what
        // the developer would run to see it again.
        let launch = self.service_launch(name, instance);
        let command = launch
            .build()
            .or(launch.argv())
            .map(|argv| argv.join(" "))
            .unwrap_or_default();
        let run_command = launch.argv().map(|argv| argv.join(" ")).unwrap_or_default();
        let log = match unit.exclusive {
            true => String::new(),
            false => encore_procmgr::instance_log_name(&unit.name, instance).to_string(),
        };
        self.facts.lock().unwrap().instances.insert(
            instance,
            UnitFact {
                port: Some(addr.port() as u32),
                url: self.front_url(name),
                fallback_url: self.fallback_url(name),
                lang: self.service_lang(name),
                command,
                run_command,
                // A service's environment carries its runtime config, secrets
                // and all, so it is not reported.
                env: BTreeMap::new(),
                replacing,
                retired: false,
                log,
                binary: self.service_binary(name, instance, &launch),
            },
        );
    }

    /// A short tag for the language service `name` is written in, or empty if
    /// the metadata doesn't say.
    fn service_lang(&self, name: &str) -> String {
        use encore_lib::metapb::Lang;
        // A Worker's, `<service>.<worker>`, is its service's.
        let lang = self
            .meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .and_then(|r| {
                r.services.get(name).or_else(|| {
                    let (service, _) = name.split_once('.')?;
                    r.services.get(service)
                })
            })
            .and_then(|s| s.def.as_ref())
            .map(|def| def.language())
            .unwrap_or(Lang::Unknown);
        match lang {
            Lang::Go => "go",
            Lang::Typescript => "ts",
            Lang::Rust => "rs",
            Lang::Python => "py",
            Lang::Unknown => "",
        }
        .to_string()
    }

    /// The services that use database `name`, sorted. A database starts when
    /// one of them first connects.
    fn database_services(&self, name: &str) -> Vec<String> {
        let mut services: Vec<String> = self
            .meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .map(|r| {
                r.services
                    .values()
                    .filter(|s| {
                        s.def
                            .as_ref()
                            .and_then(|def| def.resource_usage.as_ref())
                            .is_some_and(|u| u.sql_databases.iter().any(|d| d.database == name))
                    })
                    .map(|s| s.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        services.sort();
        services
    }

    /// Reports every service and database the app declares that isn't up or on
    /// its way, as cold. Nothing else would: a unit that is never started has
    /// no state change to report.
    async fn announce_cold(&mut self) {
        let (mut services, mut databases): (Vec<String>, Vec<String>) = self
            .meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .map(|r| {
                (
                    r.services.keys().cloned().collect(),
                    r.sql_databases.keys().cloned().collect(),
                )
            })
            .unwrap_or_default();
        services.sort();
        databases.sort();
        for name in services {
            if self.ready.contains(&name) || self.starting.contains_key(&name) {
                continue;
            }
            let lang = self.service_lang(&name);
            self.out
                .service_state(name, RunUnitState::Inactive, lang)
                .await;
        }
        for name in databases {
            if self.db_backends.contains_key(&name) || self.starting_dbs.contains_key(&name) {
                continue;
            }
            let services = self.database_services(&name);
            self.show_database(RunDatabaseState {
                name,
                state: RunUnitState::Inactive as i32,
                services,
                detail: String::new(),
                duration_ms: 0,
                since_unix_ms: 0,
                ..Default::default()
            })
            .await;
        }
        self.announce_cold_clickhouse().await;
    }

    /// Builds the procmgr [`Unit`] for service `name` listening on `addr` from
    /// the current parsed metadata. Shared by first-time installation
    /// ([`ensure_unit_installed`](Self::ensure_unit_installed)) and live-reload
    /// restarts ([`restart_service`](Self::restart_service)), so a reloaded
    /// service picks up its new run command, working dir, and metadata.
    fn build_service_unit(&self, name: &str, addr: SocketAddr) -> Unit {
        let instance = self
            .builds
            .get(name)
            .map_or(InstanceId(0), |serving| serving.instance);
        self.build_service_unit_at(name, addr, instance)
    }

    /// [`build_service_unit`](Self::build_service_unit) for instance
    /// `instance`, which a compiled binary is named after.
    fn build_service_unit_at(&self, name: &str, addr: SocketAddr, instance: InstanceId) -> Unit {
        stub::build_service_unit(self.service_unit_config(name, addr, instance))
    }

    /// What a unit of service `name`'s process is built from: see
    /// [`build_service_unit_at`](Self::build_service_unit_at).
    fn service_unit_config(
        &self,
        name: &str,
        addr: SocketAddr,
        instance: InstanceId,
    ) -> stub::ServiceUnitConfig {
        // The object-storage emulator is started eagerly after parse, so its
        // endpoint is published here by the time any service is built.
        let objects = self
            .outputs
            .lock()
            .unwrap()
            .objects
            .clone()
            .map(|o| ObjectStorageConfig {
                endpoint: o.endpoint,
                public_base_url: o.public_base_url,
            });
        // The NSQ (pubsub) server is likewise started eagerly after parse, so its
        // address is published here by the time any service is built.
        let pubsub = self.outputs.lock().unwrap().pubsub.clone().map(|p| p.host);
        // The Redis server backing Redis databases, likewise started eagerly,
        // with the app's databases mounted on it.
        let cache = self.outputs.lock().unwrap().cache.clone();
        // The telemetry receiver is started eagerly after parse too; the runtime
        // config names it as the service's telemetry collector.
        let telemetry_collector = self
            .outputs
            .lock()
            .unwrap()
            .trace
            .as_ref()
            .map(|t| t.endpoint.clone());
        let svc = self.services.iter().find(|s| s.name == name);
        stub::ServiceUnitConfig {
            name: name.to_string(),
            addr,
            launch: self.service_launch(name, instance),
            working_dir: self.service_root_dir(name),
            meta: self.meta.clone().unwrap_or_default(),
            env: self.env_desc(),
            deploy_id: "local".to_string(),
            proxy_base: self.service_base(),
            db_proxy_base: self.db_proxy_addr.to_string(),
            sql_user: self.service_sql_user(name),
            clickhouse_url: self.clickhouse_url(),
            objects,
            pubsub,
            cache,
            telemetry_collector,
            head_sampling: self.sampling.head.clone(),
            routes: self.handed_routes.clone(),
            resource_bindings: self.resource_bindings.clone(),
            secrets: self.secrets.clone(),
            configs: self.configs.clone(),
            frontend: self.hosts_frontend(name),
            python: self.service_lang(name) == "py",
            gateway: self.hosted_gateway(name),
            gateway_urls: self.service_gateway_urls(name),
            frontend_origins: self.service_frontend_origins(name),
            worker: None,
            // Go's is built against, so the parse saw to it (see
            // `prepare_launch_envs`).
            runtimes: crate::components::runtimes::for_service(
                &self.service_lang(name),
                self.hosted_gateway(name).is_some(),
            )
            .into_iter()
            .filter(|r| *r != "runtime/go")
            .collect(),
            // A main process takes the default graceful shutdown; a Worker's
            // unit sets its own (see `build_worker_unit`).
            shutdown: None,
            dev_hooks: svc.map(|s| s.dev_hooks.clone()).unwrap_or_default(),
        }
    }

    /// The Workers service `name` declares (parser ADR 0014).
    fn workers_of(&self, name: &str) -> Vec<ir::Worker> {
        self.services
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.workers.clone())
            .unwrap_or_default()
    }

    /// Whether anything of service `name` runs: its main process, or its
    /// Workers.
    fn runs(&self, name: &str) -> bool {
        self.ready.contains(name) || self.worker_builds.contains_key(name)
    }

    /// Whether service `name` has a main process: not when its `run` is
    /// `"none"`, and it runs only its Workers.
    fn has_main_process(&self, name: &str) -> bool {
        self.services
            .iter()
            .find(|s| s.name == name)
            .is_none_or(|s| s.has_main_process())
    }

    /// The procmgr [`Unit`] of `service`'s Worker `worker`: its service's
    /// configuration, launched by the Worker's own `run`, listening on
    /// nothing. It is exclusive: a new one starts once the old one is down,
    /// so a Worker never runs twice.
    fn build_worker_unit(&self, service: &str, worker: &ir::Worker) -> Unit {
        let id = ir::Worker::id(service, &worker.name);
        // Its service's, for everything it is given; it listens on nothing.
        let unused = SocketAddr::from(([127, 0, 0, 1], 0));
        let mut cfg = self.service_unit_config(service, unused, InstanceId(0));
        cfg.launch = self.worker_launch(service, worker, &id);
        cfg.frontend = false;
        cfg.gateway = None;
        // No gateway program: the plain runtime alone.
        cfg.runtimes.retain(|r| !r.ends_with("-gateway"));
        cfg.worker = Some(stub::WorkerProcess {
            name: worker.name.clone(),
        });
        cfg.shutdown = worker
            .shutdown_timeout_ms
            .map(std::time::Duration::from_millis);
        cfg.dev_hooks = worker.dev_hooks.clone();
        stub::build_service_unit(cfg)
    }

    /// How `service`'s Worker `worker` is launched: its `run`, in its
    /// service's directory, with a compiled binary of its own (named by its
    /// id), in its service's Go workspace. Never the main Encore generates.
    fn worker_launch(
        &self,
        service: &str,
        worker: &ir::Worker,
        id: &str,
    ) -> super::strategy::Launch {
        let Some(svc) = self.services.iter().find(|s| s.name == service) else {
            return super::strategy::Launch::Stub;
        };
        let bin_dir = self.service_bin_dir(id);
        let mut cx = super::strategy::LaunchContext::new(std::path::Path::new(&svc.root_dir));
        if let Some(dir) = bin_dir.as_deref() {
            cx = cx.with_bin_dir(dir, 0);
        }
        let go_mod = self.go_mod_flag(service, &worker.run, &svc.root_dir);
        let go_ldflags = self.go_ldflags(service, &worker.run);
        super::strategy::run_strategy(&worker.run).launch(
            &cx.with_args(&worker.args)
                .with_go_mod(go_mod)
                .with_go_ldflags(go_ldflags),
        )
    }

    /// The units `manager` has up or on their way, by name.
    async fn units_up(manager: Manager) -> HashSet<String> {
        let Ok(status) = manager.status().await else {
            return HashSet::new();
        };
        status
            .units
            .into_iter()
            .filter(|u| {
                matches!(
                    u.state,
                    UnitState::Active
                        | UnitState::Building
                        | UnitState::Starting
                        | UnitState::Reloading
                )
            })
            .map(|u| u.name.as_str().to_string())
            .collect()
    }

    /// Starts those of service `name`'s Workers that are not up or on their
    /// way, off the loop, from the source as it is. Each is reported as a
    /// unit of its own, `<service>.<worker>`.
    async fn start_workers(&mut self, name: &str, cause: &str) {
        let workers = self.workers_of(name);
        if workers.is_empty() {
            return;
        }
        let up = Self::units_up(self.manager.clone()).await;
        for worker in workers {
            let unit_name = stub::worker_unit(name, &worker.name);
            if up.contains(&unit_name) || self.stopped_workers.contains(&unit_name) {
                continue;
            }
            let unit = self.build_worker_unit(name, &worker);
            if let Err(err) = self.install_unit(&unit_name, unit, Some(name)).await {
                self.out
                    .error(format!("worker {name}.{}: {err}", worker.name))
                    .await;
                continue;
            }
            let cause = StartCause::other(cause).encode();
            // Its failure is reported with its state, as a service's; the
            // outcome is kept for readiness.
            let started = self.manager.clone();
            let (done, outcome) = watch::channel(None);
            self.worker_starts.insert(unit_name.clone(), outcome);
            tokio::spawn(async move {
                let result = started.start_because(unit_name, cause).await;
                let _ = done.send(Some(result.map_err(|err| err.to_string())));
            });
        }
        let fingerprint = self.fingerprint(name);
        self.worker_builds.insert(name.to_string(), fingerprint);
    }

    /// Stops service `name`'s Workers, off the loop. They start again with
    /// the service.
    async fn stop_workers(&mut self, name: &str) {
        // Stopped with their service, they start with it again, those a
        // client stopped alone too.
        let prefix = stub::worker_unit(name, "");
        self.stopped_workers
            .retain(|unit| !unit.starts_with(&prefix));
        if self.worker_builds.remove(name).is_none() {
            return;
        }
        for worker in self.workers_of(name) {
            let unit_name = stub::worker_unit(name, &worker.name);
            if !self.units.contains_key(&UnitName::from(unit_name.as_str())) {
                continue;
            }
            let manager = self.manager.clone();
            tokio::spawn(async move {
                let _ = manager.stop(unit_name).await;
            });
        }
    }

    /// Replaces service `name`'s running Workers with ones built from the
    /// source as it is: each is stopped, then started again, so no two run
    /// at once. A Worker that fails to build stays down, with the failure,
    /// and takes nothing else down.
    ///
    /// `settle`: the rebuild is the service's own, its main process not
    /// running, so a rebuild's waiter waits on these replacements, and is
    /// told when they have come out ([`Control::WorkersReplaced`]).
    async fn restart_workers(&mut self, name: &str, settle: bool) {
        if !self.worker_builds.contains_key(name) {
            return;
        }
        let mut failures = Vec::new();
        let mut restarts = Vec::new();
        for worker in self.workers_of(name) {
            let id = ir::Worker::id(name, &worker.name);
            let unit_name = stub::worker_unit(name, &worker.name);
            // A client stopped it: it stays stopped.
            if self.stopped_workers.contains(&unit_name) {
                continue;
            }
            let unit = self.build_worker_unit(name, &worker);
            if let Err(err) = self.install_unit(&unit_name, unit, Some(name)).await {
                self.out.error(format!("worker {id}: {err}")).await;
                failures.push(format!("worker {id}: {err}"));
                continue;
            }
            let (done, outcome) = watch::channel(None);
            self.worker_starts.insert(unit_name.clone(), outcome);
            restarts.push((id, unit_name, done));
        }
        let fingerprint = self.fingerprint(name);
        self.worker_builds.insert(name.to_string(), fingerprint);
        if settle {
            self.worker_rebuilds.insert(name.to_string());
        }
        let manager = self.manager.clone();
        let ctrl = self.ctrl_self.clone();
        let service = name.to_string();
        tokio::spawn(async move {
            for (id, unit, done) in restarts {
                let result = manager
                    .restart(unit)
                    .await
                    .map_err(|err| format!("worker {id} failed to start: {err}"));
                if let Err(err) = &result {
                    failures.push(err.clone());
                }
                let _ = done.send(Some(result));
            }
            if settle && let Some(ctrl) = ctrl.upgrade() {
                let _ = ctrl.send(Control::WorkersReplaced(service, failures)).await;
            }
        });
    }

    /// Answers whoever waits on a rebuild of service `name`'s Workers, now
    /// that their replacements have come out, and says again what is behind.
    async fn workers_replaced(&mut self, name: &str, failures: Vec<String>) {
        if !self.worker_rebuilds.remove(name) {
            return;
        }
        for failure in &failures {
            self.out.error(failure).await;
        }
        self.rebuild_settled(name, failures.is_empty());
        self.refresh_stale().await;
    }

    /// The service and the Worker that `name`, `<service>.<worker>`, names,
    /// if the source declares it.
    fn worker_named(&self, name: &str) -> Option<(String, ir::Worker)> {
        let (service, worker) = name.split_once('.')?;
        let worker = self
            .workers_of(service)
            .into_iter()
            .find(|w| w.name == worker)?;
        Some((service.to_string(), worker))
    }

    /// Starts `service`'s Worker `worker` anew, from the source as it is, as
    /// a client asked: stopped, if it runs, then started. Its start is what
    /// readiness waits on from here.
    async fn restart_worker(&mut self, service: &str, worker: &ir::Worker) {
        let id = ir::Worker::id(service, &worker.name);
        let unit_name = stub::worker_unit(service, &worker.name);
        self.stopped_workers.remove(&unit_name);
        let unit = self.build_worker_unit(service, worker);
        if let Err(err) = self.install_unit(&unit_name, unit, Some(service)).await {
            self.out.error(format!("worker {id}: {err}")).await;
            return;
        }
        let (done, outcome) = watch::channel(None);
        self.worker_starts.insert(unit_name.clone(), outcome);
        // Kept up with its service from here, if it was not.
        let fingerprint = self.fingerprint(service);
        self.worker_builds
            .entry(service.to_string())
            .or_insert(fingerprint);
        let manager = self.manager.clone();
        tokio::spawn(async move {
            let result = manager.restart(unit_name).await;
            let _ = done.send(Some(result.map_err(|err| err.to_string())));
        });
        self.out.status(format!("restarting worker {id}")).await;
    }

    /// Retires the units of Workers the source no longer declares, as a
    /// service gone from it is retired.
    async fn retire_undeclared_workers(&mut self) {
        let declared: HashSet<String> = self
            .services
            .iter()
            .flat_map(|s| {
                s.workers
                    .iter()
                    .map(|w| stub::worker_unit(&s.name, &w.name))
            })
            .collect();
        // A stop of one no longer declared, run or not, ends with it.
        self.stopped_workers
            .retain(|unit| declared.contains(unit.as_str()));
        let gone: Vec<UnitName> = self
            .units
            .keys()
            .filter(|u| u.as_str().starts_with(stub::WORKER_UNIT_PREFIX))
            .filter(|u| !declared.contains(u.as_str()))
            .cloned()
            .collect();
        for unit in gone {
            self.units.remove(&unit);
            let _ = self.manager.retire(unit.clone()).await;
            if let Some((name, _)) = classify_service(unit.as_str()) {
                self.out.service_removed(name, false).await;
            }
        }
        let services: HashSet<&str> = self.services.iter().map(|s| s.name.as_str()).collect();
        self.worker_builds
            .retain(|service, _| services.contains(service.as_str()));
    }

    /// Installs the infrastructure units the application needs (idempotent).
    ///
    /// Built from the parsed metadata, they are added to the desired set but not
    /// started. [`ensure_database`](Self::ensure_database) calls this before
    /// starting a database unit on demand, so the unit (and the shared cluster it
    /// requires) exist to be started.
    /// Snapshots the inputs for a live infra-stats refresh (object-storage bucket
    /// stats), or `None` when there's nothing to report yet. Synchronous and
    /// returns owned data so the async store walk in [`orchestrate`] holds no
    /// `!Sync` run state across an await.
    fn infra_stats_work(&self) -> Option<InfraStatsWork> {
        // Snapshot connection handles under a brief lock (no await held).
        let (objects_endpoint, pubsub_nsqd, pubsub_host) = {
            let out = self.outputs.lock().unwrap();
            (
                out.objects.as_ref().map(|o| endpoint_host(&o.endpoint)),
                out.pubsub_nsqd.clone(),
                out.pubsub.as_ref().map(|p| p.host.clone()),
            )
        };

        // The broker is asked for its backlog by the caller, off the run.
        let pubsub = pubsub_nsqd.zip(pubsub_host);

        // Objects need the app's declared buckets + the on-disk store (walked
        // asynchronously by the caller).
        let objects = objects_endpoint.and_then(|endpoint| {
            let buckets = resources::bucket_names_of(self.meta.as_ref()?);
            (!buckets.is_empty()).then(|| ObjectsStatsInputs {
                endpoint,
                buckets,
                data_dir: self.data.objects.clone(),
            })
        });

        if pubsub.is_none() && objects.is_none() {
            return None;
        }
        Some(InfraStatsWork {
            tx: self.out.tx.clone(),
            pubsub,
            objects,
        })
    }

    /// Installs the infrastructure units the app's metadata calls for that are
    /// not installed yet. Run again after a reload, it adds what the change
    /// declared — a database added while the run was up — and leaves the
    /// units already installed, running or not, as they are.
    async fn ensure_infra_installed(&mut self) -> Result<(), ManagerError> {
        let Some(meta) = self.meta.as_ref() else {
            return Ok(());
        };
        // The database unit names (the second tuple element) are derived on
        // demand from the metadata in `ensure_database`, so they're not stored.
        // The checkout the run's traces are from, named as its log records
        // name it.
        let workspace = crate::daemon::workspace::WorkspaceId::resolve(&self.app_root).worktree;
        let (units, _db_units) = resources::build_infra_units_with(
            meta,
            &self.infra,
            &self.cluster_id,
            &self.data,
            &self.outputs,
            Some(broker_sink(self.ctrl_self.clone())),
            &workspace,
        );
        let mut added = false;
        for unit in units {
            if !self.units.contains_key(&unit.name) {
                self.units.insert(unit.name.clone(), unit);
                added = true;
            }
        }
        for name in meta
            .data
            .resources
            .iter()
            .flat_map(|r| r.sql_databases.keys())
        {
            if !self.db_migrations_dirs.contains_key(name) {
                let dir = crate::daemon::infra::postgres::setup::migrations_for(meta, name);
                self.db_migrations_dirs.insert(name.clone(), dir);
            }
        }
        if added {
            self.manager.reload_config(self.units.clone()).await?;
        }
        self.infra_installed = true;
        Ok(())
    }

    /// Starts the servers the app's resources need that are not running yet —
    /// the object storage emulator, the NSQ server, the Redis server — for a
    /// reload: on the first parse a failure ends the run, and here it is said,
    /// and the rest go on.
    async fn start_declared_infra(&mut self) {
        if let Err(err) = self.start_objects().await {
            self.out
                .error(format!("start the object storage emulator: {err:#}"))
                .await;
        }
        if let Err(err) = self.start_pubsub().await {
            self.out
                .error(format!("start the NSQ server: {err:#}"))
                .await;
        }
        if let Err(err) = self.start_cache().await {
            self.out
                .error(format!("start the Redis server: {err:#}"))
                .await;
        }
    }

    /// Starts the object-storage emulator eagerly if the app declares any bucket
    /// that is *not* remapped to an external provider, mirroring the Go daemon
    /// (which starts it during run setup). This publishes its endpoint into the
    /// shared outputs so each service's runtime config can point bucket access at
    /// it. A no-op when no buckets are used or all of them are remapped.
    ///
    /// Each local bucket is also configured as it is declared (versioning,
    /// class, lifecycle rules, retention), whether the emulator is started
    /// here or already runs. The emulator applies the lifecycle rules as it
    /// starts and then hourly.
    async fn start_objects(&mut self) -> anyhow::Result<()> {
        let local_buckets: Vec<(String, _)> = self
            .meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .map(|r| {
                r.buckets
                    .values()
                    .filter(|b| !self.resource_bindings.objects.contains_key(&b.name))
                    .map(|b| (b.name.clone(), resources::bucket_settings(b)))
                    .collect()
            })
            .unwrap_or_default();
        if local_buckets.is_empty() {
            return Ok(());
        }
        let data_dir = self.data.objects.clone();
        if let Err(err) = resources::apply_bucket_settings(data_dir, &local_buckets).await {
            self.out
                .error(format!("configure the local buckets: {err}"))
                .await;
        }

        // Already running: its address is published.
        if self.outputs.lock().unwrap().objects.is_some() {
            return Ok(());
        }

        // Install the infra units (which now include the objects unit) and start
        // the emulator. It has no dependencies, so this brings it straight up.
        self.ensure_infra_installed().await?;
        self.out.status("Starting Object Storage server").await;
        self.manager.start(resources::OBJECTS_UNIT).await?;
        Ok(())
    }

    /// Starts the local NSQ (pubsub) server eagerly if the app declares any
    /// pubsub topics, replacing the embedded `nsqd` the Go daemon ran. This
    /// publishes its address into the shared outputs so each service's runtime
    /// config can point pubsub at it. A no-op when the app uses no pubsub, or
    /// when every topic is remapped to an NSQ Encore doesn't run, which the
    /// server has no channels for.
    async fn start_pubsub(&mut self) -> anyhow::Result<()> {
        // A topic remapped to a name NSQ doesn't take is left out of the
        // services' configs: say why, as a settings error.
        if let Some(meta) = self.meta.as_ref()
            && let Some(why) = invalid_remapped_topics(meta, &self.resource_bindings)
        {
            anyhow::bail!(why);
        }
        // Already running: its address is published. A subscription declared
        // since it started gets its channel now, as the ones before it got
        // theirs when it started, so that what is published before its
        // consumer first connects is kept for it; and one whose retry policy,
        // retention or filter changed is told.
        let running = self.outputs.lock().unwrap().pubsub_nsqd.clone();
        if let Some(nsqd) = running {
            if let Some(meta) = self.meta.as_ref() {
                crate::daemon::infra::pubsub::configure(
                    &nsqd,
                    &crate::daemon::infra::pubsub::subscriptions(meta, &self.resource_bindings),
                )
                .await;
            }
            return Ok(());
        }
        // NSQ doesn't deliver a key's messages in order, as the local broker
        // does: an ordered topic on one is said to be unordered, once.
        if let Some(meta) = self.meta.as_ref() {
            for (name, why) in unordered_remapped_topics(meta, &self.resource_bindings) {
                if self.warned_unordered.insert(name) {
                    self.out.notice(format!("warning: {why}")).await;
                }
            }
        }
        let has_topics = self.meta.as_ref().is_some_and(|meta| {
            crate::daemon::infra::pubsub::has_local_topics(meta, &self.resource_bindings)
        });
        if !has_topics {
            return Ok(());
        }

        // Install the infra units (which now include the pubsub unit) and start
        // the server. It has no dependencies, so this brings it straight up.
        self.ensure_infra_installed().await?;
        self.out.status("Starting PubSub server").await;
        self.manager.start(resources::PUBSUB_UNIT).await?;
        Ok(())
    }

    /// Starts the local Redis server eagerly if the app declares any Redis
    /// databases, replacing the `miniredis-encore` binary the Go daemon ran. This
    /// publishes its address into the shared outputs so each service's runtime
    /// config points its Redis databases at it. A no-op when the app declares
    /// none.
    ///
    /// Caches are not yet remappable to external providers, so every cluster
    /// uses the local server.
    async fn start_cache(&mut self) -> anyhow::Result<()> {
        // Already running: its address is published. Mount what the app has
        // declared since, which is new to the server.
        if self.outputs.lock().unwrap().cache.is_some() {
            self.mount_redis_databases();
            return Ok(());
        }
        let has_caches = self
            .meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .map(|r| !super::runtime_config::redis_names(r).is_empty())
            .unwrap_or(false);
        if !has_caches {
            return Ok(());
        }

        // Install the infra units (which now include the cache unit) and start
        // the server. It has no dependencies, so this brings it straight up.
        self.ensure_infra_installed().await?;
        self.out.status("Starting Redis server").await;
        self.manager.start(resources::CACHE_UNIT).await?;
        Ok(())
    }

    /// Mounts each of the app's Redis databases on the running Redis server,
    /// publishing the logical database each is for the services' runtime
    /// configs. A database mounted already keeps its number.
    fn mount_redis_databases(&mut self) {
        let Some(databases) = self
            .meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .map(super::runtime_config::redis_databases)
        else {
            return;
        };
        let Some(handle) = self.outputs.lock().unwrap().redis.clone() else {
            return;
        };
        let mounted = resources::mount_databases(&handle, &databases);
        if let Some(cache) = self.outputs.lock().unwrap().cache.as_mut() {
            cache.databases.extend(mounted);
        }
    }

    /// Starts the local telemetry receiver eagerly after parse. It publishes
    /// its endpoints into the shared outputs so each service gets standard
    /// `OTEL_EXPORTER_OTLP_*` variables pointing at it (and, once the SDK
    /// runtimes emit the new trace protocol, its Encore trace endpoint).
    /// Received traces land in the run's local trace store.
    async fn start_telemetry_receiver(&mut self) -> anyhow::Result<()> {
        self.ensure_infra_installed().await?;
        self.manager.start(resources::TRACE_UNIT).await?;
        self.call_tracing.start(in_daemon(self.edge_config()));
        if self.process_metrics.is_none() {
            self.process_metrics = self.start_process_metrics().map(Arc::new);
        }
        Ok(())
    }

    /// Records each service's CPU time and memory in a meter provider of its
    /// own, exporting to the local OTLP receiver, if it runs.
    fn start_process_metrics(&self) -> Option<ProcessMetrics> {
        let endpoint = self
            .outputs
            .lock()
            .unwrap()
            .trace
            .as_ref()?
            .endpoint
            .clone();
        let metrics = super::runtime_config::local_metrics(&endpoint);
        let handle = tokio::runtime::Handle::current();
        let config = encore_telemetry::MetricsConfig::default();
        let exporter = encore_telemetry::OtlpMetricsExporter::from_proto(
            &metrics,
            &config,
            encore_telemetry::ExportConfig::default(),
            &handle,
            |err| tracing::error!("process metrics are not exported: {err}"),
        )?;
        let exporter: Arc<dyn encore_telemetry::MetricsExporter> = Arc::new(exporter);
        let base = self.edge_config().resource;
        Some(ProcessMetrics::new_for_instances(
            move |service, instance| {
                let resource = encore_telemetry::ResourceConfig {
                    service_name: service.to_string(),
                    instance_id: instance.to_owned(),
                    ..base.clone()
                };
                let resource =
                    encore_telemetry::Resource::with_otel_resource_attributes(&resource, None);
                encore_telemetry::MeterProvider::start(config, resource, exporter.clone(), &handle)
            },
        ))
    }

    /// Points the process metrics at each service's current process. Takes
    /// `&mut self` (though it only reads) so the future stays `Send`.
    async fn observe_processes(&mut self) {
        let Some(metrics) = &self.process_metrics else {
            return;
        };
        let Ok(processes) = self.manager.measured_processes().await else {
            return;
        };
        let serving: HashMap<String, InstanceId> = self
            .builds
            .iter()
            .map(|(name, build)| (name.clone(), build.instance))
            .collect();
        metrics.set_instances(serving_processes(
            self.meta.as_deref(),
            &serving,
            &processes,
        ));
    }

    /// The run's telemetry receiver, head sampling and resource metadata.
    fn edge_config(&self) -> encore_gateway::edge::EdgeConfig {
        use encore_lib::runtimepb::{Deployment, Observability, RuntimeConfig, Telemetry};
        let endpoint = self
            .outputs
            .lock()
            .unwrap()
            .trace
            .as_ref()
            .map(|t| t.endpoint.clone());
        let traces: Vec<_> = (endpoint.as_deref())
            .map(super::runtime_config::local_collector)
            .into_iter()
            .collect();
        let metrics = endpoint
            .as_deref()
            .map(super::runtime_config::local_metrics)
            .unwrap_or_default();
        encore_gateway::edge::EdgeConfig::from_runtime_config(&RuntimeConfig {
            environment: Some(self.env_desc().environment()),
            deployment: Some(Deployment {
                deploy_id: "local".to_string(),
                observability: Some(Observability {
                    tracing: {
                        let rules = self.sampling.head.to_rules();
                        let mut providers = traces;
                        if providers.is_empty() && !rules.is_empty() {
                            providers.push(Default::default());
                        }
                        for provider in &mut providers {
                            provider.sampling_config = rules.clone();
                        }
                        providers
                    },
                    metrics,

                    telemetry: Some(Telemetry {
                        // Locally the gateways mark what they forward, and
                        // the run proxy checks calls (encore_gateway ADR
                        // 0003).
                        check_propagation: true,

                        ..Default::default()
                    }),

                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// The environment descriptor used when generating service runtime configs.
    fn env_desc(&self) -> EnvDesc {
        match self.mode {
            super::Mode::Run => EnvDesc::local(self.app_name.clone(), self.app_name.clone()),
            super::Mode::Test => EnvDesc::test(self.app_name.clone(), self.app_name.clone()),
        }
    }

    /// Starts what the run itself keeps up: the service set and frontends it
    /// was started with, if any. Called once, after the first parse.
    async fn start_own_pin(&mut self) -> anyhow::Result<()> {
        let Some(mut pin) = self.own_pin.take() else {
            return Ok(());
        };
        pin.services = self
            .start_service_set(pin.expr.as_ref())
            .await?
            .into_iter()
            .collect();
        if pin.frontends {
            self.start_frontends().await;
        }
        self.own_pin = Some(pin);
        Ok(())
    }

    /// Eagerly starts the services a service-set expression selects, evaluated
    /// against the parsed metadata, and returns their names. Each match is
    /// launched through the on-demand path (using its `run` command), with the
    /// resulting upstream discarded. A no-op without an expression, or before
    /// the application has been parsed. A name in it that no service has is
    /// said, and the rest started.
    async fn start_service_set(
        &mut self,
        expr: Option<&svcset::Expr>,
    ) -> anyhow::Result<Vec<String>> {
        let selection = {
            let (Some(expr), Some(meta)) = (expr, self.meta.as_ref()) else {
                return Ok(Vec::new());
            };
            svcset::eval_lenient(expr, &meta.data).context("failed to evaluate service set")?
        };
        for unknown in &selection.unknown {
            self.out.error(format!("service set: {unknown}")).await;
        }
        let names = selection.names;

        if names.is_empty() {
            let available = declared_services(self.meta.as_deref());
            if let Some(example) = available.first() {
                let names = available
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                self.out
                    .error(format!(
                        "No services matched your selection.\n  = note: available services: {names}\n  \
                         = help: try `--services {example}`. To change the default, set `run.default-services` in `.encore/settings.toml`"
                    ))
                    .await;
            } else {
                self.out
                    .error(format!(
                        "Encore found no services in this app.\n  = note: app root: {}\n  \
                         = help: declare a service by adding `encore.service.json` in its directory",
                        self.app_root.display()
                    ))
                    .await;
            }
            return Ok(names);
        }

        self.out
            .status(format!(
                "starting {} service(s) from service set",
                names.len()
            ))
            .await;
        for name in &names {
            // Trigger an eager launch; the resolved upstream isn't needed here.
            let (tx, _rx) = oneshot::channel();
            self.ensure_service(name.clone(), StartCause::other("service set"), tx)
                .await;
        }
        Ok(names)
    }

    /// Whether a service or frontend is up or on its way. While one is, the
    /// environment they were started in is the app's, whoever attaches.
    fn anything_running(&self) -> bool {
        !self.frontend_serving.is_empty()
            || !self.frontend_starts.is_empty()
            || !self.ready.is_empty()
            || !self.starting.is_empty()
            || !self.candidates.is_empty()
    }

    /// Says what each client keeps up where the workspace lists it.
    fn publish_kept_up(&self) {
        let kept = self
            .clients
            .iter()
            .map(|(id, pin)| (*id, pin.services.iter().cloned().collect()))
            .collect();
        *self.kept_up.lock().expect("kept_up poisoned") = kept;
    }

    /// Works out again what each client, and the run itself, keeps up, now
    /// that a change may have added services its service set selects or
    /// removed ones it kept up. A service newly selected is started; one no
    /// longer in the app is no longer kept up, and one no longer selected is
    /// stopped, as a client detaching stops what it kept up, unless something
    /// else keeps it up. One already kept up is left as it is, so a service a
    /// client stopped is not started again by an unrelated edit.
    async fn refresh_pins(&mut self) {
        let Some(meta) = self.meta.as_ref() else {
            return;
        };
        let known = declared_services(Some(meta));
        // A name no service has was said when the set was accepted; a service
        // removed since is not said again on every change.
        let selects = |pin: &Pin| -> Option<BTreeSet<String>> {
            let expr = pin.expr.as_ref()?;
            svcset::eval_lenient(expr, &meta.data)
                .ok()
                .map(|selection| selection.names.into_iter().collect())
        };
        let mut start = BTreeSet::new();
        let mut dropped = BTreeSet::new();
        let mut updates: Vec<(Option<u64>, BTreeSet<String>)> = Vec::new();
        let pins = self
            .clients
            .iter()
            .map(|(id, pin)| (Some(*id), pin))
            .chain(self.own_pin.as_ref().map(|pin| (None, pin)));
        for (id, pin) in pins {
            let now: BTreeSet<String> = match selects(pin) {
                Some(selected) => selected,
                None => pin
                    .services
                    .iter()
                    .filter(|name| known.contains(*name))
                    .cloned()
                    .collect(),
            };
            start.extend(
                now.iter()
                    .filter(|name| !pin.services.contains(*name))
                    .cloned(),
            );
            // One gone from the app is stopped by the reload already.
            dropped.extend(
                pin.services
                    .iter()
                    .filter(|name| !now.contains(*name) && known.contains(*name))
                    .cloned(),
            );
            updates.push((id, now));
        }
        for (id, services) in updates {
            match id {
                Some(id) => {
                    if let Some(pin) = self.clients.get_mut(&id) {
                        pin.services = services;
                    }
                }
                None => {
                    if let Some(pin) = self.own_pin.as_mut() {
                        pin.services = services;
                    }
                }
            }
        }
        self.publish_kept_up();
        let kept = self.pinned_services();
        for name in dropped {
            if kept.contains(&name) || !self.runs(&name) {
                continue;
            }
            self.stop_service(&name).await;
            self.out
                .status(format!("stopped service {name}: nothing keeps it up"))
                .await;
        }
        // Started through the run's own queue, not from here: a start may
        // parse, and this is the end of one.
        let Some(ctrl) = self.ctrl_self.upgrade() else {
            return;
        };
        for name in start {
            self.out
                .status(format!(
                    "starting service {name}: a client's service set selects it"
                ))
                .await;
            let ctrl = ctrl.clone();
            tokio::spawn(async move {
                let (tx, _rx) = oneshot::channel();
                let _ = ctrl
                    .send(Control::EnsureService(
                        name,
                        StartCause::other("service set"),
                        tx,
                    ))
                    .await;
            });
        }
    }

    /// The services some client — or the run itself — keeps up. With the
    /// frontends kept up that includes the services hosting one.
    fn pinned_services(&self) -> HashSet<String> {
        let mut pinned: HashSet<String> = self
            .clients
            .values()
            .chain(self.own_pin.as_ref())
            .flat_map(|pin| pin.services.iter().cloned())
            .collect();
        if self.frontends_wanted() {
            pinned.extend(self.frontend_hosts());
        }
        pinned
    }

    /// Whether some client, or the run itself, wants the frontends up.
    fn frontends_wanted(&self) -> bool {
        self.clients
            .values()
            .chain(self.own_pin.as_ref())
            .any(|pin| pin.frontends)
    }

    /// The services that host a frontend.
    fn frontend_hosts(&self) -> Vec<String> {
        frontend_hosts(self.meta.as_deref())
    }

    /// Answers a request that takes the app being served while it cannot
    /// be, its source not parsing: with why, and the run goes on. A client
    /// attaching is attached all the same; what it keeps up starts when the
    /// app is served.
    async fn unserved(&mut self, msg: Control) {
        let why = self
            .parse_failure
            .clone()
            .unwrap_or_else(|| "the application has not been parsed".to_string());
        match msg {
            Control::Attach(attach, reply) => {
                let _ = reply.send(self.attach(attach).await);
            }
            Control::EnsureService(service, _, reply) => {
                let _ = reply.send(Err(ResolveError::StartFailed {
                    service,
                    detail: why,
                }));
            }
            Control::EnsureDatabase(database, _, reply)
            | Control::MigrateDatabase(database, reply) => {
                let _ = reply.send(Err(DbResolveError::StartFailed {
                    database,
                    detail: why,
                    migration: false,
                }));
            }
            Control::EnsureClickHouse(database, reply) => {
                Run::clickhouse_unserved(database, why, reply);
            }
            Control::MigrateClickHouse(database, reply) => {
                Run::clickhouse_unserved(Some(database), why, reply);
            }
            // Nothing is running to restart: the environment and the
            // redaction are what the app starts with.
            Control::Reset(env, redact, reply) => {
                self.env = env;
                if let Some(redact) = redact {
                    self.set_redaction(redact);
                }
                let _ = reply.send(());
            }
            Control::Rebuild(_, reply) => {
                let (done, outcome) = oneshot::channel();
                let _ = done.send(Vec::new());
                let _ = reply.send(super::Rebuilding {
                    started: Vec::new(),
                    outcome,
                });
            }
            Control::Command(_) => {
                self.out
                    .error(format!("{why}: the app is served once it parses"))
                    .await;
            }
            _ => {}
        }
    }

    /// Attaches a client: starts what it asks to have kept up, and keeps it up
    /// until the client detaches.
    ///
    /// The client brings an environment. It becomes the app's if nothing is
    /// running — and stays the app's, for everything started from here on,
    /// until nothing is running again. If something is, the app keeps the
    /// environment that started it and the reply says where the client's
    /// differs, unless the client asked for a reset.
    async fn attach(&mut self, attach: super::Attach) -> super::Attached {
        self.catch_up().await;
        if attach.reset && self.anything_running() {
            self.stop_everything().await;
        }
        let (env_differs, redaction_differs) = if self.anything_running() {
            let redaction_differs = attach.redact.is_some_and(|redact| redact != self.redact);
            (
                env_differences(self.env.as_deref(), attach.env.as_deref()),
                redaction_differs,
            )
        } else {
            self.env = attach.env.clone();
            if let Some(redact) = attach.redact {
                self.set_redaction(redact);
            }
            (Vec::new(), false)
        };

        // Registered before anything starts: from here on, a change is
        // parsed for this client as it is made.
        self.clients.insert(
            attach.client,
            Pin {
                expr: attach.service_set.clone(),
                services: Default::default(),
                frontends: attach.frontends,
            },
        );
        self.update_eager();
        // Not served while the source does not parse: what the client keeps
        // up starts when the app is.
        if !self.serving {
            return super::Attached {
                services: Vec::new(),
                env_differs,
                redaction_differs,
            };
        }
        let services = match self.start_service_set(attach.service_set.as_ref()).await {
            Ok(services) => services,
            Err(err) => {
                self.out.error(format!("{err:#}")).await;
                Vec::new()
            }
        };
        if let Some(pin) = self.clients.get_mut(&attach.client) {
            pin.services = services.iter().cloned().collect();
        }
        self.publish_kept_up();
        if attach.frontends {
            self.start_frontends().await;
        }
        super::Attached {
            services,
            env_differs,
            redaction_differs,
        }
    }

    /// Detaches a client. What it alone kept up is stopped at once; what
    /// another client keeps up, or was started for some other reason — a
    /// request, a delivery — carries on.
    async fn detach(&mut self, client: u64) {
        let Some(pin) = self.clients.remove(&client) else {
            return;
        };
        self.update_eager();
        self.publish_kept_up();
        if pin.frontends && !self.frontends_wanted() {
            self.stop_frontends().await;
        }
        let kept = self.pinned_services();
        for name in pin.services {
            if kept.contains(&name) || !self.runs(&name) {
                continue;
            }
            self.stop_service(&name).await;
            self.out
                .status(format!("stopped service {name}: nothing keeps it up"))
                .await;
        }
    }

    /// Stops every service and frontend, takes `env` as the app's environment
    /// and, if given, whether to redact Sensitive Values, telling every
    /// client when that changes, and starts what the attached clients keep
    /// up again.
    async fn reset(&mut self, env: Option<Arc<BTreeMap<String, String>>>, redact: Option<bool>) {
        self.catch_up().await;
        self.out
            .notice("resetting: restarting everything in this environment")
            .await;
        self.stop_everything().await;
        self.env = env;
        if let Some(redact) = redact.filter(|r| *r != self.redact) {
            self.set_redaction(redact);
            self.out.notice(redaction_changed(redact)).await;
        }
        self.start_pins(true).await;
    }

    /// Starts what each attached client keeps up and, if `own`, what the run
    /// itself does, saying what fails to start rather than failing on it.
    async fn start_pins(&mut self, own: bool) {
        let pins: Vec<(Option<u64>, Pin)> = self
            .clients
            .iter()
            .map(|(id, pin)| (Some(*id), pin.clone()))
            .chain(self.own_pin.clone().filter(|_| own).map(|pin| (None, pin)))
            .collect();
        for (client, pin) in pins {
            let services = match self.start_service_set(pin.expr.as_ref()).await {
                Ok(services) => services,
                Err(err) => {
                    self.out.error(format!("{err:#}")).await;
                    Vec::new()
                }
            };
            let services = services.into_iter().collect();
            match client {
                Some(id) => {
                    if let Some(pin) = self.clients.get_mut(&id) {
                        pin.services = services;
                    }
                }
                None => {
                    if let Some(pin) = self.own_pin.as_mut() {
                        pin.services = services;
                    }
                }
            }
        }
        self.publish_kept_up();
        // Started only where they are not up already.
        if self.frontends_wanted() {
            self.start_frontends().await;
        }
    }

    /// Stops every service and frontend, leaving infrastructure — databases,
    /// queued messages, cache contents — as it is.
    async fn stop_everything(&mut self) {
        self.stop_frontends().await;
        let mut names: Vec<String> = self
            .ready
            .iter()
            .chain(self.starting.keys())
            .chain(self.candidates.keys())
            .cloned()
            .collect();
        // And those running only their Workers.
        names.extend(self.worker_builds.keys().cloned());
        names.sort();
        names.dedup();
        for name in names {
            self.stop_service(&name).await;
        }
    }

    /// Stops service `name`, leaving it cold: it starts again, from the source
    /// as it then is, the next time something needs it.
    ///
    /// Without holding up the run. Its instances are asked to stop and not
    /// waited for, and the service's next start is a new instance on another
    /// port, so it need not wait for the old process to go: a frontend it
    /// hosts is reached on its front's port, not the service's.
    async fn stop_service(&mut self, name: &str) {
        self.stop_workers(name).await;
        self.stop_main(name).await;
    }

    /// Stops service `name`'s main process, as [`stop_service`] does,
    /// leaving its Workers running: what stopping an idle service does, since
    /// a Worker is not idle for want of requests.
    ///
    /// [`stop_service`]: Self::stop_service
    async fn stop_main(&mut self, name: &str) {
        if let Some(candidate) = self.candidates.remove(name) {
            stub::release_port(&candidate.build.definition);
            self.retire_instance(candidate.build.instance).await;
        }
        // Stopped before it was up: whoever waited for it is told so, and
        // what that start reports when it ends is no longer anyone's. The
        // next start is one of its own.
        self.restart_when_up.remove(name);
        if let Some(start) = self.starting.remove(name) {
            let err = ResolveError::StartFailed {
                service: name.to_string(),
                detail: "stopped before it was up".to_string(),
            };
            for waiter in start.waiters {
                let _ = waiter.send(Err(err.clone()));
            }
            if let Some(build) = start.build {
                stub::release_port(&build.definition);
                self.retire_instance(build.instance).await;
            }
        }
        // Stopped, it is not on an old build: whoever waited for its new one
        // has nothing left to wait for.
        self.rebuild_settled(name, true);
        let serving = self.builds.remove(name);
        let known = self.addrs.remove(name).is_some();
        self.ready.remove(name);
        self.built.remove(name);
        self.failed_rebuilds.remove(name);
        self.failed_at.remove(name);
        self.activity.lock().unwrap().remove(name);
        if !known {
            return;
        }
        if let Some(serving) = serving {
            self.retire_instance(serving.instance).await;
        }
        // A retired instance's state changes are no longer reported as the
        // service's, so say what became of the service here.
        let lang = self.service_lang(name);
        self.out.service_stopped(name.to_string(), lang).await;
        self.refresh_stale().await;
    }

    /// Stops the frontends that are up, and the services hosting one that
    /// nothing else keeps up. Each stop is begun, not waited for: a dev
    /// server may take its time, and neither the run nor the process manager
    /// stands still for it. Starting one again while it is on its way down is
    /// held until it is down.
    async fn stop_frontends(&mut self) {
        let kept = self.pinned_services();
        for name in self.frontend_hosts() {
            if self.ready.contains(&name) && !kept.contains(&name) {
                self.stop_service(&name).await;
            }
        }
        let mut up: Vec<String> = self
            .frontend_serving
            .keys()
            .chain(self.frontend_starts.keys())
            .cloned()
            .collect();
        up.sort();
        up.dedup();
        for name in up {
            if self.stop_frontend(&name).await {
                self.out.frontend_stopped(name).await;
            }
        }
    }

    /// Stops the services nothing has needed for the idle time: no request in
    /// flight, none seen for that long, and no client keeping them up.
    async fn reap_idle(&mut self) {
        let Some(idle) = self.idle else {
            return;
        };
        self.forget_lost_deliveries().await;
        let pinned = self.pinned_services();
        let now = std::time::Instant::now();
        let quiet_for =
            |a: &ServiceActivity| a.in_flight == 0 && now.duration_since(a.last) >= idle;
        let mut quiet: Vec<String> = {
            let activity = self.activity.lock().unwrap();
            // A service hosting a frontend is needed, too, while a browser
            // holds a connection to its front.
            let fronts = self.frontend_activity.lock().unwrap();
            self.ready
                .iter()
                .filter(|name| !pinned.contains(*name) && !self.candidates.contains_key(*name))
                .filter(|name| {
                    activity.get(*name).is_some_and(quiet_for)
                        && fronts.get(*name).is_none_or(quiet_for)
                })
                .cloned()
                .collect()
        };
        quiet.sort();
        for name in quiet {
            // Its Workers keep running.
            self.stop_main(&name).await;
            self.out
                .status(format!("stopped service {name}: idle"))
                .await;
        }

        // The frontends the same way, by the connections to their fronts.
        if self.frontends_wanted() {
            return;
        }
        let mut quiet: Vec<String> = {
            let activity = self.frontend_activity.lock().unwrap();
            self.frontend_serving
                .keys()
                .filter(|name| !self.frontend_starts.contains_key(*name))
                .filter(|name| activity.get(*name).is_some_and(quiet_for))
                .cloned()
                .collect()
        };
        quiet.sort();
        for name in quiet {
            self.stop_frontend(&name).await;
            self.out.frontend_stopped(name.clone()).await;
            self.out
                .status(format!("stopped frontend {name}: idle"))
                .await;
        }
    }

    /// The URL of the gateway named `name`: its name on the app port
    /// (workspace ADR 0008). `None` before the first parse, when no gateway is
    /// running yet.
    fn gateway_url(&self, name: &str) -> Option<String> {
        self.gateways.get(name).map(|_| self.named_url(name))
    }

    /// The URL of the component `name` on the app port, as the session has
    /// it: `http://<name>.localhost:<port>`. A client reaching the app port at
    /// a port of its own (a mapping) is shown it at that one.
    fn named_url(&self, name: &str) -> String {
        named_url(name, self.proxy_addr.port())
    }

    /// The default gateway's base URL — "the app's gateway" wherever one URL is
    /// wanted (the run's headline, a frontend consuming an undeclared gateway).
    fn default_gateway_url(&self) -> Option<String> {
        self.gateway_url(self.default_gateway.as_deref()?)
    }

    /// Every running gateway's URL, by name.
    fn gateway_urls(&self) -> BTreeMap<String, String> {
        self.gateways
            .keys()
            .filter_map(|name| self.gateway_url(name).map(|url| (name.clone(), url)))
            .collect()
    }

    /// The frontends and gateways service `name`'s code names, as the parse
    /// records its usage of them: of the run's, what its processes are told
    /// of, with the ones it hosts ([`given_to`]).
    fn named_by(&self, name: &str) -> encore_runtimecfg::slice::Named {
        self.meta
            .as_ref()
            .map(|meta| crate::daemon::build::named_by(&meta.data, name))
            .unwrap_or_default()
    }

    /// The URLs of the gateways service `name` is told of, by name: those
    /// its code names, and the one it hosts.
    fn service_gateway_urls(&self, name: &str) -> BTreeMap<String, String> {
        given_to(name, &self.named_by(name).gateways, self.gateway_urls())
    }

    /// The origins of the frontends service `name` is told of, by name:
    /// those its code names, and the one it hosts.
    fn service_frontend_origins(&self, name: &str) -> BTreeMap<String, Vec<String>> {
        given_to(
            name,
            &self.named_by(name).frontends,
            self.frontend_origins(),
        )
    }

    /// The base URL services use to reach one another.
    ///
    /// The *reverse proxy*, not a gateway: service-to-service calls are
    /// internal, so they neither need CORS nor should pay for an extra hop, and
    /// routing to a service on demand is the proxy's job. Only browser-facing
    /// URLs go through a gateway.
    ///
    /// The proxy may bind a wildcard interface, which is not dialable, so this
    /// is its advertised address.
    /// The app's databases on a server of their own, which the run reaches
    /// there, as `encore run` says when it starts. A test session reaches
    /// none of them; and when the remaps can't be read, the services' starts
    /// say why.
    fn external_databases(&self) -> Vec<RunExternalDatabase> {
        if self.mode.is_test() {
            return Vec::new();
        }
        crate::daemon::remapped_databases(&self.app_root, self.secrets.manager())
            .unwrap_or_default()
            .into_iter()
            .map(|(name, remapped)| RunExternalDatabase {
                name,
                server: remapped.server,
                by: remapped.by.to_string(),
            })
            .collect()
    }

    /// The app's topics on an NSQ Encore doesn't run, which the run reaches
    /// there, as `encore run` says when it starts. A test session's
    /// resource bindings are empty, so it reaches none of them.
    fn external_topics(&self) -> Vec<RunExternalTopic> {
        let Some(resources) = self.meta.as_ref().and_then(|m| m.data.resources.as_ref()) else {
            return Vec::new();
        };
        let mut names: Vec<&String> = resources.pubsub_topics.keys().collect();
        names.sort();
        names
            .into_iter()
            .filter_map(|name| {
                let remapped = self.resource_bindings.pubsub_topic(name)?;
                Some(RunExternalTopic {
                    name: name.clone(),
                    broker: remapped.uri(name),
                    by: remapped.by,
                })
            })
            .collect()
    }

    /// The app port's base URL, as a client on this machine dials it.
    fn app_base(&self) -> String {
        format!("http://{}", listen::advertised(self.proxy_addr))
    }

    /// The base URL services call each other at, which service discovery
    /// gives them: the proxy's calls listener, not the app port.
    fn service_base(&self) -> String {
        format!("http://{}", self.calls_addr)
    }

    /// The interface the app is reached on: the app port's.
    fn app_ip(&self) -> std::net::IpAddr {
        self.proxy_addr.ip()
    }

    /// The gateway service `name` hosts, as its program is to serve it: named
    /// after the service, at the URL its listener has, with the routes exposed
    /// on it and the CORS policy a stock gateway of its declaration would be
    /// served with. `None` for a service hosting no gateway.
    fn hosted_gateway(&self, name: &str) -> Option<encore_lib::runtimepb::Gateway> {
        let gateway = self
            .last_gateways
            .iter()
            .find(|gw| matches!(&gw.host, ir::GatewayHost::Service(host) if host == name))?;
        Some(encore_lib::runtimepb::Gateway {
            // As a deployed gateway's resource is named.
            rid: format!("gw:{}", gateway.name),
            encore_name: gateway.name.clone(),
            origins: self.gateway_url(&gateway.name).into_iter().collect(),
            cors: Some(gateway_cors(
                Some(gateway),
                self.app_ip(),
                self.computed_cors(&gateway.name),
                &self.frontend_cors_origins(),
            )),
            paths: Some(gateway_paths(Some(gateway))),
            csrf: gateway.csrf.as_ref().map(ir::Csrf::to_proto),
            routes: self.routes_for(&gateway.name),

            ..Default::default()
        })
    }

    /// The routes exposed on `gateway`, from the last parse.
    ///
    /// Only endpoints marked as exposed on this gateway are included — that is
    /// what makes gateway exposure real: an endpoint exposed only on `admin`
    /// has no route on `api`, so it 404s there.
    fn routes_for(&self, gateway: &str) -> Vec<encore_gateway::Route> {
        self.last_routes
            .gateways
            .get(gateway)
            .cloned()
            .unwrap_or_default()
    }

    /// Takes `routes` as the last parse's, reporting the API specs they
    /// could not be read from.
    async fn set_routes(&mut self, routes: Option<encore_parser::routes::MetaRoutes>) {
        for why in &routes.as_ref().unwrap_or(&self.last_routes).unread {
            self.out.error(format!("routes: {why}")).await;
        }
        if let Some(routes) = routes {
            self.take_routes(routes);
        }
    }

    /// Takes `routes` as the last parse's, and hands them out.
    fn take_routes(&mut self, routes: encore_parser::routes::MetaRoutes) {
        self.last_routes = Arc::new(routes);
        self.hand_out_routes();
    }

    /// Hands the last parse's routes out, as the run redacts or not: to the
    /// run proxy at once, and to each service started from here on.
    fn hand_out_routes(&mut self) {
        self.handed_routes =
            super::runtime_config::handed_routes(self.last_routes.clone(), self.redact);
        self.call_tracing.set_routes(&self.handed_routes);
    }

    /// Redacts Sensitive Values from here on when `redact`, and records them
    /// as sent otherwise: the routes the run proxy records by are given again,
    /// and a service process started from here on is given its own.
    fn set_redaction(&mut self, redact: bool) {
        if redact != self.redact {
            self.redact = redact;
            self.hand_out_routes();
        }
    }

    /// Brings up one gateway per declaration from the last parse, spawning each
    /// onto `tasks`. The listener of a gateway a service hosts is served by
    /// that service's process, its Gateway Program, with the service's
    /// Middleware: each request is handed to it as it came, and the program
    /// started on demand as any service is.
    ///
    /// Deferred until after a parse because a gateway's CORS policy is part of
    /// its declaration: starting one with a stand-in policy and correcting it
    /// later would briefly serve the wrong `Access-Control-*` headers, which is
    /// worse than starting a moment later. Idempotent — a reload that leaves
    /// the gateway set unchanged restarts nothing.
    ///
    /// A gateway listens on a loopback port of the run's own, which nobody
    /// dials but the app port: it is reached by its name there (workspace ADR
    /// 0008).
    async fn start_gateways(
        &mut self,
        tasks: &mut GatewayTasks,
        declared: &[encore_parser::ir::Gateway],
        default_gateway: Option<String>,
    ) -> anyhow::Result<()> {
        // An app that declares no gateway has none: its services are reached
        // through the app port by path alone.
        let names: Vec<String> = declared.iter().map(|gw| gw.name.clone()).collect();
        self.default_gateway = default_gateway;

        for name in &names {
            if self.gateways.contains_key(name) {
                continue;
            }
            // Pinned before the gateway is announced: the app port forwards
            // to the port it is on.
            let (listener, addr) = bind_listener(
                ListenTarget::Internal("gateway"),
                SocketAddr::from(([127, 0, 0, 1], 0)),
            )?;
            let served = self.served_as(name, declared);
            let (kept, listener) = KeptSocket::keep(listener)
                .with_context(|| format!("failed to retain socket for gateway {name}"))?;
            let retire = self.spawn_gateway(tasks, name, listener, &served);
            let url = self.named_url(name);
            self.out
                .status(match &served {
                    Served::Program { service } => format!(
                        "gateway {name} listening on {addr} for {url}, served by service {service}"
                    ),
                    Served::Stock { .. } => {
                        format!("gateway {name} listening on {addr} for {url}")
                    }
                })
                .await;
            self.gateways.insert(
                name.clone(),
                ResolvedGateway {
                    addr,
                    listener: kept,
                    served,
                    retire,
                },
            );
        }

        // Routed to from now on, before anyone is told where they are.
        self.publish_directory();
        // Report every gateway's URL as one structured event, so the UI can
        // show them without reconstructing addresses from status lines.
        let urls: BTreeMap<String, String> = self
            .gateways
            .keys()
            .filter_map(|name| self.gateway_url(name).map(|url| (name.clone(), url)))
            .collect();
        self.out
            .gateways(urls, self.default_gateway.clone().unwrap_or_default())
            .await;
        Ok(())
    }

    /// The CORS policy of the gateway `name` as the app's metadata has it:
    /// the headers of the endpoints exposed on it, computed by the parser.
    fn computed_cors(&self, name: &str) -> Option<&encore_lib::metapb::GatewayCors> {
        self.meta
            .as_ref()?
            .data
            .resources
            .as_ref()?
            .gateways
            .get(name)?
            .cors
            .as_ref()
    }

    /// What serves the gateway `name` as `declared` says it is.
    fn served_as(&self, name: &str, declared: &[ir::Gateway]) -> Served {
        let gateway = declared.iter().find(|gw| gw.name == name);
        match gateway.map(|gw| &gw.host) {
            Some(ir::GatewayHost::Service(service)) => Served::Program {
                service: service.clone(),
            },
            _ => Served::Stock {
                cors: gateway_cors(
                    gateway,
                    self.app_ip(),
                    self.computed_cors(name),
                    &self.frontend_cors_origins(),
                ),
                paths: gateway_paths(gateway),
                csrf: gateway
                    .and_then(|gw| gw.csrf.as_ref())
                    .map(ir::Csrf::to_proto),
                routes: self.routes_for(name),
            },
        }
    }

    /// Serves the gateway `name` on `listener` as `served` says, until the
    /// run ends or the token returned is cancelled.
    fn spawn_gateway(
        &self,
        tasks: &mut GatewayTasks,
        name: &str,
        listener: std::net::TcpListener,
        served: &Served,
    ) -> CancellationToken {
        let server = self.gateway.clone();
        let run = self.cancel.clone();
        let retire = self.cancel.child_token();
        let cancel = retire.clone();
        match served {
            Served::Program { service } => {
                let resolver = Arc::new(ProgramResolver::new(
                    self.ctrl_self.clone(),
                    name,
                    self.hosted_gateways.clone(),
                ));
                let (events, ev_rx) = mpsc::channel(PROXY_EVENTS);
                tokio::spawn(count_requests(ev_rx, self.activity.clone()));
                let service = service.clone();
                tasks.spawn(serve_retirable(retire.clone(), run, async move {
                    server
                        .serve_program(service, listener, resolver, events, cancel)
                        .await
                }));
            }
            Served::Stock {
                cors,
                paths,
                csrf,
                routes,
            } => {
                let (cors, paths, csrf, routes) =
                    (cors.clone(), *paths, csrf.clone(), routes.clone());
                // A gateway hands the proxy calls, as a service does: on
                // its calls listener, where they are judged by their mark.
                let upstream = self.calls_addr;
                let gw_name = name.to_string();
                let telemetry = in_daemon(self.edge_config());
                tasks.spawn(serve_retirable(retire.clone(), run, async move {
                    server
                        .serve(
                            gw_name, listener, upstream, cors, paths, csrf, routes, telemetry,
                            cancel,
                        )
                        .await
                }));
            }
        }
        retire
    }

    /// Brings the gateways' listeners in line with the gateways a reload
    /// read: a gateway now served otherwise — a stock one now hosted by a
    /// service, a program of another service, a stock one with other routes
    /// or CORS — is served by a new server on the same socket; one no longer
    /// declared stops; one newly declared starts.
    ///
    /// Without it a listener kept serving as the first parse said: a stock
    /// gateway a service came to host went on routing straight to the service,
    /// past the Middleware it now has.
    async fn reconcile_gateways(&mut self, tasks: &mut GatewayTasks) {
        let declared = self.last_gateways.clone();
        let names: BTreeSet<String> = declared.iter().map(|gw| gw.name.clone()).collect();
        let new_default = self.last_default_gateway.clone();

        let removed: Vec<String> = self
            .gateways
            .keys()
            .filter(|name| !names.contains(*name))
            .cloned()
            .collect();
        for name in removed {
            if let Some(gateway) = self.gateways.remove(&name) {
                gateway.retire.cancel();
                self.out
                    .status(format!("gateway {name} is no longer declared: stopped"))
                    .await;
            }
        }

        let running: Vec<String> = self.gateways.keys().cloned().collect();
        for name in running {
            let Some(gateway) = self.gateways.get(&name) else {
                continue;
            };
            let served = self.served_as(&name, &declared);
            if gateway.served == served {
                continue;
            }
            let listener = match gateway.listener.reopen() {
                Ok(listener) => listener,
                Err(err) => {
                    self.out
                        .error(format!(
                            "gateway {name} could not be restarted for its change: {err}; \
                             restart the run"
                        ))
                        .await;
                    continue;
                }
            };
            let what = match (&gateway.served, &served) {
                (_, Served::Program { service }) => {
                    format!("gateway {name} is now served by service {service}")
                }
                (Served::Program { .. }, Served::Stock { .. }) => {
                    format!("gateway {name} is now served by Encore's gateway")
                }
                (Served::Stock { .. }, Served::Stock { .. }) => {
                    format!("gateway {name} reloaded its routes and CORS policy")
                }
            };
            gateway.retire.cancel();
            let retire = self.spawn_gateway(tasks, &name, listener, &served);
            if let Some(gateway) = self.gateways.get_mut(&name) {
                gateway.served = served;
                gateway.retire = retire;
            }
            self.out.status(what).await;
        }

        if let Err(err) = self.start_gateways(tasks, &declared, new_default).await {
            self.out
                .error(format!("a newly declared gateway could not start: {err:#}"))
                .await;
        }
        // Services know every gateway by its URL, from when they started.
        self.refresh_stale().await;
    }

    async fn start_proxy(&mut self) -> anyhow::Result<JoinHandle<anyhow::Result<()>>> {
        // Bound when the run began, if it could be. If not — a port asked
        // for, or the first try failing — it is bound here, pinning the port:
        // every client reaches the app at this address. The calls listener
        // likewise: every gateway forwards to it, and services reach each
        // other through it.
        let listener = match self.proxy_listener.take() {
            Some(listener) => listener,
            None => {
                let (listener, addr) = bind_listener(ListenTarget::AppPort, self.proxy_addr)?;
                self.proxy_addr = addr;
                listener
            }
        };
        let addr = self.proxy_addr;
        let calls = match self.calls_listener.take() {
            Some(listener) => listener,
            None => {
                let (listener, addr) =
                    bind_listener(ListenTarget::Internal("service calls"), self.calls_addr)?;
                self.calls_addr = addr;
                listener
            }
        };

        let resolver = Arc::new(ControllerResolver {
            ctrl: self.ctrl_self.clone(),
        });

        // The proxy reports each request it routes; a task converts those into
        // request events on the run's output stream (the request feed).
        let (ev_tx, ev_rx) = mpsc::channel::<ProxyRequestEvent>(PROXY_EVENTS);
        tokio::spawn(forward_requests(
            ev_rx,
            self.out.clone(),
            self.activity.clone(),
            self.sync.clone(),
        ));

        let proxy = self.proxy.clone();
        let app = self.app_port.clone();
        let cancel = self.cancel.clone();
        let tracing = self.call_tracing.clone();
        let listeners_closed = if cfg!(windows) {
            let (tx, rx) = oneshot::channel();
            self.proxy_listeners_closed = Some(rx);
            Some(tx)
        } else {
            None
        };
        let task = tokio::spawn(async move {
            proxy
                .serve(
                    listener,
                    calls,
                    resolver,
                    app,
                    cancel,
                    ev_tx,
                    tracing,
                    listeners_closed,
                )
                .await
        });

        self.out
            .status(format!("app port listening on {addr}"))
            .await;
        Ok(task)
    }

    /// Starts the database proxy, returning the task serving it. The proxy routes
    /// each connection by its `database` startup parameter (an Encore database
    /// name), ensuring that database is up — bringing the cluster and the database
    /// online on demand — before forwarding the connection to it.
    ///
    /// Like the reverse proxy, the listen address is checked eagerly so a bind
    /// failure fails the run here rather than from inside the proxy task.
    async fn start_db_proxy(&mut self) -> anyhow::Result<JoinHandle<anyhow::Result<()>>> {
        // Pinned like the reverse proxy's: services get this address as
        // `db_proxy_base` in their runtime config, so it has to be the real one.
        let listener = match self.db_proxy_listener.take() {
            Some(listener) => listener,
            None => {
                let (listener, addr) =
                    bind_listener(ListenTarget::Internal("db proxy"), self.db_proxy_addr)?;
                self.db_proxy_addr = addr;
                listener
            }
        };
        let addr = self.db_proxy_addr;

        let resolver: Arc<dyn DatabaseResolver> = Arc::new(DbControllerResolver {
            ctrl: self.ctrl_self.clone(),
            claim: proxy::ClusterClaim {
                id: self.cluster_id.clone(),
                driver: self.infra.postgres().clone(),
                // The run makes sure of its databases itself, and hears when
                // the cluster is stopped.
                ensure: None,
            },
        });

        let proxy = self.db_proxy.clone();
        let cancel = self.cancel.clone();
        let task = tokio::spawn(async move { proxy.serve(listener, resolver, cancel).await });

        self.out
            .status(format!("db proxy listening on {addr}"))
            .await;
        Ok(task)
    }

    /// Handles a request to ensure a service is running, without blocking the
    /// driver loop on readiness. Replies immediately when possible; otherwise
    /// registers the caller as a waiter and, for the first waiter, installs the
    /// unit and kicks off an off-task readier that reports back via
    /// [`Control::ServiceReady`].
    async fn ensure_service(
        &mut self,
        name: String,
        cause: StartCause,
        reply: oneshot::Sender<Result<Upstream, ResolveError>>,
    ) {
        // A service about to start starts from the source as it is, which
        // means knowing what the source is: parse what changed while nobody
        // was attached. One that is already up answers as it is.
        if !self.ready.contains(&name) && !self.starting.contains_key(&name) {
            self.catch_up().await;
        }

        // Reject services that are neither declared in the metadata nor already
        // installed.
        if !self.is_known_service(&name) && !self.addrs.contains_key(&name) {
            let _ = reply.send(Err(ResolveError::UnknownService(name)));
            return;
        }

        // One with no main process runs only its Workers: there is nothing
        // to reach.
        if !self.has_main_process(&name) {
            if let Err(detail) = self.align_sdk(&name).await {
                self.out.error(format!("service {name}: {detail}")).await;
            }
            self.start_workers(&name, cause.describe()).await;
            let _ = reply.send(Err(ResolveError::StartFailed {
                service: name.clone(),
                detail: format!(
                    "service {name} has no main process (its \"api\" is false): it runs \
                     only its Workers, and serves nothing"
                ),
            }));
            return;
        }

        // Already ready with a known address: reply right away.
        if self.ready.contains(&name)
            && let Some(&addr) = self.addrs.get(&name)
        {
            let _ = reply.send(Ok(localhost_upstream(addr)));
            return;
        }

        // Join the in-flight startup, or begin one for the first waiter.
        if let Some(start) = self.starting.get_mut(&name) {
            start.waiters.push(reply);
            return;
        }
        // The build that served it went down while a new one was on its way:
        // the start begun here builds the source as it is, too, and replaces
        // that one, which would otherwise come up beside it and be lost
        // track of. Whoever waited for the new build waits no more.
        if let Some(candidate) = self.candidates.remove(&name) {
            self.retire_instance(candidate.build.instance).await;
            self.rebuild_settled(&name, true);
        }
        self.starts += 1;
        let attempt = self.starts;
        self.starting.insert(
            name.clone(),
            Start {
                attempt,
                waiters: vec![reply],
                build: None,
                secrets: self.secrets.current(),
            },
        );
        // Install the unit (a quick reload_config round-trip) before kicking
        // off the readiness wait off the loop.
        let installed = self.ensure_unit_installed(&name).await;
        // Its Workers start with it, whether its main process comes up or
        // not: they are processes of their own.
        self.start_workers(&name, "its service started").await;
        let build = match installed {
            Ok(build) => build,
            Err(err) => {
                self.service_ready(name, attempt, Err(err)).await;
                return;
            }
        };
        let (instance, addr) = (build.instance, build.addr);
        if let Some(start) = self.starting.get_mut(&name) {
            start.build = Some(build);
        }
        let readier = self.readier.clone();
        let manager = self.manager.clone();
        let cancel = self.cancel.clone();
        let ctrl = self.ctrl_self.clone();
        let cause = cause.encode();
        let unit = name.clone();
        tokio::spawn(async move {
            let result = readier
                .ready(unit, instance, addr, cause, manager, cancel)
                .await;
            // If the run has ended the weak handle won't upgrade; the started
            // process (if any) is then owned by the manager and stopped on
            // shutdown, which is fine.
            if let Some(ctrl) = ctrl.upgrade() {
                let _ = ctrl
                    .send(Control::ServiceReady(name, attempt, result))
                    .await;
            }
        });
    }

    /// Answers a [`Control::Ready`]: waits, off the loop, for every service
    /// the run itself keeps up (the services hosting a frontend included,
    /// when it keeps the frontends up) and every database one of those uses
    /// to be up or to have failed to start. One that is starting is waited
    /// for, one that failed is answered with why, and one that is neither is
    /// started.
    async fn ready(&mut self, reply: oneshot::Sender<super::Readiness>) {
        let mut services: BTreeSet<String> = self
            .own_pin
            .as_ref()
            .map(|pin| pin.services.iter().cloned().collect())
            .unwrap_or_default();
        if self.own_pin.as_ref().is_some_and(|pin| pin.frontends) {
            services.extend(self.frontend_hosts());
        }
        let databases: BTreeSet<String> = services
            .iter()
            .flat_map(|service| self.service_databases(service))
            .collect();

        // Each of their Workers, by id and unit.
        let workers: Vec<(String, String)> = services
            .iter()
            .flat_map(|service| {
                self.workers_of(service).into_iter().map(move |w| {
                    (
                        ir::Worker::id(service, &w.name),
                        stub::worker_unit(service, &w.name),
                    )
                })
            })
            .collect();

        let mut service_waits = Vec::with_capacity(services.len());
        // Those with no main process, each up when its Workers are.
        let mut workers_only = Vec::new();
        for name in services {
            if !self.has_main_process(&name) {
                self.start_workers(&name, "readiness check").await;
                workers_only.push(name);
                continue;
            }
            let (tx, rx) = oneshot::channel();
            let failed = !self.ready.contains(&name) && !self.starting.contains_key(&name);
            match self.start_failures.get(&name).filter(|_| failed) {
                Some(err) => {
                    let _ = tx.send(Err(err.clone()));
                }
                None => {
                    self.ensure_service(name.clone(), StartCause::other("readiness check"), tx)
                        .await;
                }
            }
            service_waits.push((name, rx));
        }
        let mut database_waits = Vec::with_capacity(databases.len());
        for name in databases {
            let (tx, rx) = oneshot::channel();
            self.ensure_database(name.clone(), None, tx).await;
            database_waits.push((name, rx));
        }

        // Each Worker's start, as it was begun with its service: waited on,
        // never begun here, so one that failed is told as failed.
        let workers: Vec<(String, String, Option<watch::Receiver<_>>)> = workers
            .into_iter()
            .map(|(id, unit)| {
                let start = self.worker_starts.get(&unit).cloned();
                (id, unit, start)
            })
            .collect();

        // Every error names what failed, the run ending included.
        let manager = self.manager.clone();
        tokio::spawn(async move {
            let mut readiness = super::Readiness::default();
            for (name, rx) in service_waits {
                let outcome = match rx.await {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(ResolveError::Shutdown)) | Err(_) => {
                        Err(format!("service {name} did not start: the run ended"))
                    }
                    Ok(Err(err)) => Err(err.to_string()),
                };
                readiness.services.push((name, outcome));
            }
            for (name, rx) in database_waits {
                let outcome = match rx.await {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(DbResolveError::Shutdown)) | Err(_) => {
                        Err(format!("database {name} did not start: the run ended"))
                    }
                    Ok(Err(err)) => Err(err.to_string()),
                };
                readiness.databases.push((name, outcome));
            }
            // Started with their services: each is waited for, and one that
            // failed is told as failed, not started again.
            for (id, unit, start) in workers {
                let outcome = worker_ready(&manager, &id, &unit, start).await;
                readiness.workers.push((id, outcome));
            }
            for name in workers_only {
                let prefix = format!("{name}.");
                let up = readiness
                    .workers
                    .iter()
                    .filter(|(id, _)| id.starts_with(&prefix))
                    .all(|(_, outcome)| outcome.is_ok());
                let outcome = match up {
                    true => Ok(()),
                    false => Err(format!("service {name}: a worker failed to start")),
                };
                readiness.services.push((name, outcome));
            }
            let _ = reply.send(readiness);
        });
    }

    /// The databases service `name` uses, as last parsed.
    fn service_databases(&self, name: &str) -> Vec<String> {
        self.meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .and_then(|r| r.services.get(name))
            .and_then(|s| s.def.as_ref())
            .and_then(|def| def.resource_usage.as_ref())
            .map(|u| u.sql_databases.iter().map(|d| d.database.clone()).collect())
            .unwrap_or_default()
    }

    /// Records the outcome of on-demand startup `attempt`: marks the service
    /// ready on success and replies to every waiter with the shared result.
    /// The outcome of a start the service was stopped during is nobody's: its
    /// waiters were answered when it was stopped, and a start begun since is
    /// another.
    async fn service_ready(
        &mut self,
        name: String,
        attempt: u64,
        result: Result<Upstream, ResolveError>,
    ) {
        if self.starting.get(&name).map(|start| start.attempt) != Some(attempt) {
            return;
        }
        let (waiters, build, secrets) = self
            .starting
            .remove(&name)
            .map(|start| (start.waiters, start.build, Some(start.secrets)))
            .unwrap_or_default();
        let down = build
            .as_ref()
            .is_some_and(|build| self.went_down_early(build.instance));
        let result = result.and_then(|upstream| match down {
            true => Err(exited_as_it_started(&name)),
            false => Ok(upstream),
        });
        match result {
            Ok(upstream) => {
                self.start_failures.remove(&name);
                if let Some(build) = build {
                    self.builds.insert(name.clone(), build);
                }
                self.ready.insert(name.clone());
                self.ready_secrets.insert(
                    name.clone(),
                    secrets.unwrap_or_else(|| self.secrets.current()),
                );
                self.ready_databases
                    .insert(name.clone(), self.secrets.external_databases());
                // Up from now: the idle clock starts here, not at whatever the
                // proxy last saw of an earlier incarnation.
                touch(&self.activity, &name);
                self.out.status(format!("started service {name}")).await;
                // A frontend-hosting service is a web surface: announce the
                // origin the browser should open, like a file-declared
                // frontend's dev server.
                if let Some(url) = self.front_url(&name).filter(|_| self.hosts_frontend(&name)) {
                    self.out
                        .notice(format!("frontend {name} running at {url}"))
                        .await;
                }
                // Each waiter was held for the start.
                let upstream = Upstream {
                    started: true,
                    ..upstream
                };
                for waiter in waiters {
                    let _ = waiter.send(Ok(upstream.clone()));
                }
                // It is stale already if what it started from changed while it
                // came up: a secret's value, or whose values the app's are
                // when it was linked meanwhile. Asked to restart while it
                // started, it is restarted then, as asked again.
                let stale = self.refresh_stale().await.contains(&name);
                if self.restart_when_up.remove(&name)
                    && stale
                    && let Some(ctrl) = self.ctrl_self.upgrade()
                {
                    let restart = run_command::Cmd::Restart(RunRestart { unit: name });
                    tokio::spawn(async move {
                        let command = RunCommand { cmd: Some(restart) };
                        let _ = ctrl.send(Control::Command(command)).await;
                    });
                }
            }
            Err(err) => {
                self.restart_when_up.remove(&name);
                // No process is coming for the port kept for one.
                if let Some(build) = &build {
                    stub::release_port(&build.definition);
                }
                // Something else serves where it was to listen: its next
                // start is on a port of its own again.
                if matches!(err, ResolveError::AddressTaken { .. }) {
                    self.addrs.remove(&name);
                }
                // The service's last lines, a crash's included, come first.
                self.sync.wait().await;
                // Each `ResolveError` variant already names the service and the
                // cause, so emit it as-is rather than re-prefixing (which would
                // double up "service X failed to start").
                self.out.error(&err).await;
                if !matches!(err, ResolveError::Shutdown) {
                    self.start_failures.insert(name.clone(), err.clone());
                }
                for waiter in waiters {
                    let _ = waiter.send(Err(err.clone()));
                }
            }
        }
    }

    /// Handles a request to ensure a database is running, the SQL analogue of
    /// [`ensure_service`](Self::ensure_service). Replies immediately when the
    /// database is already up; otherwise registers the caller as a waiter and,
    /// for the first waiter, installs the infrastructure units and kicks off an
    /// off-task startup that provisions the database and reports back via
    /// [`Control::DatabaseReady`]. Several connections to a not-yet-ready database
    /// therefore share a single startup, and the loop stays free to serve others.
    async fn ensure_database(
        &mut self,
        name: String,
        user: Option<String>,
        reply: oneshot::Sender<Result<DatabaseBackend, DbResolveError>>,
    ) {
        // Reject databases the application does not declare.
        if !self.is_known_database(&name) {
            let _ = reply.send(Err(DbResolveError::UnknownDatabase(name)));
            return;
        }
        // Where the cluster has roles, a connection is a service's, as its
        // role: the proxy dials the database as it.
        if let Some(user) = user.filter(|_| self.manages_roles())
            && !self.is_service_role(&user)
        {
            tracing::warn!(database = %name, role = %user, "db proxy: refusing a connection as a role that is no service's");
            let _ = reply.send(Err(DbResolveError::UnknownRole(user)));
            return;
        }

        // Already up: reply right away with the cached backend.
        if let Some(backend) = self.db_backends.get(&name) {
            let _ = reply.send(Ok(backend.clone()));
            return;
        }

        // Failed a moment ago: the same again, without trying again.
        match self.db_failed.get(&name) {
            Some((at, err)) if at.elapsed() < FAILED_START_HOLD => {
                let _ = reply.send(Err(err.clone()));
                return;
            }
            Some(_) => {
                self.db_failed.remove(&name);
            }
            None => {}
        }

        // Join the in-flight startup, or begin one for the first waiter.
        let waiters = self.starting_dbs.entry(name.clone()).or_default();
        let first = waiters.is_empty();
        waiters.push(reply);
        if !first {
            return;
        }
        self.db_started
            .insert(name.clone(), std::time::Instant::now());
        self.show_database(RunDatabaseState {
            name: name.clone(),
            state: RunUnitState::Starting as i32,
            services: self.database_services(&name),
            detail: String::new(),
            duration_ms: 0,
            since_unix_ms: 0,
            ..Default::default()
        })
        .await;

        // Install the infrastructure units (cluster + databases) so the database
        // unit can be started — a quick reload_config round-trip on the loop —
        // before kicking off the (slower) provisioning off the loop.
        if let Err(err) = self.ensure_infra_installed().await {
            let detail = err.to_string();
            self.database_ready(
                name.clone(),
                Err(DbResolveError::StartFailed {
                    database: name,
                    detail,
                    migration: false,
                }),
            )
            .await;
            return;
        }
        // Its start applies the migrations its unit knows of.
        self.rebuild_database_unit(&name).await;

        let unit = database_unit_name(&name);
        let manager = self.manager.clone();
        let outputs = self.outputs.clone();
        let cancel = self.cancel.clone();
        let ctrl = self.ctrl_self.clone();
        let roles = self.manages_roles();
        tokio::spawn(async move {
            let result = start_database(manager, outputs, name.clone(), unit, roles, cancel).await;
            // If the run has ended the weak handle won't upgrade; the database
            // unit (if started) is then owned by the manager and stopped on
            // shutdown, which is fine.
            if let Some(ctrl) = ctrl.upgrade() {
                let _ = ctrl.send(Control::DatabaseReady(name, result)).await;
            }
        });
    }

    /// Records the outcome of an on-demand database startup: caches the backend
    /// on success and replies to every waiting connection with the shared result.
    async fn database_ready(
        &mut self,
        name: String,
        result: Result<DatabaseBackend, DbResolveError>,
    ) {
        let waiters = self.starting_dbs.remove(&name).unwrap_or_default();
        let duration_ms = self
            .db_started
            .remove(&name)
            .map(|began| began.elapsed().as_millis() as u64)
            .unwrap_or_default();
        // Taken out of the app while it started: it is not kept, and not
        // shown again.
        if !self.is_known_database(&name) {
            if result.is_ok() {
                let _ = self
                    .manager
                    .begin_stop(database_unit_name(&name).as_str())
                    .await;
            }
            for waiter in waiters {
                let _ = waiter.send(Err(DbResolveError::UnknownDatabase(name.clone())));
            }
            return;
        }
        let (state, detail) = match &result {
            Ok(_) => (RunUnitState::Active, "migrated".to_string()),
            Err(err) => (RunUnitState::Failed, err.to_string()),
        };
        self.show_database(RunDatabaseState {
            name: name.clone(),
            state: state as i32,
            services: self.database_services(&name),
            detail,
            duration_ms,
            since_unix_ms: 0,
            ..Default::default()
        })
        .await;
        match result {
            Ok(backend) => {
                // A start applies the migrations its unit was built with:
                // read what is left, should a reload have moved them while
                // it started. Only a database that is up is read, so record
                // it first.
                self.db_backends.insert(name.clone(), backend.clone());
                self.check_migrations(vec![name.clone()]);
                self.db_failed.remove(&name);
                self.out.status(format!("database {name} ready")).await;
                if self.db_failures.remove(&name).is_some() {
                    self.out.problem_resolved(&database_problem(&name)).await;
                }
                self.report_earlier_build().await;
                for waiter in waiters {
                    let _ = waiter.send(Ok(backend.clone()));
                }
            }
            Err(err) => {
                self.out.error(&err).await;
                if !matches!(err, DbResolveError::Shutdown) {
                    self.db_failed
                        .insert(name.clone(), (std::time::Instant::now(), err.clone()));
                }
                // A database that failed to start stays failed until it
                // starts: report it as a problem with the database, so that
                // what shows the database can say so.
                if let DbResolveError::StartFailed { migration, .. } = &err {
                    let attempts = self.db_failures.entry(name.clone()).or_default();
                    *attempts += 1;
                    let (kind, summary) = match migration {
                        true => (RunProblemKind::PostgresMigration, "migrations failed"),
                        false => (RunProblemKind::Startup, "failed to start"),
                    };
                    let problem = RunProblem {
                        id: database_problem(&name),
                        kind: kind as i32,
                        summary: summary.to_string(),
                        detail: err.to_string(),
                        attempts: *attempts,
                        resource: Some(resource_ref(RunResourceKind::PostgresDatabase, &name)),
                        ..Default::default()
                    };
                    self.out.problem(problem).await;
                }
                for waiter in waiters {
                    let _ = waiter.send(Err(err.clone()));
                }
            }
        }
    }

    /// Says, as a problem, when the app's cluster runs on an earlier build of
    /// Postgres than this version of Encore's (see
    /// `NativeDriver::earlier_build`), and that `encore postgres upgrade` moves it;
    /// and that it is resolved once it doesn't.
    async fn report_earlier_build(&mut self) {
        if self.infra.postgres().kind() != "native" {
            return;
        }
        let driver = crate::daemon::infra::postgres::NativeDriver::new();
        match driver.earlier_build(&self.cluster_id) {
            Some(earlier) => {
                let current = driver.version().unwrap_or_default();
                self.out
                    .problem(RunProblem {
                        id: EARLIER_POSTGRES_PROBLEM.to_string(),
                        kind: RunProblemKind::Startup as i32,
                        summary: format!(
                            "databases are running on an older Postgres version ({earlier})"
                        ),
                        detail: format!(
                            "The databases were created with Postgres {earlier}, whose data \
                             format is incompatible with Postgres {current} (used by this version \
                             of Encore), so they are running on {earlier}. Run `encore postgres \
                             upgrade` to upgrade them to {current}."
                        ),
                        ..Default::default()
                    })
                    .await;
            }
            None => self.out.problem_resolved(EARLIER_POSTGRES_PROBLEM).await,
        }
    }

    /// Forgets database `name`, which the app no longer declares: what the
    /// run kept of it goes, its problem with it, and its unit is stopped — so
    /// that declared again, it is started, and migrated, as a new one is.
    async fn forget_database(&mut self, name: &str) {
        if self.db_backends.remove(name).is_some() {
            // Stopping a database unit is only bookkeeping: it owns no
            // process.
            let _ = self
                .manager
                .begin_stop(database_unit_name(name).as_str())
                .await;
        }
        self.db_failed.remove(name);
        self.db_pending.remove(name);
        self.db_shown.remove(name);
        self.db_checking.remove(name);
        if self.db_failures.remove(name).is_some() {
            self.out.problem_resolved(&database_problem(name)).await;
        }
        self.out.database_removed(name.to_string()).await;
    }

    /// Reports database `state`, with the migrations it has pending when it
    /// is up: one that is not up has none, since its start applies them.
    async fn show_database(&mut self, mut state: RunDatabaseState) {
        if state.state == RunUnitState::Active as i32 {
            state.pending_migrations = self
                .db_pending
                .get(&state.name)
                .cloned()
                .unwrap_or_default();
        } else {
            self.db_pending.remove(&state.name);
        }
        self.db_shown.insert(state.name.clone(), state.clone());
        self.out.database_state(state).await;
    }

    /// Applies database `name`'s pending migrations: one that is up is
    /// started again, which applies them, and one that isn't is started.
    /// Either way the start is reported as any is, and a failure is a problem
    /// with the database.
    async fn migrate_database(
        &mut self,
        name: String,
        reply: oneshot::Sender<Result<DatabaseBackend, DbResolveError>>,
    ) {
        // Which migrations there are, and where, is the source's as it is
        // now: parse what changed while nobody was attached.
        self.catch_up().await;
        if !self.is_known_database(&name) {
            let _ = reply.send(Err(DbResolveError::UnknownDatabase(name)));
            return;
        }
        // A start already under way applies them; join it.
        if !self.starting_dbs.contains_key(&name) {
            let unit = database_unit_name(&name);
            if self.db_backends.remove(&name).is_some() {
                // Stopping a database unit is only bookkeeping: it owns no
                // process, and connections made through it carry on.
                let _ = self.manager.begin_stop(unit.as_str()).await;
            }
        }
        // Asked for by name: a start that failed a moment ago is no answer.
        self.db_failed.remove(&name);
        self.ensure_database(name, None, reply).await;
    }

    /// Builds database `name`'s installed unit again when the app's metadata
    /// has its migrations in another directory than the unit was built with,
    /// as when a database that had none has one now. For a database that is
    /// not up: the unit's start is what applies them.
    async fn rebuild_database_unit(&mut self, name: &str) {
        let Some(meta) = &self.meta else {
            return;
        };
        let unit = UnitName::from(database_unit_name(name).as_str());
        if !self.units.contains_key(&unit) {
            return;
        }
        let dir = crate::daemon::infra::postgres::setup::migrations_for(meta, name);
        if self.db_migrations_dirs.get(name) == Some(&dir) {
            return;
        }
        let rebuilt = resources::build_database_unit(
            name,
            self.cluster_id.clone(),
            dir.clone(),
            self.data.fresh_databases,
            self.infra.clone(),
            self.outputs.clone(),
        );
        self.units.insert(unit, rebuilt);
        self.db_migrations_dirs.insert(name.to_string(), dir);
        if let Err(err) = self.manager.reload_config(self.units.clone()).await {
            self.out
                .error(format!("database {name}: reinstall its unit: {err}"))
                .await;
        }
    }

    /// Reads again, off the run's task, which migrations each of `names` that
    /// is up has pending. Each read is numbered, so that one finishing after
    /// a later read of the same database is passed over.
    fn check_migrations(&mut self, names: Vec<String>) {
        let Some(meta) = &self.meta else {
            return;
        };
        let names: Vec<String> = names
            .into_iter()
            .filter(|name| self.db_backends.contains_key(name))
            .collect();
        let checks = super::migrations::checks(meta, &self.outputs, &names);
        if checks.is_empty() {
            return;
        }
        self.db_check_seq += 1;
        let check = self.db_check_seq;
        for c in &checks {
            self.db_checking.insert(c.name.clone(), check);
        }
        let ctrl = self.ctrl_self.clone();
        tokio::spawn(async move {
            let checked = super::migrations::read(checks).await;
            if let Some(ctrl) = ctrl.upgrade() {
                let _ = ctrl.send(Control::MigrationsChecked(check, checked)).await;
            }
        });
    }

    /// Takes in which migrations databases have pending, as read by `check`,
    /// reporting each database whose pending migrations changed. One that
    /// has stopped since is passed over: it has none. So is one that a later
    /// read has been started of: this read may be of migrations since moved.
    async fn migrations_checked(&mut self, check: u64, checked: Vec<(String, Vec<RunMigration>)>) {
        for (name, pending) in checked {
            if !self.db_backends.contains_key(&name) {
                continue;
            }
            if self
                .db_checking
                .get(&name)
                .is_some_and(|&latest| latest > check)
            {
                continue;
            }
            let known = self
                .db_pending
                .get(&name)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if known == pending.as_slice() {
                continue;
            }
            if pending.is_empty() {
                self.db_pending.remove(&name);
            } else {
                self.db_pending.insert(name.clone(), pending);
            }
            if let Some(shown) = self.db_shown.get(&name).cloned() {
                self.show_database(shown).await;
            }
        }
    }

    /// The run's Postgres cluster was stopped for being idle: nothing had a
    /// connection to it. Forgets how each database is reached, so that the
    /// next connection starts the cluster again on its way — the same start
    /// that brought it up the first time.
    async fn cluster_stopped(&mut self) {
        let mut names: Vec<String> = self.db_backends.keys().cloned().collect();
        if names.is_empty() && !self.infra_installed {
            return;
        }
        names.sort();
        self.db_backends.clear();
        // Their units go back to not started, so that starting them runs
        // again: the cluster's makes sure the cluster is up, each database's
        // that it is there and migrated. Stopping one is only bookkeeping —
        // none of them owns a process.
        for name in &names {
            let _ = self
                .manager
                .begin_stop(database_unit_name(name).as_str())
                .await;
        }
        let _ = self.manager.begin_stop(resources::SQL_CLUSTER_UNIT).await;
        for name in names {
            let services = self.database_services(&name);
            self.show_database(RunDatabaseState {
                name,
                state: RunUnitState::Inactive as i32,
                services,
                detail: String::new(),
                duration_ms: 0,
                since_unix_ms: 0,
                ..Default::default()
            })
            .await;
        }
        self.out.status("stopped postgres: idle").await;
    }

    /// Whether the named service is declared in the parsed metadata.
    fn is_known_service(&self, name: &str) -> bool {
        self.meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .is_some_and(|r| r.services.contains_key(name))
    }

    /// Whether the run's cluster has the role hierarchy, each service
    /// connecting as its own role (see [`crate::daemon::infra::postgres::roles`]).
    fn manages_roles(&self) -> bool {
        pg_roles::manages_roles(self.infra.postgres().meta())
    }

    /// Whether `role` is the role one of the app's services connects as.
    fn is_service_role(&self, role: &str) -> bool {
        self.meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .is_some_and(|r| r.services.keys().any(|s| pg_roles::service_role(s) == role))
    }

    /// The role the service `name` connects to its databases as: its own,
    /// or the superuser where the cluster has no roles.
    fn service_sql_user(&self, name: &str) -> String {
        match self.manages_roles() {
            true => pg_roles::service_role(name),
            false => crate::daemon::infra::postgres::DEFAULT_SUPERUSER_USERNAME.to_string(),
        }
    }

    /// Tells the database units which services use which databases, as the
    /// latest parse says, by the run's claim on its cluster's roles, for them
    /// to grant as they start. When that changed and databases are up,
    /// grants it now: a service rebuilt for the change connects again soon,
    /// and should find what it now uses granted. What is granted is what
    /// every claim on the cluster needs, an `encore exec`'s too (see
    /// [`claims`](crate::daemon::infra::postgres::claims)).
    async fn publish_sql_access(&mut self) {
        let Some(meta) = self.meta.as_ref() else {
            return;
        };
        let access = pg_roles::AppAccess::from_meta(meta);
        let (claim, changed, cluster) = {
            let mut out = self.outputs.lock().unwrap();
            let (claim, changed) = match &out.sql_access {
                Some(claim) => (claim.clone(), claim.set(access)),
                None => {
                    let claim = crate::daemon::infra::postgres::claims::AccessClaims::global()
                        .claim(&self.cluster_id, access);
                    (Arc::new(claim), true)
                }
            };
            out.sql_access = Some(claim.clone());
            (claim, changed, out.sql_cluster.clone())
        };
        let Some(cluster) = cluster.filter(|_| changed && self.manages_roles()) else {
            return;
        };
        if self.db_backends.is_empty() && self.starting_dbs.is_empty() {
            // No database is up: each grants as it starts.
            return;
        }
        let setup = crate::daemon::infra::postgres::DatabaseSetup {
            host: &cluster.host,
            superuser_username: &cluster.superuser_username,
            superuser_password: &cluster.superuser_password,
            root_database: &cluster.root_database,
            tls: cluster.tls,
            cloud_name: "",
            migrations: None,
            roles: None,
        };
        let grant = async {
            let grant = claim.union().await;
            self.infra.grant_services(&setup, &grant.access).await
        };
        match tokio::time::timeout(std::time::Duration::from_secs(10), grant).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                self.out
                    .error(format!("grant the services' database roles: {err}"))
                    .await
            }
            Err(_) => {
                self.out
                    .error("grant the services' database roles: timed out")
                    .await
            }
        }
    }

    /// Whether the named database is declared in the parsed metadata.
    fn is_known_database(&self, name: &str) -> bool {
        self.meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .is_some_and(|r| r.sql_databases.contains_key(name))
    }

    /// How the named service is launched, resolved from its native `run`
    /// strategy config (never the meta proto, which no longer carries it).
    ///
    /// [`Launch::Stub`](super::strategy::Launch::Stub) if the service is unknown
    /// or its config resolves to no command (a TypeScript or Python service
    /// without an explicit `run`), in which case the serve-stub stands in.
    ///
    /// A compiled binary is named after `instance`, the instance it is built
    /// for, so a rebuild lands beside the binary that is running rather than
    /// on it.
    fn service_launch(&self, name: &str, instance: InstanceId) -> super::strategy::Launch {
        self.services
            .iter()
            .find(|s| s.name == name)
            .map(|s| {
                let bin_dir = self.service_bin_dir(name);
                let mut cx = super::strategy::LaunchContext::new(std::path::Path::new(&s.root_dir));
                if let Some(dir) = bin_dir.as_deref() {
                    cx = cx.with_bin_dir(dir, instance.0);
                }
                if let Some(env) = self.launch_envs.get(name)
                    && let Some(entry) = &env.ts_entry
                {
                    cx = cx.with_ts_entry(entry);
                }
                cx = cx
                    .with_gateway(s.hosted_gateway().is_some())
                    .with_go_mod(self.go_mod_flag(name, &s.run, &s.root_dir))
                    .with_go_ldflags(self.go_ldflags(name, &s.run))
                    .with_args(&s.args);
                super::strategy::run_strategy(&s.run).launch(&cx)
            })
            .unwrap_or(super::strategy::Launch::Stub)
    }

    /// The `-mod` flag a process of service `service`, launched by `run` in
    /// `dir`, is built with in the environment it starts in, if it is a Go
    /// program and gets one (see [`go_mod_flag`](crate::daemon::build::go_mod_flag)).
    fn go_mod_flag(&self, service: &str, run: &ir::RunConfig, dir: &str) -> Option<&'static str> {
        if !matches!(run, ir::RunConfig::Go(_)) {
            return None;
        }
        let env = self.unit_env(Some(service));
        crate::daemon::build::go_mod_flag(std::path::Path::new(dir), |key| match &env {
            Some(env) => env.get(key).map(std::ffi::OsString::from),
            None => std::env::var_os(key),
        })
    }

    /// The `-ldflags` a process of service `service`, launched by `run`, links
    /// its binary with in the environment it builds in, if it is a Go program
    /// and gets any (see [`go_dev_ldflags`](super::strategy::go_dev_ldflags)).
    fn go_ldflags(&self, service: &str, run: &ir::RunConfig) -> Option<&'static str> {
        if !matches!(run, ir::RunConfig::Go(_)) {
            return None;
        }
        let env = self.unit_env(Some(service));
        super::strategy::go_dev_ldflags(|key| match &env {
            Some(env) => env.get(key).map(std::ffi::OsString::from),
            None => std::env::var_os(key),
        })
    }

    /// The directory service `name`'s compiled binary is built into, created if
    /// needed: in the run's own (see [`bins::BinRoot`]). `None` if it can't be
    /// had, in which case the service compiles and runs in one command.
    fn service_bin_dir(&self, name: &str) -> Option<PathBuf> {
        let dir = self.binaries.as_ref()?.path().join(name);
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir)
    }

    /// The binary instance `instance` of service `name` is built into and run
    /// from, if `launch`, its launch, compiles one.
    fn service_binary(
        &self,
        name: &str,
        instance: InstanceId,
        launch: &super::strategy::Launch,
    ) -> Option<PathBuf> {
        let dir = self.service_bin_dir(name)?;
        super::strategy::LaunchContext::new(&dir)
            .with_bin_dir(&dir, instance.0)
            .own_binary(launch)
    }

    /// Removes the binaries runs before left: an instance's is removed when
    /// it is down, but one whose going down was never told, or a run that
    /// ended without stopping its services, leaves its own.
    fn clear_binaries(&self) {
        if let Some(binaries) = &self.binaries {
            binaries.clear_others();
        }
    }

    /// The named service's root directory, resolved from its `ServiceDef.root_dir`
    /// `PathRef` against the repo's interned path table. `None` if unknown. This
    /// is the working directory the service's `run` command is relative to.
    fn service_root_dir(&self, name: &str) -> Option<PathBuf> {
        let meta = self.meta.as_ref()?;
        let def = meta
            .data
            .resources
            .as_ref()?
            .services
            .get(name)?
            .def
            .as_ref()?;
        let index = meta.repo.source_index.as_ref()?;
        encore_parser::source_index::resolve(index, def.root_dir.as_ref()?)
    }
}

/// What every client is told when a reset changes whether the run redacts
/// Sensitive Values: `redact`, from here on.
fn redaction_changed(redact: bool) -> &'static str {
    match redact {
        true => "Sensitive Values are now redacted, matching deployed environments",
        false => "Sensitive Values are now recorded as sent",
    }
}

/// A body edit often leaves both inputs to `from_meta` unchanged. Keep
/// the run's routes and compiled matchers in that case. The source index
/// locates declarations but is not read when deriving routes.
fn changed_routes(
    previous: Option<&AppProto>,
    meta: &AppProto,
) -> Option<encore_parser::routes::MetaRoutes> {
    if previous
        .is_some_and(|prev| prev.data == meta.data && prev.repo.type_set == meta.repo.type_set)
    {
        return None;
    }
    Some(meta_routes(meta))
}

/// The routes `meta` describes: each gateway's table, and each service's
/// declared routes from its API specs.
fn meta_routes(meta: &AppProto) -> encore_parser::routes::MetaRoutes {
    encore_parser::routes::from_meta(&meta.data, meta.repo.type_set.as_ref())
}

/// Of `components`, by name, those service `service` is given: the ones its
/// code names, `named`, and the one it hosts, which is named after it (a
/// gateway its program serves, a frontend its server is). Nothing else: not
/// the default gateway, which would change every service's config with the
/// default, nor a frontend or gateway beside it, whose coming and going would
/// leave every service stale (gateway ADR 0005).
fn given_to<T>(
    service: &str,
    named: &BTreeSet<String>,
    components: BTreeMap<String, T>,
) -> BTreeMap<String, T> {
    components
        .into_iter()
        .filter(|(name, _)| name == service || named.contains(name))
        .collect()
}

/// The secrets service `service` reads, each with the service whose own it is
/// (`None` for the app's): a value is looked up where the SDK looks it up. A
/// service reads the secrets it declares for itself, the app-wide ones, and
/// the shared ones its code uses.
fn secrets_used_by(meta: &encore_parser::AppProto, service: &str) -> Vec<(String, Option<String>)> {
    use encore_lib::metapb::secret::Scope;
    let Some(resources) = meta.data.resources.as_ref() else {
        return Vec::new();
    };
    let used: HashSet<&str> = resources
        .services
        .get(service)
        .and_then(|svc| svc.def.as_ref())
        .and_then(|def| def.resource_usage.as_ref())
        .map(|usage| usage.secrets.iter().map(|s| s.secret.as_str()).collect())
        .unwrap_or_default();
    resources
        .secrets
        .values()
        .filter_map(|secret| match &secret.scope {
            Some(Scope::Local(own)) => {
                (own.service == service).then(|| (secret.name.clone(), Some(own.service.clone())))
            }
            Some(Scope::Global(_)) => Some((secret.name.clone(), None)),
            Some(Scope::Shared(_)) | None => used
                .contains(secret.name.as_str())
                .then(|| (secret.name.clone(), None)),
        })
        .collect()
}

/// The value of the secret `name` in `secrets`: service `own`'s, or the
/// app's.
fn secret_value<'a>(
    secrets: &'a encore_lib::secrets_user::UserSecrets,
    name: &str,
    own: Option<&str>,
) -> Option<&'a String> {
    match own {
        Some(service) => secrets.services.get(service)?.get(name),
        None => secrets.shared.get(name),
    }
}

/// Why topic `name` can't be used, when `bindings` remap it to a name NSQ
/// doesn't take: the runtime config leaves it out.
pub(crate) fn invalid_remapped_topic(bindings: &ResourceBindings, name: &str) -> Option<String> {
    let remapped = bindings.pubsub_topic(name)?;
    let why = remapped.name_error()?;
    Some(format!(
        "topic {name:?} is remapped by {}, but {why}",
        remapped.by
    ))
}

/// The app's ordered topics that `bindings` put on an NSQ Encore doesn't
/// run, sorted, each with a line saying their messages aren't delivered in
/// order there: an nsqd knows nothing of ordering keys.
fn unordered_remapped_topics(
    meta: &AppProto,
    bindings: &ResourceBindings,
) -> Vec<(String, String)> {
    let Some(resources) = meta.data.resources.as_ref() else {
        return Vec::new();
    };
    let mut topics: Vec<_> = resources
        .pubsub_topics
        .values()
        .filter(|t| t.ordered)
        .collect();
    topics.sort_by(|a, b| a.name.cmp(&b.name));
    topics
        .into_iter()
        .filter_map(|t| {
            let remapped = bindings.pubsub_topic(&t.name)?;
            let why = format!(
                "topic {:?} is ordered, but {} remaps it to {}, which doesn't deliver \
                 messages in order: its subscribers may handle messages with the same \
                 ordering key at once, or out of order",
                t.name,
                remapped.by,
                remapped.uri(&t.name)
            );
            Some((t.name.clone(), why))
        })
        .collect()
}

/// Why the app's topics that `bindings` remap to a name NSQ doesn't take
/// can't be used, one line each; `None` when every name is one it takes.
fn invalid_remapped_topics(meta: &AppProto, bindings: &ResourceBindings) -> Option<String> {
    let resources = meta.data.resources.as_ref()?;
    let mut names: Vec<&String> = resources.pubsub_topics.keys().collect();
    names.sort();
    let problems: Vec<String> = names
        .into_iter()
        .filter_map(|name| invalid_remapped_topic(bindings, name))
        .collect();
    (!problems.is_empty()).then(|| problems.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The copyable URIs a run gives of its SQL cluster and databases connect
    /// as the daemon does: with TLS to an external cluster that requires it.
    #[test]
    fn a_runs_database_uris_require_tls_where_the_cluster_does() {
        let uris = |host: &str, tls: bool| {
            let outputs = SharedOutputs::default();
            {
                let mut out = outputs.lock().unwrap();
                out.sql_cluster = Some(super::super::resources::SqlClusterOutput {
                    host: host.to_string(),
                    superuser_username: "postgres".to_string(),
                    superuser_password: "pw".to_string(),
                    root_database: "postgres".to_string(),
                    tls,
                });
                out.sql_databases.insert(
                    "users".to_string(),
                    crate::daemon::run::runtime_config::SqlDatabaseConn {
                        encore_name: "users".to_string(),
                        cloud_name: "users_app".to_string(),
                        username: "postgres".to_string(),
                        password: "pw".to_string(),
                    },
                );
            }
            let state = rich_infra_state(RunInfraKind::Sql, &outputs);
            (state.uri.unwrap(), state.children[0].uri.clone().unwrap())
        };
        assert_eq!(
            uris("db.example.com:5432", true),
            (
                "postgresql://postgres@db.example.com:5432/postgres?sslmode=require".to_string(),
                "postgresql://postgres@db.example.com:5432/users_app?sslmode=require".to_string(),
            )
        );
        assert!(
            uris("127.0.0.1:5432", false)
                .0
                .ends_with("?sslmode=disable")
        );
    }

    /// A gateway's local CORS policy: any origin without credentials, and with
    /// them, only the run's own origins unless the gateway lists more; private
    /// network access only if `local` turns it on.
    #[test]
    fn a_local_gateway_allows_credentials_from_the_runs_own_origins() {
        let loopback = std::net::IpAddr::from([127, 0, 0, 1]);
        let none = BTreeMap::new();
        let with = |cors: &encore_lib::runtimepb::gateway::Cors| match &cors
            .allowed_origins_with_credentials
        {
            Some(
                encore_lib::runtimepb::gateway::cors::AllowedOriginsWithCredentials::AllowedOrigins(
                    list,
                ),
            ) => Some(list.allowed_origins.clone()),
            _ => None,
        };
        let gateway = |cors: &str| ir::Gateway {
            name: "api".into(),
            cors: Some(serde_json::from_str(cors).unwrap()),
            paths: None,
            csrf: None,
            root_dir: String::new(),
            host: ir::GatewayHost::Stock,
            expose: Vec::new(),
            frontends: Vec::new(),
            tags: Default::default(),
            domain: None,
        };
        // One the `web` frontend lists in its `gateways`.
        let listed_by_web = |cors: &str| ir::Gateway {
            frontends: vec!["web".into()],
            ..gateway(cors)
        };

        let default = gateway_cors(None, loopback, None, &none);
        assert_eq!(
            default
                .allowed_origins_without_credentials
                .clone()
                .unwrap()
                .allowed_origins,
            ["*"]
        );
        let origins = with(&default).unwrap();
        assert!(
            origins.contains(&"http://localhost:*".to_string()),
            "{origins:?}"
        );
        assert!(
            origins.contains(&"http://[::1]:*".to_string()),
            "{origins:?}"
        );
        assert!(!origins.iter().any(|o| o == "*"), "{origins:?}");
        assert!(!default.allow_private_network_access);
        assert_eq!(default.extra_allowed_headers, ["*"]);
        assert_eq!(default.extra_exposed_headers, ["*"]);

        // The interface the run listens on, when it names one.
        let lan = with(&gateway_cors(
            None,
            std::net::IpAddr::from([192, 168, 1, 7]),
            None,
            &none,
        ))
        .unwrap();
        assert!(lan.contains(&"http://192.168.1.7:*".to_string()), "{lan:?}");

        // Declared: its own, and the run's besides; `local` in place of either.
        let declared = gateway(
            r#"{ "allow_origins_with_credentials": ["https://app.example.com"],
                 "local": { "allow_origins_without_credentials": ["http://myapp.test"],
                            "allow_private_network_access": true } }"#,
        );
        let cors = gateway_cors(Some(&declared), loopback, None, &none);
        let origins = with(&cors).unwrap();
        assert!(origins.contains(&"https://app.example.com".to_string()));
        assert!(origins.contains(&"http://127.0.0.1:*".to_string()));
        assert_eq!(
            cors.allowed_origins_without_credentials
                .clone()
                .unwrap()
                .allowed_origins,
            ["http://myapp.test"]
        );
        assert!(cors.allow_private_network_access);

        // The headers of the endpoints exposed on it, as the metadata has them.
        let computed = encore_lib::metapb::GatewayCors {
            static_allowed_headers: vec!["x-api-key".into(), "x-tenant".into()],
            static_exposed_headers: vec!["x-rate-limit".into()],
            ..Default::default()
        };
        let declared = gateway(r#"{ "allow_headers": ["X-Tenant"] }"#);
        let cors = gateway_cors(Some(&declared), loopback, Some(&computed), &none);
        assert_eq!(cors.extra_allowed_headers, ["X-Tenant", "x-api-key"]);
        assert_eq!(cors.extra_exposed_headers, ["x-rate-limit"]);

        // The frontends listing it, exactly, at their origins here: by name on
        // the app port, port and all, and at its fallback.
        let urls: BTreeMap<String, Vec<String>> = [
            (
                "web".to_string(),
                vec![
                    "http://web.localhost:51000".to_string(),
                    "http://localhost:4100".to_string(),
                ],
            ),
            (
                "admin".to_string(),
                vec![
                    "http://admin.localhost:51000".to_string(),
                    "http://localhost:4200".to_string(),
                ],
            ),
        ]
        .into();
        let allowing = listed_by_web("{}");
        let origins = with(&gateway_cors(Some(&allowing), loopback, None, &urls)).unwrap();
        assert_eq!(
            origins[..2],
            ["http://web.localhost:51000", "http://localhost:4100"],
            "{origins:?}"
        );
        assert!(!origins.iter().any(|o| o.contains("admin")), "{origins:?}");
        assert!(
            !origins.iter().any(|o| o.contains(".localhost:*")),
            "{origins:?}"
        );
        // With `local`'s origins in place of its own, still.
        let local = listed_by_web(
            r#"{ "local": { "allow_origins_with_credentials": ["http://myapp.test"] } }"#,
        );
        let origins = with(&gateway_cors(Some(&local), loopback, None, &urls)).unwrap();
        assert_eq!(
            origins[..3],
            [
                "http://myapp.test",
                "http://web.localhost:51000",
                "http://localhost:4100"
            ]
        );

        // Off is off, locally too, whichever frontends list it.
        let off = listed_by_web("false");
        assert_eq!(
            gateway_cors(Some(&off), loopback, None, &urls),
            encore_lib::runtimepb::gateway::Cors {
                disabled: true,
                ..Default::default()
            }
        );
    }
    use crate::daemon::infra::postgres::ExternalDriver;
    use crate::daemon::infra::postgres::setup::NoopProvisioner;
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A readier that counts how often it is asked to make a service ready and
    /// binds a real (but idle) port so the returned upstream is connectable. It
    /// bypasses the manager, so no real process is spawned. It also records the
    /// (allocated) address it was asked to ready, so tests can assert that a
    /// restart is handed a fresh port.
    struct FakeReadier {
        count: AtomicUsize,
        listeners: Mutex<Vec<TcpListener>>,
        requested: Mutex<Vec<SocketAddr>>,
        /// The units asked for, in order.
        units: Mutex<Vec<String>>,
        /// The instances of them asked for, in order.
        instances: Mutex<Vec<InstanceId>>,
        /// Starts after this many fail, as a build that no longer compiles would.
        fail_after: Option<usize>,
        /// This start (counted from 0) fails, but only once it has taken as
        /// long as one that works.
        fail_slowly: Option<usize>,
        /// This service never starts, as one whose build is broken would.
        broken: Option<&'static str>,
    }

    impl FakeReadier {
        fn new() -> Self {
            Self {
                count: AtomicUsize::new(0),
                listeners: Mutex::new(Vec::new()),
                requested: Mutex::new(Vec::new()),
                units: Mutex::new(Vec::new()),
                instances: Mutex::new(Vec::new()),
                fail_after: None,
                fail_slowly: None,
                broken: None,
            }
        }

        fn failing_after(starts: usize) -> Self {
            Self {
                fail_after: Some(starts),
                ..Self::new()
            }
        }
    }

    /// Asserts that no instance was asked for twice.
    fn assert_distinct(instances: &[InstanceId]) {
        let unique: std::collections::BTreeSet<_> = instances.iter().collect();
        assert_eq!(unique.len(), instances.len(), "{instances:?}");
    }

    #[async_trait]
    impl ServiceReadier for FakeReadier {
        async fn ready(
            &self,
            service: String,
            instance: InstanceId,
            addr: SocketAddr,
            _cause: String,
            _manager: Manager,
            _cancel: CancellationToken,
        ) -> Result<Upstream, ResolveError> {
            let started = self.count.fetch_add(1, Ordering::SeqCst);
            self.requested.lock().unwrap().push(addr);
            self.units.lock().unwrap().push(service.clone());
            self.instances.lock().unwrap().push(instance);
            if self.fail_after.is_some_and(|n| started >= n) || self.broken == Some(&service) {
                return Err(ResolveError::StartFailed {
                    service,
                    detail: "it does not compile".to_string(),
                });
            }

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            self.listeners.lock().unwrap().push(listener);

            // Simulate a slow start so concurrent requests queue up as waiters on
            // the single in-flight startup.
            tokio::time::sleep(Duration::from_millis(100)).await;

            if self.fail_slowly == Some(started) {
                return Err(ResolveError::StartFailed {
                    service,
                    detail: "it was stopped".to_string(),
                });
            }
            Ok(localhost_upstream(addr))
        }
    }

    /// A readier whose service prints a line and exits at once.
    struct CrashingReadier;

    #[async_trait]
    impl ServiceReadier for CrashingReadier {
        async fn ready(
            &self,
            service: String,
            _instance: InstanceId,
            _addr: SocketAddr,
            _cause: String,
            manager: Manager,
            _cancel: CancellationToken,
        ) -> Result<Upstream, ResolveError> {
            let unit = encore_procmgr::Unit::new(
                service.as_str(),
                encore_procmgr::CommandSpec::new("sh", ["-c", "echo last words; exit 1"]),
            );
            manager
                .reload_config(BTreeMap::from([(UnitName::from(service.as_str()), unit)]))
                .await
                .unwrap();
            manager.start(service.as_str()).await.unwrap();
            loop {
                let status = manager.status().await.unwrap();
                if status.units.iter().any(|u| u.last_exit.is_some()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(ResolveError::StartFailed {
                service,
                detail: "exited".into(),
            })
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_crashed_service_shows_its_last_lines_before_its_failure() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let (mut out_rx, ctrl) =
            spawn_with_meta(infra, Arc::new(CrashingReadier), meta_with_service("users"));
        assert!(ensure(&ctrl, "users").await.is_err());
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Stop(tx)).await.unwrap();
        rx.await.unwrap();

        let mut seen = Vec::new();
        while let Some(item) = out_rx.recv().await {
            match item.unwrap().msg {
                Some(run_message::Msg::Output(o)) => {
                    let text = String::from_utf8_lossy(&o.stdout);
                    if text.contains("last words") {
                        seen.push("line");
                    } else if text.contains("failed to start") {
                        seen.push("failure");
                    }
                }
                Some(run_message::Msg::ServiceState(s))
                    if s.state == RunUnitState::Failed as i32 =>
                {
                    seen.push("failed");
                }
                _ => {}
            }
        }
        assert_eq!(seen.first(), Some(&"line"), "{seen:?}");
    }

    /// What the run keeps up itself is reported up once it is, a service that
    /// fails to start with why, and one that failed is not started again
    /// for being asked about.
    #[tokio::test]
    async fn readiness_waits_for_the_service_set_and_names_what_failed() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier {
            broken: Some("billing"),
            ..FakeReadier::new()
        });
        let mut meta = meta_with_service("users");
        meta.data.resources.as_mut().unwrap().services.insert(
            "billing".to_string(),
            encore_lib::metapb::Service {
                name: "billing".to_string(),
                ..Default::default()
            },
        );
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: PathBuf::new(),
            readier: readier.clone(),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: Some(meta),
            parse: None,
            service_set: Some(svcset::parse("all()", &HashMap::new()).unwrap()),
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(super::super::ports::NoopFrontendPorts),
            env: None,
            frontends: false,
            idle: None,
            fronts_after: 0,
        });
        tokio::spawn(async move { while out_rx.recv().await.is_some() {} });

        let ready = || async {
            let (tx, rx) = oneshot::channel();
            ctrl.send(Control::Ready(tx)).await.unwrap();
            rx.await.unwrap()
        };
        let readiness = ready().await;
        assert_eq!(
            readiness.services,
            vec![
                (
                    "billing".to_string(),
                    Err("service billing failed to start: it does not compile".to_string())
                ),
                ("users".to_string(), Ok(())),
            ]
        );
        assert!(readiness.databases.is_empty());
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);

        // Asked again, the failure is the answer: nothing starts again.
        assert_eq!(ready().await, readiness);
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);

        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Stop(tx)).await.unwrap();
        rx.await.unwrap();
    }

    /// A run that keeps the frontends up waits for the services hosting one,
    /// though its service set leaves them out.
    #[tokio::test]
    async fn readiness_waits_for_the_services_hosting_a_frontend() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier {
            broken: Some("web"),
            ..FakeReadier::new()
        });
        let mut meta = meta_with_service("users");
        let resources = meta.data.resources.as_mut().unwrap();
        resources.services.insert(
            "web".to_string(),
            encore_lib::metapb::Service {
                name: "web".to_string(),
                ..Default::default()
            },
        );
        resources.frontends.insert(
            "site".to_string(),
            encore_lib::metapb::Frontend {
                name: "site".to_string(),
                host: Some(encore_lib::metapb::frontend::Host::Service(
                    "web".to_string(),
                )),
                ..Default::default()
            },
        );
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: PathBuf::new(),
            readier: readier.clone(),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: Some(meta),
            parse: None,
            service_set: Some(svcset::parse("users", &HashMap::new()).unwrap()),
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(super::super::ports::NoopFrontendPorts),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });
        tokio::spawn(async move { while out_rx.recv().await.is_some() {} });

        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Ready(tx)).await.unwrap();
        let readiness = rx.await.unwrap();
        assert_eq!(
            readiness.services,
            vec![
                ("users".to_string(), Ok(())),
                (
                    "web".to_string(),
                    Err("service web failed to start: it does not compile".to_string())
                ),
            ]
        );

        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Stop(tx)).await.unwrap();
        rx.await.unwrap();
    }

    async fn ensure(ctrl: &mpsc::Sender<Control>, name: &str) -> Result<Upstream, ResolveError> {
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::EnsureService(
            name.to_string(),
            StartCause::other("test"),
            tx,
        ))
        .await
        .unwrap();
        rx.await.unwrap()
    }

    /// Builds metadata declaring a single service so on-demand startup has a
    /// known service to launch. (The milestone-1 parser doesn't yet discover
    /// services, so tests seed them directly.)
    fn meta_with_service(name: &str) -> AppProto {
        use encore_lib::metapb::Service;
        let mut services = BTreeMap::new();
        services.insert(
            name.to_string(),
            Service {
                name: name.to_string(),
                ..Default::default()
            },
        );
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    services,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn concurrent_ensure_dedupes_startup() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier::new());
        // Seed metadata so the service "users" is known without parsing.
        let (_out_rx, ctrl) = spawn_with_meta(infra, readier.clone(), meta_with_service("users"));

        // Fire several concurrent ensure requests for the same service before
        // the (slow) startup completes.
        let mut pending = Vec::new();
        for _ in 0..5 {
            let (tx, rx) = oneshot::channel();
            ctrl.send(Control::EnsureService(
                "users".to_string(),
                StartCause::other("test"),
                tx,
            ))
            .await
            .unwrap();
            pending.push(rx);
        }

        let mut addrs = Vec::new();
        for rx in pending {
            let upstream = rx.await.unwrap().expect("resolve succeeds");
            // Each was held for the start.
            assert!(upstream.started);
            addrs.push(upstream.addr);
        }
        // Up already: not held.
        assert!(!ensure(&ctrl, "users").await.unwrap().started);

        // The service was started exactly once and every caller got the same
        // upstream.
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);
        assert!(
            addrs.windows(2).all(|w| w[0] == w[1]),
            "addresses differ: {addrs:?}"
        );

        // An unknown service is rejected without launching anything.
        assert!(matches!(
            ensure(&ctrl, "nope").await,
            Err(ResolveError::UnknownService(_))
        ));
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
    }

    /// A service stopped while it starts — a reset, say — is started afresh
    /// by whatever needs it next: not handed what the start it was stopped
    /// during comes to.
    #[tokio::test]
    async fn a_start_interrupted_by_a_stop_is_not_the_next_ones() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        // The first start fails, once it has taken as long as one that works.
        let readier = Arc::new(FakeReadier {
            fail_slowly: Some(0),
            ..FakeReadier::new()
        });
        let (_out_rx, ctrl) = spawn_with_meta(infra, readier.clone(), meta_with_service("users"));

        let (tx, interrupted) = oneshot::channel();
        ctrl.send(Control::EnsureService(
            "users".to_string(),
            StartCause::other("test"),
            tx,
        ))
        .await
        .unwrap();
        let (tx, reset) = oneshot::channel();
        ctrl.send(Control::Reset(None, Some(false), tx))
            .await
            .unwrap();
        reset.await.unwrap();

        // Whoever waited for the start is told it was stopped.
        let Err(ResolveError::StartFailed { detail, .. }) = interrupted.await.unwrap() else {
            panic!("an interrupted start is a failed one");
        };
        assert_eq!(detail, "stopped before it was up");

        // The next caller gets a start of its own, which the old one's
        // failure, arriving while it is under way, does not settle.
        ensure(&ctrl, "users").await.expect("started afresh");
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);
        // And it is up: asked again, it answers without another start.
        ensure(&ctrl, "users").await.expect("up");
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
    }

    /// A proxy that fails as soon as it is served, to exercise the run's
    /// proxy-failure handling.
    struct FailingProxy;

    #[async_trait]
    impl ProxyServer for FailingProxy {
        async fn serve(
            &self,
            _listener: std::net::TcpListener,
            _calls: std::net::TcpListener,
            _resolver: Arc<ControllerResolver>,
            _app: Arc<AppPort>,
            _cancel: CancellationToken,
            _events: mpsc::Sender<ProxyRequestEvent>,
            _tracing: CallTracing,
            _listeners_closed: Option<oneshot::Sender<()>>,
        ) -> anyhow::Result<()> {
            Err(anyhow::anyhow!("boom"))
        }
    }

    /// Drains a run's output stream, returning its concatenated stdout and the
    /// exit code it reported.
    async fn drain(
        mut out_rx: mpsc::Receiver<Result<RunMessage, Status>>,
    ) -> (String, Option<i32>) {
        let mut output = String::new();
        let mut exit_code = None;
        while let Some(item) = out_rx.recv().await {
            match item.expect("stream item ok").msg {
                Some(run_message::Msg::Output(out)) => {
                    output.push_str(&String::from_utf8_lossy(&out.stdout));
                }
                Some(run_message::Msg::Exit(exit)) => exit_code = Some(exit.code),
                _ => {}
            }
        }
        (output, exit_code)
    }

    /// Drains a run that is expected to fail, returning what it said on stderr
    /// — where a failure is reported — and the exit code.
    async fn drain_failure(
        mut out_rx: mpsc::Receiver<Result<RunMessage, Status>>,
    ) -> (String, Option<i32>) {
        let mut errors = String::new();
        let mut exit_code = None;
        while let Some(item) = out_rx.recv().await {
            match item.expect("stream item ok").msg {
                Some(run_message::Msg::Output(out)) => {
                    errors.push_str(&String::from_utf8_lossy(&out.stderr));
                }
                Some(run_message::Msg::Exit(exit)) => exit_code = Some(exit.code),
                _ => {}
            }
        }
        (errors, exit_code)
    }

    /// As [`drain`], but keeping stderr too — where warnings belong, and so
    /// where `drain` deliberately does not look.
    async fn drain_stderr(mut out_rx: mpsc::Receiver<Result<RunMessage, Status>>) -> String {
        let mut errors = String::new();
        while let Some(item) = out_rx.recv().await {
            if let Some(run_message::Msg::Output(out)) = item.expect("stream item ok").msg {
                errors.push_str(&String::from_utf8_lossy(&out.stderr));
            }
        }
        errors
    }

    #[tokio::test]
    async fn run_exits_when_the_proxy_fails() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        // The proxy fails on its own; the run should end with a failure even
        // though no one asked it to stop.
        let (out_rx, _ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: PathBuf::new(),
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(FailingProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            // Metadata up front, so the run serves (and starts its proxies) at once.
            meta: Some(AppProto::default()),
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });

        let (output, exit_code) = drain_failure(out_rx).await;
        assert_eq!(exit_code, Some(1));
        assert!(
            output.contains("run failed"),
            "missing failure marker:\n{output}"
        );
    }

    /// Why the run fetches its own secret values: a developer whose shared
    /// values did not arrive has to be told on the terminal, not in the daemon's
    /// log file, or they will read the resulting failure as a bug in their own
    /// app. A linked app with no account is the reachable way to produce one.
    #[tokio::test]
    async fn a_secrets_warning_reaches_the_client() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), r#"{"id": "shop-a4b2"}"#).unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let (out_rx, _ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.path().to_path_buf(),
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            // Fails immediately, so the run ends without needing a real app —
            // the warning is emitted before any of that.
            proxy: Arc::new(FailingProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            // Metadata up front, so the run serves (and starts its proxies) at once.
            meta: Some(AppProto::default()),
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });

        let errors = drain_stderr(out_rx).await;
        assert!(
            errors.contains("Encore Platform"),
            "the warning never reached the client:\n{errors}"
        );
        assert!(errors.contains("warning:"), "unlabelled:\n{errors}");
    }

    /// Nothing to say means nothing said: an unlinked run has no shared values
    /// to miss, and must not print a blank warning line.
    #[tokio::test]
    async fn no_secrets_warning_prints_nothing() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let (out_rx, _ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: PathBuf::new(),
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(FailingProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            // Metadata up front, so the run serves (and starts its proxies) at once.
            meta: Some(AppProto::default()),
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });

        let errors = drain_stderr(out_rx).await;
        assert!(
            !errors.contains("warning:"),
            "unexpected warning:\n{errors}"
        );
    }

    /// A run that fails serving at start, after its proxy is up, is torn
    /// down: the proxy is stopped, and the run's output closes.
    #[tokio::test]
    async fn a_run_that_fails_to_serve_at_start_ends() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        // The database proxy cannot bind, and it starts after the proxy.
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = occupied.local_addr().unwrap();
        let (out_rx, _ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: PathBuf::new(),
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: addr.into(),
            dashboard: None,
            meta: Some(meta_with_service_and_db("users", "users-db")),
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: false,
            idle: None,
            fronts_after: 0,
        });

        let (output, exit_code) =
            tokio::time::timeout(Duration::from_secs(20), drain_failure(out_rx))
                .await
                .expect("the run's output closes");
        assert_eq!(exit_code, Some(1));
        assert!(output.contains("run failed"), "{output}");
    }

    #[tokio::test]
    async fn run_exits_when_the_proxy_cannot_bind() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        // Occupy a port so the proxy cannot bind it, then point a run at it.
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = occupied.local_addr().unwrap();

        let (out_rx, _ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: PathBuf::new(),
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: addr.into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            // Metadata up front, so the run serves (and starts its proxies) at once.
            meta: Some(AppProto::default()),
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });

        let (output, exit_code) = drain_failure(out_rx).await;
        assert_eq!(exit_code, Some(1));
        assert!(
            output.contains("run failed"),
            "missing failure marker:\n{output}"
        );
    }

    /// A listener, for reservations where the target is incidental.
    fn api_gateway() -> ListenTarget<'static> {
        ListenTarget::Internal("gateway api")
    }

    #[test]
    fn edge_configs_share_the_daemon_identity() {
        let config = encore_gateway::edge::EdgeConfig::from_runtime_config(&Default::default());
        let gateway = in_daemon(config.clone());
        let proxy = in_daemon(config);
        assert_eq!(gateway.resource.service_name, "encore.daemon");
        assert_eq!(proxy.resource.service_name, "encore.daemon");
        assert!(uuid::Uuid::parse_str(&gateway.resource.instance_id).is_ok());
        assert_eq!(gateway.resource.instance_id, proxy.resource.instance_id);
        assert_eq!(
            proxy.credentials,
            encore_gateway::edge::Credentials::Recorded,
            "local runs record credentials"
        );
    }

    #[test]
    fn an_os_assigned_port_is_resolved_before_it_is_advertised() {
        // `run.listen` defaults to `127.0.0.1:0`, and every URL a frontend or
        // the run headline shows is derived from the bound address. Handing
        // the 0 onward would advertise a port nothing listens on: the server
        // binds `:0` itself and lands on a different ephemeral port.
        let (listener, addr) =
            bind_listener(api_gateway(), SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        assert_ne!(addr.port(), 0, "OS-assigned port must be resolved");
        assert!(addr.ip().is_loopback());
        assert_eq!(listener.local_addr().unwrap(), addr);

        // And the port is the run's for as long as it holds the socket:
        // nothing else can take it before the server is serving on it.
        assert!(bind_listener(api_gateway(), addr).is_err());
    }

    #[test]
    fn a_port_any_port_will_do_for_is_bound_before_the_listener_starts() {
        let (addr, listener) = Listen::early(SocketAddr::from(([127, 0, 0, 1], 0))).split();
        assert_ne!(addr.port(), 0);
        assert_eq!(listener.expect("bound").local_addr().unwrap(), addr);

        // One asked for is the listener's to bind when it starts, where a
        // conflict is reported with the flag that moves it.
        let asked = SocketAddr::from(([127, 0, 0, 1], 4000));
        let (addr, listener) = Listen::early(asked).split();
        assert_eq!(addr, asked);
        assert!(listener.is_none());
    }

    #[test]
    fn reserving_an_occupied_port_fails() {
        // The probe is what turns a port conflict into a run that fails here
        // with a `--port` suggestion rather than inside the server task.
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = occupied.local_addr().unwrap();
        assert!(bind_listener(api_gateway(), addr).is_err());
    }

    /// The `--port`/`--listen` value `bind_failure` suggests, for a conflict on
    /// `addr`.
    fn suggested_flag(target: ListenTarget<'_>, addr: SocketAddr) -> String {
        let err = std::io::Error::new(std::io::ErrorKind::AddrInUse, "address in use");
        format!("{:#}", bind_failure(target, addr, err))
    }

    #[test]
    fn the_app_port_is_retargeted_by_a_flag() {
        let msg = suggested_flag(
            ListenTarget::AppPort,
            SocketAddr::from(([127, 0, 0, 1], 4000)),
        );
        assert!(msg.contains("start app port on"), "{msg}");
        assert!(msg.contains("--port=400"), "{msg}");

        // `--port` cannot carry an interface, so a wildcard bind has to be
        // moved with `--listen`.
        let msg = suggested_flag(
            ListenTarget::AppPort,
            SocketAddr::from(([0, 0, 0, 0], 4000)),
        );
        assert!(msg.contains("--listen=0.0.0.0:"), "{msg}");
    }

    #[test]
    fn an_internal_listener_suggests_no_flag() {
        // Nothing on the command line points at the database proxy, so a
        // suggestion would name a flag that cannot help.
        let msg = suggested_flag(
            ListenTarget::Internal("db proxy"),
            SocketAddr::from(([127, 0, 0, 1], 4000)),
        );
        assert!(msg.contains("start db proxy on 127.0.0.1:4000"), "{msg}");
        assert!(!msg.contains("--port"), "{msg}");
        assert!(!msg.contains("--listen"), "{msg}");
    }

    #[tokio::test]
    async fn eagerly_starts_services_matching_the_service_set() {
        // A two-service app on disk; the service set selects just one of them.
        let dir = std::env::temp_dir().join(format!("encore_run_svcset_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for name in ["users", "billing"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(
                dir.join(name).join("encore.service.json"),
                format!(
                    r#"{{ "name": "{name}", "lang": "typescript",
                        "dev": {{ "cmd": ["true"] }} }}"#
                ),
            )
            .unwrap();
        }

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier::new());
        let expr = svcset::parse("users", &HashMap::new()).unwrap();
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: readier.clone(),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: Some(expr),
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });

        // Parsing triggers the eager start of the matched service.
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();

        // Read until the matched service reports started.
        let mut output = String::new();
        while let Some(item) = out_rx.recv().await {
            if let Some(run_message::Msg::Output(out)) = item.unwrap().msg {
                output.push_str(&String::from_utf8_lossy(&out.stdout));
            }
            if output.contains("started service users") {
                break;
            }
        }

        // Exactly one service was launched — `users`, not `billing`.
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);
        assert!(
            output.contains("started service users"),
            "expected users to start:\n{output}"
        );
        assert!(
            !output.contains("started service billing"),
            "billing should not start:\n{output}"
        );

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reload_restarts_a_changed_service_on_a_new_port() {
        // A single service with a source file whose edit changes its fingerprint.
        let dir = std::env::temp_dir().join(format!("encore_reload_port_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let svc = dir.join("users");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let api = svc.join("api.ts");
        std::fs::write(
            &api,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const avatars = new Bucket(\"avatars\");\n",
        )
        .unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier::new());
        let expr = svcset::parse("users", &HashMap::new()).unwrap();
        let (out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: readier.clone(),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: Some(expr),
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });

        // Drain output in the background into a shared buffer (so the channel
        // never fills) and count how often `users` has come up.
        let output = Arc::new(Mutex::new(String::new()));
        let drainer = {
            let output = output.clone();
            let mut out_rx = out_rx;
            tokio::spawn(async move {
                while let Some(item) = out_rx.recv().await {
                    if let Some(run_message::Msg::Output(o)) = item.unwrap().msg {
                        let mut buf = output.lock().unwrap();
                        buf.push_str(&String::from_utf8_lossy(&o.stdout));
                        buf.push_str(&String::from_utf8_lossy(&o.stderr));
                    }
                }
            })
        };
        let starts = || {
            output
                .lock()
                .unwrap()
                .matches("started service users")
                .count()
        };

        // Parse eagerly starts `users`; wait until it is actually ready.
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        wait_until(|| starts() >= 1).await;

        // Edit the service's source so its fingerprint changes, then reload.
        std::fs::write(
            &api,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const avatars = new Bucket(\"avatars\", { versioned: true });\n",
        )
        .unwrap();
        reload(&ctrl, vec![api]).await;

        // The changed, running service is restarted: a second readiness cycle
        // runs, and because the restart dropped the cached address it goes
        // through a fresh port allocation rather than reusing the old one.
        wait_until(|| starts() >= 2).await;
        assert_eq!(
            readier.count.load(Ordering::SeqCst),
            2,
            "service restarted once"
        );
        assert_eq!(
            readier.requested.lock().unwrap().len(),
            2,
            "restart re-allocated a port instead of reusing the cached one"
        );

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        drainer.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A recording [`FrontendPortStore`]: remembers every `record` call and
    /// serves `lookup` from it, like the real management-database store.
    #[derive(Default)]
    struct RecordingPorts {
        records: Mutex<Vec<(String, u16)>>,
    }

    impl FrontendPortStore for RecordingPorts {
        fn lookup(&self, frontend: &str) -> Option<u16> {
            self.records
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(name, _)| name == frontend)
                .map(|(_, port)| *port)
        }
        fn record(&self, frontend: &str, port: u16) {
            self.records
                .lock()
                .unwrap()
                .push((frontend.to_string(), port));
        }
    }

    /// A free port below the ephemeral ranges (Linux's starts at 32768,
    /// macOS's at 49152), which no port-0 bind is handed: a test can leave it
    /// unbound a while, as a stopped frontend does, and still have it. Tests
    /// run as processes side by side, so the port is claimed, by a file only
    /// one of them can make, for as long as the claim is kept.
    fn port_below_ephemeral() -> (u16, PortClaim) {
        let seed = std::process::id() as u64
            ^ std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos() as u64;
        (0..2000u64)
            .map(|i| {
                20_000
                    + ((seed.wrapping_mul(6_364_136_223_846_793_005) + i * 7_919) % 10_000) as u16
            })
            .find_map(|port| {
                let claim = std::env::temp_dir().join(format!("encore-test-port-{port}"));
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&claim)
                    .ok()?;
                if port_available(port) {
                    Some((port, PortClaim(claim)))
                } else {
                    let _ = std::fs::remove_file(&claim);
                    None
                }
            })
            .expect("a free port below the ephemeral range")
    }

    /// A port claimed by [`port_below_ephemeral`], let go when dropped.
    struct PortClaim(PathBuf);

    impl Drop for PortClaim {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// Spawns a drainer task collecting a run's stdout+stderr into a shared
    /// buffer, so the output channel never fills while a test waits on markers.
    fn drain_into(
        mut out_rx: mpsc::Receiver<Result<RunMessage, Status>>,
    ) -> (Arc<Mutex<String>>, tokio::task::JoinHandle<()>) {
        let output = Arc::new(Mutex::new(String::new()));
        let task = {
            let output = output.clone();
            tokio::spawn(async move {
                while let Some(item) = out_rx.recv().await {
                    if let Some(run_message::Msg::Output(o)) = item.unwrap().msg {
                        let mut buf = output.lock().unwrap();
                        buf.push_str(&String::from_utf8_lossy(&o.stdout));
                        buf.push_str(&String::from_utf8_lossy(&o.stderr));
                    }
                }
            })
        };
        (output, task)
    }

    #[tokio::test]
    async fn frontends_start_eagerly_and_reload_only_on_definition_changes() {
        // An app with a single file-declared frontend whose "dev server" is a
        // long-lived no-op, plus a source file its HMR would own.
        let dir = std::env::temp_dir().join(format!("encore_frontend_run_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let web = dir.join("web");
        std::fs::create_dir_all(web.join("src")).unwrap();
        let config = web.join("encore.frontend.json");
        std::fs::write(
            &config,
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["sleep", "300"] } }"#,
        )
        .unwrap();
        let app_ts = web.join("src").join("app.ts");
        std::fs::write(&app_ts, "export const version = 1;\n").unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let ports = Arc::new(RecordingPorts::default());
        let (out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: Arc::new(FakeReadier::new()),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: ports.clone(),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });
        let (output, drainer) = drain_into(out_rx);
        let contains = |needle: &str| output.lock().unwrap().contains(needle);
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();

        // Parsing reports the frontend and starts its unit eagerly, on a port
        // recorded in the store for future runs.
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        assert!(
            contains("parsed application: 0 service(s), 0 resource(s), 1 frontend(s)"),
            "missing parse summary:\n{}",
            output.lock().unwrap()
        );
        assert_eq!(ports.records.lock().unwrap().as_slice().len(), 1);
        assert_eq!(ports.records.lock().unwrap()[0].0, "web");

        // A source edit under the frontend root reloads the parse but leaves
        // the dev server alone — its own watcher (HMR) owns source changes.
        std::fs::write(&app_ts, "export const version = 2;\n").unwrap();
        reload(&ctrl, vec![app_ts.clone()]).await;
        wait_until(|| count("reloaded: no running services affected") >= 1).await;
        assert!(
            !contains("reloading frontend web"),
            "source edit must not restart the frontend:\n{}",
            output.lock().unwrap()
        );

        // Changing the unit definition (the run command) restarts it, reusing
        // the same stable port (no new allocation is recorded).
        std::fs::write(
            &config,
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["sleep", "301"] } }"#,
        )
        .unwrap();
        reload(&ctrl, vec![config.clone()]).await;
        wait_until(|| count("reloading frontend web") >= 1).await;
        assert_eq!(
            ports.records.lock().unwrap().len(),
            1,
            "the restart must reuse the stable port"
        );

        // Removing the frontend stops its unit.
        std::fs::remove_file(&config).unwrap();
        reload(&ctrl, vec![config.clone()]).await;
        wait_until(|| count("stopped removed frontend web") >= 1).await;

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        drainer.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_frontend_that_never_listens_fails_to_start() {
        // A "dev server" that stays alive but never listens on the port it is
        // given.
        let dir = std::env::temp_dir().join(format!(
            "encore_frontend_not_listening_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let web = dir.join("web");
        std::fs::create_dir_all(&web).unwrap();
        write_hanging_dev_server(&web);
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["python3", "hang.py"] } }"#,
        )
        .unwrap();

        let (mut out_rx, ctrl) = spawn_over_dir(dir.clone());
        let output = Arc::new(Mutex::new(String::new()));
        let problems = Arc::new(Mutex::new(Vec::<RunProblem>::new()));
        let drainer = {
            let (output, problems) = (output.clone(), problems.clone());
            tokio::spawn(async move {
                while let Some(item) = out_rx.recv().await {
                    match item.unwrap().msg {
                        Some(run_message::Msg::Output(o)) => {
                            let mut buf = output.lock().unwrap();
                            buf.push_str(&String::from_utf8_lossy(&o.stdout));
                            buf.push_str(&String::from_utf8_lossy(&o.stderr));
                        }
                        Some(run_message::Msg::Problem(p)) => problems.lock().unwrap().push(p),
                        _ => {}
                    }
                }
            })
        };

        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::FrontendReadyTimeout(
            Duration::from_millis(300),
            tx,
        ))
        .await
        .unwrap();
        rx.await.unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();

        // The start fails, in the run's output and as the frontend's problem.
        wait_until(|| {
            output
                .lock()
                .unwrap()
                .contains("failed to start frontend web")
        })
        .await;
        wait_until(|| !problems.lock().unwrap().is_empty()).await;
        let output = output.lock().unwrap().clone();
        let line = output
            .lines()
            .find(|l| l.contains("failed to start frontend web"))
            .unwrap();
        assert!(
            line.starts_with("failed to start frontend web: after 0.3s it never listened on port ")
                && line.contains(
                    "it may be listening on a different port, or ignoring PORT/ENCORE_LISTEN_ADDR"
                ),
            "unexpected failure line: {line}"
        );
        let problem = problems.lock().unwrap()[0].clone();
        assert_eq!(
            (problem.id.as_str(), problem.kind),
            ("startup/web", RunProblemKind::Startup as i32)
        );
        assert!(
            problem
                .summary
                .starts_with("failed to start · never listened on port ")
                && problem.summary.ends_with(
                    "it may be listening on a different port, or ignoring PORT/ENCORE_LISTEN_ADDR"
                ),
            "unexpected summary: {}",
            problem.summary
        );
        assert!(!output.contains("frontend web running at"));

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        drainer.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A frontend whose packages were never installed, as in a fresh
    /// checkout, has them installed before its dev server starts.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_frontends_missing_packages_are_installed_before_it_starts() {
        let dir = std::env::temp_dir().join(format!(
            "encore_frontend_missing_packages_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let web = dir.join("web");
        std::fs::create_dir_all(&web).unwrap();
        write_hanging_dev_server(&web);
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript",
                "build": { "install": ["sh", "-c", "echo install >> installs.log && mkdir node_modules"] },
                "dev": { "cmd": ["python3", "hang.py"] } }"#,
        )
        .unwrap();

        let (mut out_rx, ctrl) = spawn_over_dir(dir.clone());
        let output = Arc::new(Mutex::new(String::new()));
        let drainer = {
            let output = output.clone();
            tokio::spawn(async move {
                while let Some(item) = out_rx.recv().await {
                    if let Some(run_message::Msg::Output(o)) = item.unwrap().msg {
                        let mut buf = output.lock().unwrap();
                        buf.push_str(&String::from_utf8_lossy(&o.stdout));
                        buf.push_str(&String::from_utf8_lossy(&o.stderr));
                    }
                }
            })
        };
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::FrontendReadyTimeout(
            Duration::from_millis(300),
            tx,
        ))
        .await
        .unwrap();
        rx.await.unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();

        // Its dev server started, from the packages installed first.
        wait_until(|| {
            output
                .lock()
                .unwrap()
                .contains("failed to start frontend web: after 0.3s it never listened")
        })
        .await;
        assert_eq!(
            std::fs::read_to_string(web.join("installs.log")).unwrap(),
            "install\n"
        );

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        drainer.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn frontend_hosting_services_restart_only_on_injected_config_changes() {
        // One service that hosts a frontend. It starts eagerly (the run keeps
        // the frontends up), has a stable port in front of it, keeps its own
        // across restarts, and — because its dev server self-watches —
        // restarts only when its injected config changes.
        let dir = std::env::temp_dir().join(format!("encore_fe_svc_run_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shop = dir.join("shop");
        std::fs::create_dir_all(shop.join("src")).unwrap();
        std::fs::write(
            shop.join("encore.service.json"),
            r#"{ "name": "shop", "lang": "typescript", "frontend": {},
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let page_ts = shop.join("src").join("page.ts");
        std::fs::write(&page_ts, "export const page = 1;\n").unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier::new());
        let ports = Arc::new(RecordingPorts::default());
        let (out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: readier.clone(),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: ports.clone(),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });
        let (output, drainer) = drain_into(out_rx);
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();

        // Parse starts the frontend-hosting service eagerly (no service set
        // requested) and announces its web origin: its front's stable,
        // recorded port.
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        wait_until(|| count("frontend shop running at http://") >= 1).await;
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);
        assert_eq!(ports.records.lock().unwrap()[0].0, "shop");

        // A plain source edit changes the service's fingerprint but not what
        // the daemon injects: no restart, HMR keeps ownership.
        std::fs::write(&page_ts, "export const page = 2;\n").unwrap();
        reload(&ctrl, vec![page_ts.clone()]).await;
        wait_until(|| count("reloaded: no running services affected") >= 1).await;
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);

        // Declaring a database changes the injected runtime config: a new
        // build comes up beside it, on a port of its own, and its front
        // switches to it.
        std::fs::write(
            &page_ts,
            "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
             export const db = new Database(\"shopdb\");\n",
        )
        .unwrap();
        reload(&ctrl, vec![page_ts.clone()]).await;
        wait_until(|| count("started service shop") >= 2).await;
        assert!(
            count("reloading service shop (injected config changed)") >= 1,
            "missing injected-config restart notice:\n{}",
            output.lock().unwrap()
        );
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);
        let requested = readier.requested.lock().unwrap().clone();
        assert_ne!(
            requested[0], requested[1],
            "a new build on a port of its own"
        );
        assert_distinct(&readier.instances.lock().unwrap());
        assert_eq!(
            ports.records.lock().unwrap().len(),
            1,
            "the frontend keeps its stable port"
        );

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        drainer.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_frontend_is_stale_when_the_apps_dotenv_files_change() {
        // A frontend whose "dev server" records the variable the app root's
        // `.env` sets, and stays up; and a frontend-hosting service.
        let dir = std::env::temp_dir().join(format!("encore_frontend_env_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("encore.app.json"), r#"{ "id": "app" }"#).unwrap();
        let dotenv = dir.join(".env");
        std::fs::write(&dotenv, "GREETING=hello\n").unwrap();
        let web = dir.join("web");
        std::fs::create_dir_all(&web).unwrap();
        // Beside its directory, where it runs: a path a shell and JSON both
        // take as written, which a Windows one is not.
        let seen = dir.join("seen");
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["sh", "-c", "echo $GREETING >> ../seen; sleep 300"] } }"#,
        )
        .unwrap();
        let shop = dir.join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        std::fs::write(
            shop.join("encore.service.json"),
            r#"{ "name": "shop", "lang": "typescript", "frontend": {},
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier::new());
        let (out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: readier.clone(),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(RecordingPorts::default()),
            env: None,
            frontends: true,
            idle: None,
            parse: None,
            fronts_after: 0,
        });
        let (output, drainer) = drain_into(out_rx);
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();
        let seen_lines = || std::fs::read_to_string(&seen).unwrap_or_default();

        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        wait_until(|| seen_lines() == "hello\n").await;
        wait_until(|| count("frontend shop running at") == 1).await;

        // An edit to the app root's `.env` leaves both behind on their
        // environment, until a rebuild.
        std::fs::write(&dotenv, "GREETING=goodbye\n").unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![dotenv.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        wait_until(|| count("reloaded: 1 running service(s) and 1 frontend(s) are stale") >= 1)
            .await;
        assert_eq!(seen_lines(), "hello\n");

        // A rebuild restarts them in the environment the files now set.
        let mut started = rebuild(&ctrl).await;
        started.sort();
        assert_eq!(started, ["shop", "web"]);
        assert_eq!(
            count("reloading frontend web (the app's .env files changed)"),
            1
        );
        assert_eq!(count("reloading service shop (injected config changed)"), 1);
        wait_until(|| seen_lines() == "hello\ngoodbye\n").await;
        wait_until(|| readier.count.load(Ordering::SeqCst) == 2).await;
        // And then they are current.
        assert!(rebuild(&ctrl).await.is_empty());

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        drainer.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A frontend is given its gateways' URLs as its dev server starts. One
    /// whose `gateways` or `dev` change is stale, saying which, and goes on
    /// serving as it started until a rebuild restarts it, running its
    /// `dev.before` first.
    #[tokio::test]
    async fn a_frontend_is_given_its_gateways_urls() {
        // A frontend calling two gateways, whose dev server records the URLs
        // it was given, and listens.
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        std::fs::write(dir.join("encore.app.json"), r#"{ "id": "app" }"#).unwrap();
        for (name, decl) in [
            ("api", r#"{ "name": "api" }"#),
            ("edge-api", r#"{ "name": "edge-api" }"#),
        ] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("encore.gateway.json"), decl).unwrap();
        }
        let web = dir.join("web");
        std::fs::create_dir_all(&web).unwrap();
        // Beside its directory, where it runs: a path a shell and JSON both
        // take as written, which a Windows one is not.
        let seen = dir.join("seen");
        let hooked = dir.join("hooked");
        let config = |gateways: &str, hooks: &str| {
            format!(
                r#"{{ "name": "web", "lang": "typescript", "gateways": [{gateways}],
                    "dev": {{ {hooks} "cmd": ["sh", "-c",
                    "echo $ENCORE_GATEWAY_URL_API $VITE_ENCORE_GATEWAY_URL_EDGE_API >> ../seen; exec python3 -m http.server ${{port}} --bind 127.0.0.1"] }} }}"#
            )
        };
        let decl = web.join("encore.frontend.json");
        std::fs::write(&decl, config(r#""edge-api", "api""#, "")).unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.to_path_buf(),
            readier: Arc::new(FakeReadier::new()),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(RecordingPorts::default()),
            env: None,
            frontends: true,
            idle: None,
            parse: None,
            fronts_after: 0,
        });
        // Everything the run says: its output, and its stale reports.
        let said = Arc::new(Mutex::new(Vec::<RunMessage>::new()));
        let output = Arc::new(Mutex::new(String::new()));
        let drainer = {
            let (said, output) = (said.clone(), output.clone());
            tokio::spawn(async move {
                while let Some(item) = out_rx.recv().await {
                    let msg = item.unwrap();
                    if let Some(run_message::Msg::Output(o)) = &msg.msg {
                        let mut buf = output.lock().unwrap();
                        buf.push_str(&String::from_utf8_lossy(&o.stdout));
                        buf.push_str(&String::from_utf8_lossy(&o.stderr));
                    }
                    said.lock().unwrap().push(msg);
                }
            })
        };
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();
        let seen_lines = || std::fs::read_to_string(&seen).unwrap_or_default();
        let change = |config: String| {
            std::fs::write(&decl, config).unwrap();
            let (ctrl, decl) = (ctrl.clone(), decl.clone());
            async move {
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Change(vec![decl], tx)).await.unwrap();
                rx.await.unwrap();
            }
        };
        let stale_because = |changed: &[&str]| {
            vec![RunStaleReasons {
                service: "web".into(),
                reasons: vec![RunStaleReason {
                    kind: RunStaleKind::Config as i32,
                    secrets: Vec::new(),
                    changed: changed.iter().map(|c| c.to_string()).collect(),
                }],
            }]
        };

        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        // Each gateway's name on the app port.
        let listening = "app port listening on 127.0.0.1:";
        wait_until(|| output.lock().unwrap().contains(listening)).await;
        let port: String = {
            let output = output.lock().unwrap();
            let at = output.find(listening).unwrap() + listening.len();
            output[at..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect()
        };
        assert_ne!(port, "0");
        let first = format!("http://api.localhost:{port} http://edge-api.localhost:{port}\n");
        wait_until(|| seen_lines() == first).await;
        wait_until(|| count("frontend web running at") == 1).await;
        assert!(stale_reasons(&said).iter().all(Vec::is_empty));

        // A gateway taken off its list leaves it stale on its gateways, and
        // serving with the variables it started with.
        change(config(r#""api""#, "")).await;
        wait_until(|| stale_reasons(&said).last() == Some(&stale_because(&["gateways"]))).await;
        wait_until(|| count("reloaded: 1 running frontend(s) are stale") == 1).await;
        assert_eq!(seen_lines(), first);

        // A rebuild restarts it with its gateways as they are, and it is
        // current again once the new dev server has taken over.
        assert_eq!(rebuild(&ctrl).await, ["web"]);
        wait_until(|| count("reloading frontend web (its gateways changed)") == 1).await;
        let second = format!("{first}http://api.localhost:{port}\n");
        wait_until(|| seen_lines() == second).await;
        wait_until(|| count("frontend web running at") == 2).await;
        wait_until(|| stale_reasons(&said).last().is_some_and(Vec::is_empty)).await;

        // A `dev.before` added, likewise: it runs ahead of the dev server
        // once a rebuild restarts it.
        change(config(
            r#""api""#,
            r#""before": "echo before >> ../hooked","#,
        ))
        .await;
        wait_until(|| stale_reasons(&said).last() == Some(&stale_because(&["dev"]))).await;
        assert_eq!(seen_lines(), second);
        assert!(!hooked.exists());
        // A rebuild of something else leaves it be; one naming it restarts it.
        let only = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            let ctrl = ctrl.clone();
            async move {
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Rebuild(names, tx)).await.unwrap();
                rx.await.unwrap().started
            }
        };
        assert!(only(&["api"]).await.is_empty());
        assert_eq!(seen_lines(), second);
        assert_eq!(only(&["web"]).await, ["web"]);
        let third = format!("{second}http://api.localhost:{port}\n");
        wait_until(|| seen_lines() == third).await;
        assert_eq!(std::fs::read_to_string(&hooked).unwrap(), "before\n");
        wait_until(|| stale_reasons(&said).last().is_some_and(Vec::is_empty)).await;

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        drainer.abort();
    }

    /// A rebuild that restarts a frontend for its environment comes out once
    /// the new dev server has taken over, or failed to.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebuild_waits_for_the_frontends_it_restarts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), r#"{ "id": "app" }"#).unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::write(&dotenv, "MODE=serve\n").unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).unwrap();
        // A dev server that listens unless the files say otherwise.
        write_hanging_dev_server(&web);
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["sh", "-c",
                "if [ \"$MODE\" = hang ]; then exec python3 hang.py; fi; exec python3 -m http.server ${port} --bind 127.0.0.1"] } }"#,
        )
        .unwrap();
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.path().to_path_buf(),
            readier: Arc::new(FakeReadier::new()),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(RecordingPorts::default()),
            env: None,
            frontends: true,
            idle: None,
            parse: None,
            fronts_after: 0,
        });
        // Everything the run says: its output, and its stale reports.
        let said = Arc::new(Mutex::new(Vec::<RunMessage>::new()));
        let output = Arc::new(Mutex::new(String::new()));
        let drainer = {
            let (said, output) = (said.clone(), output.clone());
            tokio::spawn(async move {
                while let Some(item) = out_rx.recv().await {
                    let msg = item.unwrap();
                    if let Some(run_message::Msg::Output(o)) = &msg.msg {
                        let mut buf = output.lock().unwrap();
                        buf.push_str(&String::from_utf8_lossy(&o.stdout));
                        buf.push_str(&String::from_utf8_lossy(&o.stderr));
                    }
                    said.lock().unwrap().push(msg);
                }
            })
        };
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();
        // Long enough for the dev server to listen. Windows takes longer to
        // start Python, and about a second to refuse each probe before it
        // does.
        let ready = Duration::from_millis(if cfg!(windows) { 3000 } else { 500 });
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::FrontendReadyTimeout(ready, tx))
            .await
            .unwrap();
        rx.await.unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        wait_until(|| count("frontend web running at") == 1).await;

        // An edit, and the reload that leaves the frontend stale for it.
        let edit = |mode: &str| {
            std::fs::write(&dotenv, format!("MODE={mode}\n")).unwrap();
            let ctrl = ctrl.clone();
            let dotenv = dotenv.clone();
            let stale_before = count("running frontend(s) are stale");
            let count = &count;
            async move {
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Change(vec![dotenv], tx)).await.unwrap();
                rx.await.unwrap();
                wait_until(|| count("running frontend(s) are stale") > stale_before).await;
            }
        };

        // One that never listens fails, and the rebuild says so.
        edit("hang").await;
        let rebuild = rebuilding(&ctrl).await;
        assert_eq!(rebuild.started, ["web"]);
        assert_eq!(rebuild.outcome.await.unwrap(), ["web"]);
        let never = format!(
            "failed to start frontend web: after {}s it never listened",
            ready.as_secs_f64()
        );
        wait_until(|| count(&never) == 1).await;

        // It is still serving in the environment it started in: still stale,
        // and a rebuild tries again.
        let rebuild = rebuilding(&ctrl).await;
        assert_eq!(rebuild.started, ["web"]);
        assert_eq!(rebuild.outcome.await.unwrap(), ["web"]);

        // One that listens has taken over by the time the rebuild comes out.
        edit("serve-again").await;
        let rebuild = rebuilding(&ctrl).await;
        assert_eq!(rebuild.started, ["web"]);
        assert!(rebuild.outcome.await.unwrap().is_empty());
        wait_until(|| count("frontend web running at") == 2).await;
        // And it is current again.
        wait_until(|| stale_reports(&said).last().is_some_and(|s| s.is_empty())).await;

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        drainer.abort();
    }

    #[tokio::test]
    async fn a_client_restarts_a_frontend_hosting_service_beside_itself() {
        let dir =
            std::env::temp_dir().join(format!("encore_fe_svc_restart_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shop = dir.join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        std::fs::write(
            shop.join("encore.service.json"),
            r#"{ "name": "shop", "lang": "typescript", "frontend": {},
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier::new());
        let (out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: readier.clone(),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(RecordingPorts::default()),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });
        let (output, drainer) = drain_into(out_rx);
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();

        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        wait_until(|| count("frontend shop running at http://") >= 1).await;

        // A client's restart starts a new build beside the one serving, as a
        // rebuild does, and keeps the origin the browser holds.
        ctrl.send(Control::Command(RunCommand {
            cmd: Some(run_command::Cmd::Restart(crate::daemon::pb::RunRestart {
                unit: "shop".into(),
            })),
        }))
        .await
        .unwrap();
        wait_until(|| count("started service shop") >= 2).await;
        let requested = readier.requested.lock().unwrap().clone();
        assert_eq!(requested.len(), 2);
        assert_ne!(
            requested[0], requested[1],
            "a new build on a port of its own"
        );
        assert_distinct(&readier.instances.lock().unwrap());
        let output = output.lock().unwrap().clone();
        let urls: std::collections::BTreeSet<&str> = output
            .lines()
            .filter_map(|l| l.split("frontend shop running at ").nth(1))
            .collect();
        assert_eq!(urls.len(), 1, "one origin throughout: {urls:?}");

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        drainer.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Builds metadata declaring one service (with a trivial `run` command) that
    /// uses one SQL database, so an on-demand start has both a service and the
    /// infrastructure it depends on.
    fn meta_with_service_and_db(service: &str, db: &str) -> AppProto {
        use encore_lib::metapb::{Service, SqlDatabase};
        let mut services = BTreeMap::new();
        services.insert(
            service.to_string(),
            Service {
                name: service.to_string(),
                ..Default::default()
            },
        );
        let mut sql_databases = BTreeMap::new();
        sql_databases.insert(
            db.to_string(),
            SqlDatabase {
                name: db.to_string(),
                ..Default::default()
            },
        );
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    services,
                    sql_databases,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Sends an `EnsureDatabase` request and awaits the resolved backend, as the
    /// daemon's own `db` commands do.
    async fn ensure_db(
        ctrl: &mpsc::Sender<Control>,
        name: &str,
    ) -> Result<DatabaseBackend, DbResolveError> {
        ensure_db_as(ctrl, name, None).await
    }

    /// [`ensure_db`] for a connection logging in as `user`, as the database
    /// proxy's resolver sends it.
    async fn ensure_db_as(
        ctrl: &mpsc::Sender<Control>,
        name: &str,
        user: Option<&str>,
    ) -> Result<DatabaseBackend, DbResolveError> {
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::EnsureDatabase(
            name.to_string(),
            user.map(str::to_string),
            tx,
        ))
        .await
        .unwrap();
        rx.await.unwrap()
    }

    /// A run on a real build of the bundled Postgres: a service's connection
    /// is its own role's, granted what the service uses, and one as any other
    /// role is refused. Skipped without a build (`ENCORE_POSTGRES_ROOT`).
    #[tokio::test]
    async fn a_service_connects_to_its_database_as_its_own_role() {
        use crate::daemon::infra::postgres::NativeDriver;
        use encore_lib::metapb::{ResourceUsage, ServiceDef, SqlDatabaseUsage, sql_database_usage};

        let Some(install) = encore_lib::toolchain::postgres_path()
            .ok()
            .filter(|root| root.join("bin").join("postgres").is_file())
        else {
            eprintln!("skipping the run role test: set ENCORE_POSTGRES_ROOT");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let driver = Arc::new(NativeDriver::with_dirs(
            Ok(install),
            root.join("run"),
            root.join("cache"),
        ));
        let infra = InfraManager::new(driver.clone());
        let mut meta = meta_with_service_and_db("users", "users-db");
        let resources = meta.data.resources.as_mut().unwrap();
        resources.services.get_mut("users").unwrap().def = Some(ServiceDef {
            resource_usage: Some(ResourceUsage {
                sql_databases: vec![SqlDatabaseUsage {
                    database: "users-db".to_string(),
                    records: vec![sql_database_usage::Record {
                        recorded_at: None,
                        operations: vec![sql_database_usage::Operation::ReadAccess as i32],
                    }],
                }],
                ..Default::default()
            }),
            ..Default::default()
        });
        let (_out, ctrl) = spawn_with_meta(infra, Arc::new(ManagerReadier), meta);

        // Any role but a service's is refused.
        assert!(matches!(
            ensure_db_as(&ctrl, "users-db", Some("postgres")).await,
            Err(DbResolveError::UnknownRole(_))
        ));
        let backend = ensure_db_as(&ctrl, "users-db", Some("svc_users"))
            .await
            .expect("database resolves");
        assert!(backend.roles);

        // As the proxy dials it: as the service's role, which reads.
        let (user, password) = backend.login("svc_users");
        assert_eq!(user, "svc_users");
        let mut config = tokio_postgres::Config::new();
        config
            .user(&user)
            .password(password)
            .dbname(&backend.cloud_name);
        crate::daemon::infra::postgres::apply_host(&mut config, &backend.host).unwrap();
        let (client, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
        tokio::spawn(connection);
        let row = client
            .query_one(
                "SELECT current_user::text, pg_has_role('db_users_db_reader', 'USAGE')",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, String>(0), "svc_users");
        assert!(row.get::<_, bool>(1));
        let err = client
            .batch_execute("CREATE TABLE t (id int)")
            .await
            .unwrap_err();
        assert_eq!(
            err.code(),
            Some(&tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE)
        );
        drop(client);

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        // A run's cluster outlives it, on purpose; this one goes with the test.
        use crate::daemon::infra::postgres::Driver as _;
        driver
            .destroy_cluster(&super::namespace::cluster_id_for(&PathBuf::new()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn on_demand_database_start_brings_up_its_infrastructure() {
        // A no-op provisioner so bringing up the database unit doesn't touch a
        // real Postgres server.
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            Arc::new(NoopProvisioner),
        );
        // The service readier is unused on the database path; any will do.
        let (mut out_rx, ctrl) = spawn_with_meta(
            infra,
            Arc::new(ManagerReadier),
            meta_with_service_and_db("users", "users-db"),
        );

        // Ensuring the database starts it on demand — pulling in the shared
        // cluster first, in dependency order — and resolves to a backend dialing
        // the cluster as its superuser. A resolved backend is itself proof the
        // cluster and database units both activated (their outputs were
        // published), the SQL analogue of an on-demand service start.
        let backend = ensure_db(&ctrl, "users-db")
            .await
            .expect("database resolves");
        assert_eq!(backend.host, "127.0.0.1:5432");
        assert_eq!(backend.superuser_username, "postgres");
        // The proxy dials the database by its physical ("cloud") name. The
        // external (non-isolating) driver suffixes the Encore name with the
        // (app, type), so it keeps the Encore name as a prefix.
        assert!(
            backend.cloud_name.starts_with("users-db"),
            "unexpected cloud name: {}",
            backend.cloud_name
        );

        // A second ensure is served from the cache — the same backend.
        let again = ensure_db(&ctrl, "users-db").await.expect("cached resolve");
        assert_eq!(again.cloud_name, backend.cloud_name);

        // A database the application does not declare is rejected.
        assert!(matches!(
            ensure_db(&ctrl, "nope").await,
            Err(DbResolveError::UnknownDatabase(_))
        ));

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;

        // Cold until started, as a serving run says of every database. The
        // start was reported as it happened — once: starting, then up. The
        // cached resolve and the rejected one are not starts.
        let mut states = Vec::new();
        while let Some(item) = out_rx.recv().await {
            if let Some(run_message::Msg::DatabaseState(db)) = item.unwrap().msg {
                states.push((db.name, db.state));
            }
        }
        assert_eq!(
            states,
            [
                ("users-db".to_string(), RunUnitState::Inactive as i32),
                ("users-db".to_string(), RunUnitState::Starting as i32),
                ("users-db".to_string(), RunUnitState::Active as i32),
            ]
        );
    }

    /// A provisioner whose migrations fail the first `failures` times it is
    /// asked, and apply after that.
    struct MigrationsFail {
        failures: usize,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl crate::daemon::infra::postgres::setup::DatabaseProvisioner for MigrationsFail {
        async fn provision(
            &self,
            _setup: &crate::daemon::infra::postgres::setup::DatabaseSetup<'_>,
        ) -> Result<(), crate::daemon::infra::postgres::setup::SetupError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) < self.failures {
                return Err(
                    crate::daemon::infra::postgres::setup::SetupError::Migration {
                        database: "users-db".into(),
                        source: encore_migrate::MigrateError::Dirty { version: 3 },
                    },
                );
            }
            Ok(())
        }

        async fn grant_services(
            &self,
            _setup: &crate::daemon::infra::postgres::setup::DatabaseSetup<'_>,
            _access: &pg_roles::AppAccess,
        ) -> Result<(), crate::daemon::infra::postgres::setup::SetupError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_database_whose_migrations_fail_has_a_problem_until_it_starts() {
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            Arc::new(MigrationsFail {
                failures: 2,
                calls: AtomicUsize::new(0),
            }),
        );
        let (mut out_rx, ctrl) = spawn_with_meta(
            infra,
            Arc::new(ManagerReadier),
            meta_with_service_and_db("users", "users-db"),
        );

        // Twice it fails, and says it was its migrations; then it starts.
        for _ in 0..2 {
            assert!(matches!(
                ensure_db(&ctrl, "users-db").await,
                Err(DbResolveError::StartFailed {
                    migration: true,
                    ..
                })
            ));
            tokio::time::sleep(FAILED_START_HOLD).await;
        }
        ensure_db(&ctrl, "users-db")
            .await
            .expect("database resolves");

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;

        // The problem is the database's: opened, updated in place, resolved.
        let mut problems = Vec::new();
        let mut resolved = Vec::new();
        while let Some(item) = out_rx.recv().await {
            match item.unwrap().msg {
                Some(run_message::Msg::Problem(p)) => problems.push(p),
                Some(run_message::Msg::ProblemResolved(r)) => resolved.push(r.id),
                _ => {}
            }
        }
        assert_eq!(problems.len(), 2, "{problems:?}");
        for (attempt, problem) in problems.iter().enumerate() {
            assert_eq!(problem.id, "database/users-db");
            assert_eq!(problem.kind, RunProblemKind::PostgresMigration as i32);
            assert_eq!(problem.unit, "");
            assert_eq!(
                problem.resource,
                Some(resource_ref(RunResourceKind::PostgresDatabase, "users-db"))
            );
            assert_eq!(problem.attempts, attempt as u32 + 1);
            assert!(
                problem.detail.contains("dirty at version 3"),
                "{}",
                problem.detail
            );
        }
        assert_eq!(resolved, ["database/users-db"]);
    }

    #[tokio::test]
    async fn a_failed_database_start_answers_connections_for_a_moment_without_starting_again() {
        let provisioner = Arc::new(MigrationsFail {
            failures: 1,
            calls: AtomicUsize::new(0),
        });
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            provisioner.clone(),
        );
        let (_out_rx, ctrl) = spawn_with_meta(
            infra,
            Arc::new(ManagerReadier),
            meta_with_service_and_db("users", "users-db"),
        );

        // A client retrying at once hears the same failure, and nothing is
        // started for it.
        assert!(ensure_db(&ctrl, "users-db").await.is_err());
        assert!(ensure_db(&ctrl, "users-db").await.is_err());
        assert_eq!(provisioner.calls.load(Ordering::SeqCst), 1);

        // A while later, a connection starts it again.
        tokio::time::sleep(FAILED_START_HOLD).await;
        ensure_db(&ctrl, "users-db")
            .await
            .expect("database resolves");
        assert_eq!(provisioner.calls.load(Ordering::SeqCst), 2);

        stop(&ctrl).await;
    }

    #[tokio::test]
    async fn migrating_a_database_that_is_up_starts_it_again_with_nothing_pending() {
        let provisioner = Arc::new(MigrationsFail {
            failures: 0,
            calls: AtomicUsize::new(0),
        });
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            provisioner.clone(),
        );
        let (mut out_rx, ctrl) = spawn_with_meta(
            infra,
            Arc::new(ManagerReadier),
            meta_with_service_and_db("users", "users-db"),
        );
        ensure_db(&ctrl, "users-db")
            .await
            .expect("database resolves");
        // Let the read that follows a start come back: it finds nothing.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // A migration was added under it.
        let added = RunMigration {
            number: 4,
            filename: "4_add_email.up.sql".into(),
            description: "add_email".into(),
        };
        let checked = vec![("users-db".to_string(), vec![added.clone()])];
        // Numbered as the read that followed the start: the run's first.
        ctrl.send(Control::MigrationsChecked(1, checked.clone()))
            .await
            .unwrap();
        // Read again, the same: nothing new to say.
        ctrl.send(Control::MigrationsChecked(1, checked))
            .await
            .unwrap();

        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::MigrateDatabase("users-db".into(), tx))
            .await
            .unwrap();
        rx.await.unwrap().expect("migrated");
        assert_eq!(provisioner.calls.load(Ordering::SeqCst), 2);
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop(&ctrl).await;

        let mut states = Vec::new();
        while let Some(item) = out_rx.recv().await {
            if let Some(run_message::Msg::DatabaseState(db)) = item.unwrap().msg {
                states.push((db.state, db.pending_migrations));
            }
        }
        let active = RunUnitState::Active as i32;
        let starting = RunUnitState::Starting as i32;
        let cold = RunUnitState::Inactive as i32;
        assert_eq!(
            states,
            [
                (cold, vec![]),
                (starting, vec![]),
                (active, vec![]),
                (active, vec![added]),
                (starting, vec![]),
                (active, vec![]),
            ]
        );
    }

    #[tokio::test]
    async fn a_read_of_pending_migrations_that_a_later_one_overtook_is_passed_over() {
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            Arc::new(MigrationsFail {
                failures: 0,
                calls: AtomicUsize::new(0),
            }),
        );
        let (mut out_rx, ctrl) = spawn_with_meta(
            infra,
            Arc::new(ManagerReadier),
            meta_with_service_and_db("users", "users-db"),
        );
        ensure_db(&ctrl, "users-db")
            .await
            .expect("database resolves");
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The start's read is the first; asked to read again is the second.
        ctrl.send(Control::CheckMigrations).await.unwrap();
        let migration = |number: u64| RunMigration {
            number,
            ..Default::default()
        };
        // The first finishes after the second was started: what it read has
        // moved on since.
        ctrl.send(Control::MigrationsChecked(
            1,
            vec![("users-db".to_string(), vec![migration(3)])],
        ))
        .await
        .unwrap();
        ctrl.send(Control::MigrationsChecked(
            2,
            vec![("users-db".to_string(), vec![migration(4)])],
        ))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop(&ctrl).await;

        let mut pending = Vec::new();
        while let Some(item) = out_rx.recv().await {
            if let Some(run_message::Msg::DatabaseState(db)) = item.unwrap().msg {
                pending.extend(db.pending_migrations.iter().map(|m| m.number));
            }
        }
        assert_eq!(pending, [4]);
    }

    #[tokio::test]
    async fn a_database_that_is_not_up_has_no_migrations_pending() {
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            Arc::new(MigrationsFail {
                failures: 0,
                calls: AtomicUsize::new(0),
            }),
        );
        let (mut out_rx, ctrl) = spawn_with_meta(
            infra,
            Arc::new(ManagerReadier),
            meta_with_service_and_db("users", "users-db"),
        );
        let added = RunMigration {
            number: 4,
            ..Default::default()
        };
        ctrl.send(Control::MigrationsChecked(
            1,
            vec![("users-db".to_string(), vec![added])],
        ))
        .await
        .unwrap();
        stop(&ctrl).await;
        while let Some(item) = out_rx.recv().await {
            if let Some(run_message::Msg::DatabaseState(db)) = item.unwrap().msg {
                assert!(db.pending_migrations.is_empty(), "{db:?}");
            }
        }
    }

    #[test]
    fn a_failure_is_a_migrations_only_when_it_comes_from_them() {
        use crate::daemon::infra::postgres::setup::SetupError;
        let start_failure = |setup: SetupError| encore_procmgr::ManagerError::ExecFailed {
            unit: encore_procmgr::UnitName::from("sql-db-users"),
            source: encore_procmgr::ExecError::with_source("database users", setup),
        };
        let migration = start_failure(SetupError::Migration {
            database: "users".into(),
            source: encore_migrate::MigrateError::Dirty { version: 3 },
        });
        assert!(failed_migrating(&migration));
        let no_cluster = start_failure(SetupError::InvalidHost("nowhere".into()));
        assert!(!failed_migrating(&no_cluster));
        assert!(!failed_migrating(
            &encore_procmgr::ManagerError::ManagerGone
        ));
    }

    /// Writes `server.py` into a frontend's directory: a stand-in dev server
    /// that listens on its `PORT` until stopped. A frontend is up once its
    /// port accepts connections.
    fn write_dev_server(dir: &std::path::Path) {
        std::fs::write(
            dir.join("server.py"),
            "import os, socket, time\n\
             s = socket.socket()\n\
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
             s.bind(('127.0.0.1', int(os.environ['PORT'])))\n\
             s.listen()\n\
             time.sleep(3600)\n",
        )
        .unwrap();
    }

    /// Writes `hang.py` into a frontend's directory: a stand-in dev server
    /// that never listens. It holds its port meanwhile, bound but not
    /// listening: free, the port could be taken by another test's server,
    /// whose answer to the readiness probe would pass for this one coming up.
    /// The probe tries both loopback addresses, so it holds both.
    fn write_hanging_dev_server(dir: &std::path::Path) {
        std::fs::write(
            dir.join("hang.py"),
            "import os, socket, time\n\
             held = []\n\
             for family, host in ((socket.AF_INET, '127.0.0.1'), (socket.AF_INET6, '::1')):\n\
             \x20   try:\n\
             \x20       held.append(socket.socket(family))\n\
             \x20       held[-1].bind((host, int(os.environ['PORT'])))\n\
             \x20   except OSError:\n\
             \x20       pass\n\
             time.sleep(300)\n",
        )
        .unwrap();
    }

    /// Polls `cond` until it holds or a generous timeout elapses (enough for a
    /// readier's ~100ms simulated startup to run).
    async fn wait_until(cond: impl FnMut() -> bool) {
        wait_until_or(cond, String::new).await;
    }

    /// [`wait_until`], with `report` saying what went on when `cond` never
    /// held.
    async fn wait_until_or(mut cond: impl FnMut() -> bool, report: impl FnOnce() -> String) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("condition not met within timeout\n{}", report());
    }

    /// Sends a test-only reload for `paths` and waits for it to complete.
    async fn reload(ctrl: &mpsc::Sender<Control>, paths: Vec<PathBuf>) {
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Reload(paths, tx)).await.unwrap();
        rx.await.unwrap();
    }

    /// Reports the run's current phase, or `None` if it has ended.
    async fn state_of(ctrl: &mpsc::Sender<Control>) -> Option<State> {
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::State(tx)).await.ok()?;
        rx.await.ok()
    }

    /// Spawns a run over a real on-disk app (NoopProxy, so nothing binds), with
    /// the watcher disabled — reloads are driven directly via `Control::Reload`.
    fn spawn_over_dir(
        dir: PathBuf,
    ) -> (
        mpsc::Receiver<Result<RunMessage, Status>>,
        mpsc::Sender<Control>,
    ) {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir,
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        })
    }

    /// A run handed a parse follows it, and does not parse again: what
    /// `encore check` and a session do with their checkout's. The service
    /// it starts is gone from disk by then, and known all the same.
    #[tokio::test]
    async fn a_run_handed_a_parse_runs_from_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::write(root.join("encore.app.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("users")).unwrap();
        std::fs::write(
            root.join("users/encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let given = Parse::start(
            root.clone(),
            parser::Options {
                watch: false,
                idle: Duration::from_secs(60),
                shutdown: CancellationToken::new(),
            },
        );
        assert_eq!(given.sync().await.unwrap().parse_seq, 1);
        std::fs::remove_dir_all(root.join("users")).unwrap();

        let readier = Arc::new(FakeReadier::new());
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: root.clone(),
            readier: readier.clone(),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: Some(given.clone()),
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: false,
            idle: None,
            fronts_after: 0,
        });
        tokio::spawn(async move { while out_rx.recv().await.is_some() {} });
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.expect("the run took its parse");

        ensure(&ctrl, "users").await.expect("users is known");
        assert_eq!(*readier.units.lock().unwrap(), ["users"]);
        // It parsed nothing of its own, and holds the parse while it lasts.
        assert_eq!(given.current().unwrap().parse_seq, 1);
        stop(&ctrl).await;
        assert!(!given.is_closed());
    }

    /// An app that broke while it was only open is not served from the
    /// metadata it had before: serving takes the source as it is now.
    #[tokio::test]
    async fn an_app_broken_while_open_is_not_served() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.ts");
        std::fs::write(
            &file,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"uploads\");\n",
        )
        .unwrap();
        let (mut out_rx, ctrl) = spawn_over_dir(dir.path().to_path_buf());
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Open(tx)).await.unwrap();
        rx.await.expect("opened");

        // Broken with no client attached: noted, not parsed.
        std::fs::write(
            &file,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"uploads\");\n\
             export const b = new Bucket(\"uploads\");\n",
        )
        .unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Watched(vec![file], tx)).await.unwrap();
        rx.await.unwrap();

        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Serve(tx)).await.unwrap();
        assert!(rx.await.is_err(), "served an app that does not parse");
        let mut output = String::new();
        while let Some(item) = out_rx.recv().await {
            if let Some(run_message::Msg::Output(o)) = item.unwrap().msg {
                output.push_str(&String::from_utf8_lossy(&o.stdout));
                output.push_str(&String::from_utf8_lossy(&o.stderr));
            }
        }
        assert!(
            output.contains("the application has 1 error(s)"),
            "{output}"
        );
        assert!(!output.contains("==> running"), "{output}");
    }

    #[tokio::test]
    async fn reload_keeps_the_run_alive_on_a_parse_error() {
        let dir = std::env::temp_dir().join(format!("encore_reload_err_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.ts");
        std::fs::write(
            &file,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"uploads\");\n",
        )
        .unwrap();

        let (mut out_rx, ctrl) = spawn_over_dir(dir.clone());
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();

        // Introduce a duplicate bucket — a parse error.
        std::fs::write(
            &file,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"uploads\");\n\
             export const b = new Bucket(\"uploads\");\n",
        )
        .unwrap();
        reload(&ctrl, vec![file]).await;

        // The run reported the error but stayed up.
        assert_eq!(state_of(&ctrl).await, Some(State::Running));

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;

        let mut reloads = Vec::new();
        let mut problems = Vec::new();
        while let Some(item) = out_rx.recv().await {
            match item.unwrap().msg {
                Some(run_message::Msg::Reload(r)) => reloads.push(r),
                Some(run_message::Msg::Problem(p)) => problems.push(p),
                _ => {}
            }
        }

        // The reload is bracketed, so a client can show it as one piece: what
        // changed, then how it came out.
        let [began, ended] = &reloads[..] else {
            panic!("expected a reload's two halves, got {reloads:?}");
        };
        assert_eq!((began.id, began.ended), (ended.id, false));
        assert_eq!(began.paths, ["a.ts"], "paths are relative to the app root");
        assert!(ended.ended);
        assert_eq!(ended.errors, 1);

        // And the error is a problem, which stays open until it is fixed.
        let [problem] = &problems[..] else {
            panic!("expected one problem, got {problems:?}");
        };
        assert_eq!(problem.id, PARSE_PROBLEM);
        assert_eq!(problem.kind, RunProblemKind::Parse as i32);
        assert!(problem.previous_build);
        assert!(problem.detail.contains("uploads"), "{}", problem.detail);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// While the source doesn't parse, the run says why, so that what asks
    /// for its metadata isn't handed the last good version as current.
    #[tokio::test]
    async fn a_parse_error_is_kept_until_the_source_parses_again() {
        let dir = std::env::temp_dir().join(format!("encore_parse_err_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.ts");
        let good = "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
                    export const a = new Bucket(\"uploads\");\n";
        std::fs::write(&file, good).unwrap();

        let (_out_rx, ctrl) = spawn_over_dir(dir.clone());
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        let parse_error = || async {
            let (tx, rx) = oneshot::channel();
            ctrl.send(Control::ParseError(tx)).await.unwrap();
            rx.await.unwrap()
        };
        assert_eq!(parse_error().await, None);

        std::fs::write(
            &file,
            format!("{good}export const b = new Bucket(\"uploads\");\n"),
        )
        .unwrap();
        reload(&ctrl, vec![file.clone()]).await;
        let error = parse_error().await.expect("the source doesn't parse");
        assert!(error.contains("uploads"), "{error}");
        assert!(!error.contains('\x1b'), "rendered without color: {error:?}");

        std::fs::write(&file, good).unwrap();
        reload(&ctrl, vec![file]).await;
        assert_eq!(parse_error().await, None);

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A gateway whose CORS is off and which says nothing of its CSRF check
    /// refuses every cross-origin write, which the run warns of once.
    #[tokio::test]
    async fn a_gateway_with_cors_off_and_no_csrf_setting_is_warned_about_at_start() {
        let dir = std::env::temp_dir().join(format!("encore_csrf_warn_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let gateway = |name: &str, config: &str| {
            let path = dir.join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(
                path.join("encore.gateway.json"),
                format!(r#"{{ "name": "{name}", {config} }}"#),
            )
            .unwrap();
        };
        gateway("bare", r#""cors": false"#);
        gateway(
            "listed",
            r#""cors": false, "csrf": { "trusted_origins": ["https://app.example.com"] }"#,
        );
        gateway("kept", r#""cors": false, "csrf": {}"#);
        gateway("off", r#""cors": false, "csrf": false"#);
        gateway("corsed", r#""cors": {}"#);
        std::fs::write(dir.join("encore.app.json"), r#"{ "id": "shop" }"#).unwrap();

        let (mut out_rx, ctrl) = spawn_over_dir(dir.clone());
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        let mut warnings = Vec::new();
        while let Ok(item) = out_rx.try_recv() {
            if let Some(run_message::Msg::Diagnostic(d)) = item.unwrap().msg
                && d.summary.contains("cross-origin")
            {
                assert!(d.warning && !d.fatal, "{d:?}");
                warnings.push(d);
            }
        }
        let [warning] = warnings.as_slice() else {
            panic!("one warning: {warnings:#?}");
        };
        assert_eq!(
            warning.summary,
            "gateway bare: cross-origin POST, PUT, PATCH and DELETE requests are refused"
        );
        assert!(
            warning.rendered.contains(
                &std::path::Path::new("bare")
                    .join("encore.gateway.json")
                    .display()
                    .to_string()
            ),
            "{}",
            warning.rendered
        );
        assert!(
            warning.rendered.contains("csrf.trusted_origins"),
            "{}",
            warning.rendered
        );
        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A policy a subject breaks is reported beside the parse, which it
    /// doesn't fail, and the report is sent again, empty, once it holds.
    #[tokio::test]
    async fn a_broken_policy_is_reported_without_failing_the_parse() {
        let dir = std::env::temp_dir().join(format!("encore_policy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let svc = dir.join("users");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript" }"#,
        )
        .unwrap();
        let manifest = dir.join("encore.app.json");
        let policy = |require: &str| {
            format!(
                r#"{{ "id": "shop", "policies": [{{ "name": "no-users", "subjects": ["service"],
                      "require": "{require}", "message": "{{self.name}} is not allowed" }}] }}"#
            )
        };
        std::fs::write(&manifest, policy("self.name != 'users'")).unwrap();

        let (mut out_rx, ctrl) = spawn_over_dir(dir.clone());
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        let parse_error = || async {
            let (tx, rx) = oneshot::channel();
            ctrl.send(Control::ParseError(tx)).await.unwrap();
            rx.await.unwrap()
        };
        let policy_report = || async {
            let (tx, rx) = oneshot::channel();
            ctrl.send(Control::PolicyReport(tx)).await.unwrap();
            rx.await.unwrap()
        };
        assert_eq!(parse_error().await, None, "the parse is clean");
        let report: RunPolicyReport = policy_report().await;
        assert_eq!(report.policies, 1);
        let [finding] = report.findings.as_slice() else {
            panic!("one finding: {report:#?}");
        };
        assert!(finding.blocking);
        assert_eq!(finding.policy, "no-users");
        assert_eq!(finding.subject, "service:users");
        assert_eq!(finding.message, "users is not allowed");
        // Relative to the app root, spelled as this platform does.
        assert_eq!(
            finding.file,
            std::path::Path::new("users")
                .join("encore.service.json")
                .to_string_lossy()
        );
        assert_eq!(finding.line, 1);
        assert!(
            finding
                .rendered
                .contains("policy violation in `no-users`: users is not allowed")
        );

        // Reported as its own event, once.
        let mut reports = Vec::new();
        while let Ok(item) = out_rx.try_recv() {
            if let Some(run_message::Msg::PolicyReport(r)) = item.unwrap().msg {
                reports.push(r);
            }
        }
        assert_eq!(reports, [report]);

        std::fs::write(&manifest, policy("true")).unwrap();
        reload(&ctrl, vec![manifest.clone()]).await;
        let report: RunPolicyReport = policy_report().await;
        assert!(report.findings.is_empty(), "{report:#?}");
        let mut cleared = false;
        while let Ok(item) = out_rx.try_recv() {
            if let Some(run_message::Msg::PolicyReport(r)) = item.unwrap().msg {
                cleared = r.findings.is_empty();
            }
        }
        assert!(cleared, "an empty report clears the findings");

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Writes a one-service app whose source can be edited to change the
    /// service's fingerprint, and returns its root and that source file.
    fn reloadable_app(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("encore_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let svc = dir.join("users");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let api = svc.join("api.ts");
        std::fs::write(
            &api,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const avatars = new Bucket(\"avatars\");\n",
        )
        .unwrap();
        (dir, api)
    }

    /// Edits the app's source so the service's build changes.
    fn edit(api: &std::path::Path) {
        std::fs::write(
            api,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const avatars = new Bucket(\"avatars\", { versioned: true });\n",
        )
        .unwrap();
    }

    /// Starts a run of the app at `dir` with `users` in its service set, parses
    /// it, and waits for the service to be up.
    async fn running_app(
        dir: &std::path::Path,
        readier: Arc<FakeReadier>,
    ) -> (Arc<Mutex<String>>, mpsc::Sender<Control>) {
        running_app_following(dir, readier, None).await
    }

    /// [`running_app`], following `parse` if given rather than a parse of
    /// its own.
    async fn running_app_following(
        dir: &std::path::Path,
        readier: Arc<FakeReadier>,
        parse: Option<Arc<Parse>>,
    ) -> (Arc<Mutex<String>>, mpsc::Sender<Control>) {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let expr = svcset::parse("users", &HashMap::new()).unwrap();
        let (out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            sampling: Default::default(),
            infra,
            app_root: dir.to_path_buf(),
            readier,
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse,
            service_set: Some(expr),
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });
        let (output, _drainer) = drain_into(out_rx);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
        {
            let output = output.clone();
            wait_until(move || output.lock().unwrap().contains("started service users")).await;
        }
        (output, ctrl)
    }

    /// Two runs following one parse each take a change it parses — once,
    /// for both — and each marks its running service stale. Neither parses
    /// anything itself.
    #[tokio::test]
    async fn runs_following_one_parse_each_take_its_revision() {
        let (dir, api) = reloadable_app("sharedparse");
        let parse = Parse::start(
            dir.clone(),
            parser::Options {
                watch: false,
                idle: Duration::from_secs(60),
                shutdown: CancellationToken::new(),
            },
        );
        let (first, first_ctrl) =
            running_app_following(&dir, Arc::new(FakeReadier::new()), Some(parse.clone())).await;
        let (second, second_ctrl) =
            running_app_following(&dir, Arc::new(FakeReadier::new()), Some(parse.clone())).await;
        assert_eq!(
            parse.current().unwrap().parse_seq,
            1,
            "parsed once for both"
        );

        // As the watcher would deliver it: each run keeps a service up, so
        // the parse parses it at once.
        edit(&api);
        parse
            .changed(crate::daemon::parser::watch::ChangeBatch {
                paths: vec![api.clone()],
                ..Default::default()
            })
            .await;
        for output in [&first, &second] {
            let output = output.clone();
            wait_until(move || {
                output
                    .lock()
                    .unwrap()
                    .contains("reloaded: 1 running service(s) are stale")
            })
            .await;
        }
        assert_eq!(
            parse.current().unwrap().parse_seq,
            2,
            "the change parsed once"
        );

        for ctrl in [first_ctrl, second_ctrl] {
            stop(&ctrl).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_rebuild_comes_up_beside_the_running_build_and_then_takes_over() {
        let (dir, api) = reloadable_app("bluegreen");
        let readier = Arc::new(FakeReadier::new());
        let (output, ctrl) = running_app(&dir, readier.clone()).await;
        let before = ensure(&ctrl, "users").await.unwrap();

        edit(&api);
        reload(&ctrl, vec![api]).await;
        // The reload has been applied, but the new build is still coming up
        // (the fake takes 100ms): requests are still answered, by the old one.
        let during = ensure(&ctrl, "users").await.unwrap();
        assert_eq!(during.addr, before.addr);

        {
            let output = output.clone();
            wait_until(move || {
                output
                    .lock()
                    .unwrap()
                    .matches("started service users")
                    .count()
                    >= 2
            })
            .await;
        }
        let after = ensure(&ctrl, "users").await.unwrap();
        assert_ne!(
            after.addr, before.addr,
            "the service switched to the new build"
        );
        // The new build was another instance of the unit, started without
        // stopping the first.
        assert_eq!(*readier.units.lock().unwrap(), ["users", "users"]);
        assert_distinct(&readier.instances.lock().unwrap());

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_rebuild_replaced_before_it_came_up_is_not_taken_for_its_replacement() {
        let (dir, api) = reloadable_app("bluegreen_stale");
        // The first rebuild (the second start) is replaced while it is coming
        // up, and reports afterwards that it did not.
        let readier = Arc::new(FakeReadier {
            fail_slowly: Some(1),
            ..FakeReadier::new()
        });
        let (output, ctrl) = running_app(&dir, readier.clone()).await;
        let before = ensure(&ctrl, "users").await.unwrap();

        edit(&api);
        reload(&ctrl, vec![api.clone()]).await;
        std::fs::write(
            &api,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const avatars = new Bucket(\"avatars\", { versioned: false });\n",
        )
        .unwrap();
        reload(&ctrl, vec![api]).await;

        {
            let output = output.clone();
            wait_until(move || {
                output
                    .lock()
                    .unwrap()
                    .matches("started service users")
                    .count()
                    >= 2
            })
            .await;
        }
        // Each new build is an instance of its own of the service's unit.
        assert_eq!(*readier.units.lock().unwrap(), ["users", "users", "users"]);
        assert_distinct(&readier.instances.lock().unwrap());
        let after = ensure(&ctrl, "users").await.unwrap();
        assert_ne!(
            after.addr, before.addr,
            "the service switched to the second rebuild"
        );
        assert!(!output.lock().unwrap().contains("keeps serving"));

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_rebuild_that_fails_leaves_the_running_build_in_place() {
        let (dir, api) = reloadable_app("bluegreen_fail");
        // The first start works; every one after it fails.
        let readier = Arc::new(FakeReadier::failing_after(1));
        let (output, ctrl) = running_app(&dir, readier.clone()).await;
        let before = ensure(&ctrl, "users").await.unwrap();

        edit(&api);
        reload(&ctrl, vec![api.clone()]).await;
        {
            let output = output.clone();
            wait_until(move || {
                output
                    .lock()
                    .unwrap()
                    .contains("the previous build of users keeps serving")
            })
            .await;
        }
        // Nothing was taken down: the same instance answers.
        let after = ensure(&ctrl, "users").await.unwrap();
        assert_eq!(after.addr, before.addr);
        assert_eq!(readier.count.load(Ordering::SeqCst), 2, "no retry storm");

        // Retrying from the Errors view rebuilds it, without a file having to
        // change.
        ctrl.send(Control::Command(RunCommand {
            cmd: Some(run_command::Cmd::Retry(crate::daemon::pb::RunRetry {
                unit: "users".to_string(),
            })),
        }))
        .await
        .unwrap();
        {
            let readier = readier.clone();
            wait_until(move || readier.count.load(Ordering::SeqCst) == 3).await;
        }

        // The next save tries again, each attempt an instance of its own.
        std::fs::write(
            &api,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const avatars = new Bucket(\"avatars\", { versioned: false });\n",
        )
        .unwrap();
        reload(&ctrl, vec![api]).await;
        {
            let readier = readier.clone();
            wait_until(move || readier.count.load(Ordering::SeqCst) == 4).await;
        }
        assert_eq!(
            *readier.units.lock().unwrap(),
            ["users", "users", "users", "users"]
        );
        assert_distinct(&readier.instances.lock().unwrap());

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Metadata for an app where `email` subscribes to `order-created`.
    fn meta_with_subscriber() -> AppProto {
        use encore_lib::metapb::{PubSubSubscription, PubSubSubscriptionDef, PubSubTopic};
        let mut meta = meta_with_service("email");
        let resources = meta.data.resources.as_mut().unwrap();
        resources.pubsub_topics.insert(
            "order-created".to_string(),
            PubSubTopic {
                name: "order-created".to_string(),
                ..Default::default()
            },
        );
        resources.pubsub_subscriptions.insert(
            "order-created.send-receipt".to_string(),
            PubSubSubscription {
                topic: "order-created".to_string(),
                name: "send-receipt".to_string(),
                def: Some(PubSubSubscriptionDef {
                    service_name: "email".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        meta
    }

    #[tokio::test]
    async fn a_delivery_starts_a_subscriber_that_is_not_running() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier::new());
        let (out_rx, ctrl) = spawn_with_meta(infra, readier.clone(), meta_with_subscriber());
        let (output, _drainer) = drain_into(out_rx);
        let started =
            |output: &Arc<Mutex<String>>| output.lock().unwrap().contains("started service email");

        let delivery = |topic: &str, channel: &str| {
            Control::Broker(encore_infra_emu::nsq::Event::Waiting {
                topic: topic.into(),
                channel: channel.into(),
            })
        };
        // A message on some other topic is nobody's business here.
        ctrl.send(delivery("order-shipped", "send-receipt"))
            .await
            .unwrap();
        // One on `order-created` is: `email` is cold, and now it is needed.
        ctrl.send(delivery("order-created", "send-receipt"))
            .await
            .unwrap();
        {
            let output = output.clone();
            wait_until(move || started(&output)).await;
        }
        assert_eq!(*readier.units.lock().unwrap(), ["email"]);

        // It is up now; further deliveries start nothing.
        ctrl.send(delivery("order-created", "send-receipt"))
            .await
            .unwrap();
        assert_eq!(state_of(&ctrl).await, Some(State::Running));
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
    }

    #[tokio::test]
    async fn what_the_broker_reports_reaches_the_run_in_order_but_publishes() {
        use encore_infra_emu::nsq::{Event, Outcome};
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
        let sink = broker_sink(ctrl_tx.downgrade());
        sink(Event::Published {
            topic: "order-created".into(),
            id: "0000000000000001".into(),
            key: None,
            size: 2,
            channels: vec!["send-receipt".into()],
        })
        .await;
        let attempt = |ended: bool| {
            let (topic, channel, id) = (
                "order-created".into(),
                "send-receipt".into(),
                "0000000000000001".into(),
            );
            if ended {
                Event::AttemptEnded {
                    topic,
                    channel,
                    id,
                    key: None,
                    attempt: 1,
                    outcome: Outcome::Acked,
                    next: encore_infra_emu::nsq::DeliveryState::Acked,
                    due_unix_ns: None,
                }
            } else {
                Event::AttemptStarted {
                    topic,
                    channel,
                    id,
                    key: None,
                    attempt: 1,
                }
            }
        };
        sink(attempt(false)).await;
        sink(attempt(true)).await;
        let mut got = Vec::new();
        for _ in 0..2 {
            match tokio::time::timeout(Duration::from_secs(1), ctrl_rx.recv()).await {
                Ok(Some(Control::Broker(event))) => got.push(event),
                _ => panic!("expected a broker event"),
            }
        }
        assert!(matches!(got[0], Event::AttemptStarted { .. }));
        assert!(matches!(got[1], Event::AttemptEnded { .. }));
        // The publish was not passed on.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), ctrl_rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_delivery_is_shown_as_a_request_to_its_subscriber() {
        use encore_infra_emu::nsq::{DeliveryState, Event, Outcome};
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier::new());
        let (out_rx, ctrl) = spawn_with_meta(infra, readier.clone(), meta_with_subscriber());
        let (output, _drainer) = drain_into(out_rx);
        let (topic, channel, id) = ("order-created", "send-receipt", "0000000000000007");
        ctrl.send(Control::Broker(Event::AttemptStarted {
            topic: topic.into(),
            channel: channel.into(),
            id: id.into(),
            key: Some("m-1".into()),
            attempt: 3,
        }))
        .await
        .unwrap();
        ctrl.send(Control::Broker(Event::AttemptEnded {
            topic: topic.into(),
            channel: channel.into(),
            id: id.into(),
            key: Some("m-1".into()),
            attempt: 3,
            outcome: Outcome::Failed,
            next: DeliveryState::Dead,
            due_unix_ns: None,
        }))
        .await
        .unwrap();
        {
            let output = output.clone();
            wait_until(move || output.lock().unwrap().contains("dead letter")).await;
        }
        let said = output.lock().unwrap().clone();
        assert!(
            said.contains("order-created → send-receipt: message m-1 is a dead letter after 3"),
            "{said}"
        );

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
    }

    #[tokio::test]
    async fn a_delivery_whose_end_was_missed_is_let_go() {
        use encore_infra_emu::nsq::Event;
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(FakeReadier::new());
        let (mut out_rx, ctrl) = spawn_with_meta_and_idle(
            infra,
            readier,
            meta_with_subscriber(),
            Some(Duration::from_millis(200)),
        );
        // Started, and its end never heard of: the session is not serving
        // the broker, so nothing of it is in flight.
        ctrl.send(Control::Broker(Event::AttemptStarted {
            topic: "order-created".into(),
            channel: "send-receipt".into(),
            id: "0000000000000009".into(),
            key: None,
            attempt: 1,
        }))
        .await
        .unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let Some(Ok(msg)) = out_rx.recv().await else {
                    panic!("the run ended");
                };
                if let Some(run_message::Msg::RequestEnded(ended)) = msg.msg {
                    break ended;
                }
            }
        })
        .await
        .expect("the delivery was let go");
        assert_eq!(ended.id, FIRST_DELIVERY_ID);
        assert_eq!(ended.status, 0, "ended as interrupted");

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
    }

    #[test]
    fn a_start_cause_survives_the_trip_through_the_process_manager() {
        let held = StartCause::decode(&StartCause::Request(42).encode());
        assert_eq!((held.request_id, held.text.as_str()), (Some(42), ""));
        let warm = StartCause::decode(&StartCause::other("warm").encode());
        assert_eq!((warm.request_id, warm.text.as_str()), (None, "warm"));
        // procmgr's own words for a dependency pass through as text.
        let needed = StartCause::decode("needed by orders");
        assert_eq!(
            (needed.request_id, needed.text.as_str()),
            (None, "needed by orders")
        );
    }

    fn change(
        old: UnitState,
        new: UnitState,
        exit: Option<(ExitReason, Option<i32>)>,
    ) -> encore_procmgr::UnitStateChanged {
        encore_procmgr::UnitStateChanged {
            seq: 0,
            unit: UnitName::from("billing"),
            instance: encore_procmgr::InstanceId(1),
            generation: 0,
            old,
            new,
            cause: None,
            exit: exit.map(|(reason, code)| encore_procmgr::ExitInfo {
                code,
                reason,
                at: std::time::SystemTime::now(),
            }),
            timestamp: std::time::SystemTime::now(),
        }
    }

    fn tail(lines: &[&str]) -> VecDeque<String> {
        lines.iter().map(|l| l.to_string()).collect()
    }

    /// Appends `line` to the process log file at `path`, as a process
    /// printing it on stdout.
    fn print(path: &std::path::Path, line: &str) {
        use encore_log_files::{self as log_files, Stream};

        use std::io::Write;

        let mut buf = Vec::new();
        let now = std::time::SystemTime::now();
        log_files::format_line(&mut buf, now, Stream::Stdout, false, line.as_bytes());
        // Append rather than rewrite: the follower reads a file truncated in
        // place again from its start, so a rewrite can repeat earlier lines.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(&buf)
            .unwrap();
    }

    /// What a unit printed while it started comes before the state that ends
    /// its startup, so the startup holds its lines.
    #[tokio::test]
    async fn a_startups_lines_come_before_its_end() {
        let (out, mut out_rx) = mpsc::channel(64);
        let tails = Tails::default();
        let logs = RunLogs::start(out.clone(), tails.clone()).unwrap();
        let (events_tx, events) = mpsc::channel(8);
        let forward = tokio::spawn(forward_events(
            events,
            out,
            resources::shared_outputs(),
            UnitFacts::default(),
            logs.sync(),
            tails,
            mpsc::channel::<Control>(1).0.downgrade(),
        ));
        let path = logs.process_logs().path(&UnitName::from("billing"));
        let mut seen = Vec::new();
        for (n, end) in [RunUnitState::Active, RunUnitState::Inactive]
            .into_iter()
            .enumerate()
        {
            let starting = change(UnitState::Inactive, UnitState::Starting, None);
            events_tx
                .send(SupervisorEvent::UnitStateChanged(starting))
                .await
                .unwrap();
            print(&path, &format!("listening {n}"));
            let state = match end {
                RunUnitState::Active => UnitState::Active,
                _ => UnitState::Inactive,
            };
            let ended = change(UnitState::Starting, state, None);
            events_tx
                .send(SupervisorEvent::UnitStateChanged(ended))
                .await
                .unwrap();
            // The end is forwarded before the next start's line is printed.
            loop {
                match out_rx.recv().await.unwrap().unwrap().msg {
                    Some(run_message::Msg::Output(o)) => {
                        seen.push(String::from_utf8_lossy(&o.stdout).trim().to_string());
                    }
                    Some(run_message::Msg::ServiceState(s)) => {
                        seen.push(s.state().as_str_name().to_string());
                        if s.state() == end {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        drop(events_tx);
        forward.await.unwrap();
        logs.shutdown(Duration::from_secs(5)).await;
        assert_eq!(
            seen,
            [
                "RUN_UNIT_STATE_STARTING",
                "listening 0",
                "RUN_UNIT_STATE_ACTIVE",
                "RUN_UNIT_STATE_STARTING",
                "listening 1",
                "RUN_UNIT_STATE_INACTIVE",
            ]
        );
    }

    /// How a unit's process last ended, as the next state a service in
    /// `out_rx` is told in says: its reason and exit code.
    async fn next_exit(
        out_rx: &mut mpsc::Receiver<Result<RunMessage, tonic::Status>>,
    ) -> Option<(i32, Option<i32>)> {
        let s = next_service_state(out_rx).await;
        s.last_exit.map(|e| (e.reason, e.code))
    }

    /// The next state a service in `out_rx` is told in.
    async fn next_service_state(
        out_rx: &mut mpsc::Receiver<Result<RunMessage, tonic::Status>>,
    ) -> RunServiceState {
        loop {
            let msg = out_rx.recv().await.unwrap().unwrap().msg;
            if let Some(run_message::Msg::ServiceState(s)) = msg {
                return s;
            }
        }
    }

    /// Each time a service sets out to come up is a start, a new build
    /// replacing another still on its way up included.
    #[tokio::test]
    async fn each_time_a_service_sets_out_is_a_start() {
        let (out, mut out_rx) = mpsc::channel(64);
        let tails = Tails::default();
        let logs = RunLogs::start(out.clone(), tails.clone()).unwrap();
        let facts = UnitFacts::default();
        let (events_tx, events) = mpsc::channel(8);
        let forward = tokio::spawn(forward_events(
            events,
            out,
            resources::shared_outputs(),
            facts.clone(),
            logs.sync(),
            tails,
            mpsc::channel::<Control>(1).0.downgrade(),
        ));
        let mut told = Vec::new();
        for (instance, old, new) in [
            (1, UnitState::Inactive, UnitState::Building),
            (1, UnitState::Building, UnitState::Starting),
            (1, UnitState::Starting, UnitState::Active),
            // A rebuild comes up beside it, as another instance…
            (2, UnitState::Inactive, UnitState::Building),
            // …and is replaced, before it is up, by a third.
            (2, UnitState::Building, UnitState::Inactive),
            (3, UnitState::Inactive, UnitState::Building),
        ] {
            facts.lock().unwrap().instances.insert(
                InstanceId(instance),
                UnitFact {
                    replacing: instance != 1,
                    ..Default::default()
                },
            );
            let mut c = change(old, new, None);
            c.instance = InstanceId(instance);
            events_tx
                .send(SupervisorEvent::UnitStateChanged(c))
                .await
                .unwrap();
            // A new build being discarded is not told of.
            if new != UnitState::Inactive {
                told.push(next_service_state(&mut out_rx).await.starts);
            }
        }
        assert_eq!(told, [1, 1, 1, 2, 3]);

        drop(events_tx);
        forward.await.unwrap();
        logs.shutdown(Duration::from_secs(5)).await;
    }

    /// A build's binary goes with it: once its instance is down, or once it
    /// turns out never to run.
    #[test]
    fn an_instance_that_is_forgotten_takes_its_binary_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let facts = UnitFacts::default();
        for (instance, file) in [(1, "service-1"), (2, "service-2")] {
            let binary = dir.path().join(file);
            std::fs::write(&binary, "").unwrap();
            facts.lock().unwrap().instances.insert(
                InstanceId(instance),
                UnitFact {
                    binary: Some(binary),
                    ..Default::default()
                },
            );
        }
        forget_instance(&facts, InstanceId(1));
        assert!(!dir.path().join("service-1").exists());
        assert!(dir.path().join("service-2").exists());
        // Gone already, or never built: nothing to remove, and no harm.
        std::fs::remove_file(dir.path().join("service-2")).unwrap();
        forget_instance(&facts, InstanceId(2));
        assert!(facts.lock().unwrap().instances.is_empty());
    }

    /// What is known of an instance stopped before its start reached the
    /// process manager is forgotten once the manager refuses that start: it
    /// never runs, and nothing is told of it. One that ran is left for its
    /// going down to have forgotten.
    #[tokio::test]
    async fn an_instance_stopped_before_its_start_arrived_is_forgotten() {
        let logs = tempfile::tempdir().unwrap();
        let mut unit =
            encore_procmgr::Unit::new("users", encore_procmgr::CommandSpec::new("sleep", ["30"]));
        unit.exclusive = false;
        let manager = Manager::new(
            [(unit.name.clone(), unit)].into_iter().collect(),
            encore_procmgr::ProcessLogs::new(logs.path()),
        );
        let facts = UnitFacts::default();
        let (early, ran) = (manager.instance_id(), manager.instance_id());
        for instance in [early, ran] {
            facts
                .lock()
                .unwrap()
                .instances
                .insert(instance, UnitFact::default());
        }

        let forgetting = tokio::spawn(forget_if_withdrawn(
            manager.begin_stop_instance(early).await.unwrap(),
            early,
            facts.clone(),
        ));
        assert!(manager.start_instance("users", early, None).await.is_err());
        forgetting.await.unwrap();
        assert!(!facts.lock().unwrap().instances.contains_key(&early));

        manager.start_instance("users", ran, None).await.unwrap();
        forget_if_withdrawn(
            manager.begin_stop_instance(ran).await.unwrap(),
            ran,
            facts.clone(),
        )
        .await;
        assert!(facts.lock().unwrap().instances.contains_key(&ran));
        manager.shutdown().await.unwrap();
    }

    /// What is known of an instance is forgotten once it is down and that is
    /// told: starts that fail, again and again, leave nothing behind.
    #[tokio::test]
    async fn an_instance_that_is_down_is_forgotten() {
        let (out, mut out_rx) = mpsc::channel(64);
        let tails = Tails::default();
        let logs = RunLogs::start(out.clone(), tails.clone()).unwrap();
        let facts = UnitFacts::default();
        let (events_tx, events) = mpsc::channel(8);
        let forward = tokio::spawn(forward_events(
            events,
            out,
            resources::shared_outputs(),
            facts.clone(),
            logs.sync(),
            tails,
            mpsc::channel::<Control>(1).0.downgrade(),
        ));
        for instance in 1..=3 {
            facts
                .lock()
                .unwrap()
                .instances
                .insert(InstanceId(instance), UnitFact::default());
            for (old, new) in [
                (UnitState::Inactive, UnitState::Starting),
                (UnitState::Starting, UnitState::Failed),
            ] {
                let mut c = change(old, new, None);
                c.instance = InstanceId(instance);
                events_tx
                    .send(SupervisorEvent::UnitStateChanged(c))
                    .await
                    .unwrap();
                next_service_state(&mut out_rx).await;
            }
        }
        assert!(facts.lock().unwrap().instances.is_empty());

        drop(events_tx);
        forward.await.unwrap();
        logs.shutdown(Duration::from_secs(5)).await;
    }

    /// A unit going down is told with how its process ended: as the process
    /// manager says, or, when it says nothing, stopped by the daemon. An exit
    /// is never told of a later unit of the same name.
    #[tokio::test]
    async fn a_unit_going_down_is_told_how_it_ended() {
        let (out, mut out_rx) = mpsc::channel(64);
        let tails = Tails::default();
        let logs = RunLogs::start(out.clone(), tails.clone()).unwrap();
        let facts = UnitFacts::default();
        let (events_tx, events) = mpsc::channel(8);
        let forward = tokio::spawn(forward_events(
            events,
            out,
            resources::shared_outputs(),
            facts.clone(),
            logs.sync(),
            tails,
            mpsc::channel::<Control>(1).0.downgrade(),
        ));
        let send = |event| {
            let events_tx = events_tx.clone();
            async move { events_tx.send(event).await.unwrap() }
        };
        let changed = |old, new, exit| SupervisorEvent::UnitStateChanged(change(old, new, exit));
        let exited = |code| {
            SupervisorEvent::ProcessExited(encore_procmgr::ProcessExitedEvent {
                seq: 0,
                unit: UnitName::from("billing"),
                instance: encore_procmgr::InstanceId(1),
                generation: 0,
                status: Some(code),
                reason: ExitReason::Exited,
                timestamp: std::time::SystemTime::now(),
            })
        };
        let exited_with = |code| Some((RunExitReason::Exited as i32, Some(code)));
        let stopped = Some((RunExitReason::Stopped as i32, None));

        // It exits on its own: as it exited.
        send(exited(3)).await;
        send(changed(UnitState::Active, UnitState::Inactive, None)).await;
        assert_eq!(next_exit(&mut out_rx).await, exited_with(3));

        // Up again and then down with nothing said of its process: stopped.
        send(changed(UnitState::Inactive, UnitState::Starting, None)).await;
        assert_eq!(next_exit(&mut out_rx).await, None);
        send(changed(UnitState::Starting, UnitState::Inactive, None)).await;
        assert_eq!(next_exit(&mut out_rx).await, stopped);

        // A retired instance's exit is not the service's to tell, and does
        // not outlive it: the next instance fails as it failed.
        facts.lock().unwrap().instances.insert(
            InstanceId(1),
            UnitFact {
                retired: true,
                ..Default::default()
            },
        );
        send(exited(4)).await;
        send(changed(UnitState::Active, UnitState::Inactive, None)).await;
        // Told nothing of it, so wait on another service's state, which comes
        // after.
        let mut orders = change(UnitState::Inactive, UnitState::Starting, None);
        orders.unit = UnitName::from("orders");
        orders.instance = InstanceId(9);
        send(SupervisorEvent::UnitStateChanged(orders)).await;
        assert_eq!(next_exit(&mut out_rx).await, None);
        let next = |old, new, exit| {
            let mut c = change(old, new, exit);
            c.instance = InstanceId(2);
            SupervisorEvent::UnitStateChanged(c)
        };
        send(next(UnitState::Inactive, UnitState::Starting, None)).await;
        assert_eq!(next_exit(&mut out_rx).await, None);
        send(next(
            UnitState::Starting,
            UnitState::Failed,
            Some((ExitReason::StartFailed, None)),
        ))
        .await;
        assert_eq!(
            next_exit(&mut out_rx).await,
            Some((RunExitReason::StartFailed as i32, None))
        );

        drop(events_tx);
        forward.await.unwrap();
        logs.shutdown(Duration::from_secs(5)).await;
    }

    /// What a run says as it is torn down reaches a reader that reads, and
    /// is given up on for one that holds the stream without reading, so that
    /// the stopped run does not wait on it forever.
    #[tokio::test]
    async fn teardown_output_gives_up_on_a_reader_that_does_not_read() {
        let (tx, mut out_rx) = mpsc::channel(1);
        let out = OutputSink::new(tx);
        out.status("serving").await;

        // The channel is full and nothing reads it.
        tokio::time::timeout(TEARDOWN_SEND * 10, out.closing().status("==> stopped"))
            .await
            .expect("a teardown message waits no longer than TEARDOWN_SEND");
        let text = |msg: Option<Result<RunMessage, Status>>| match msg.unwrap().unwrap().msg {
            Some(run_message::Msg::Output(out)) => String::from_utf8(out.stdout).unwrap(),
            other => panic!("expected output, got {other:?}"),
        };
        assert_eq!(text(out_rx.recv().await), "serving\n");
        assert!(out_rx.try_recv().is_err(), "the unread message was dropped");

        // With room, a teardown message is delivered.
        out.closing().status("==> stopped").await;
        assert_eq!(text(out_rx.recv().await), "==> stopped\n");
    }

    fn started(id: u64) -> ProxyRequestEvent {
        ProxyRequestEvent::Started {
            id,
            trace_id: String::new(),
            span_id: String::new(),
            parent_span_id: String::new(),
            method: "GET".into(),
            path: "/billing/".into(),
            service: "billing".into(),
            cron: false,
            test: String::new(),
        }
    }

    fn ended(id: u64) -> ProxyRequestEvent {
        ProxyRequestEvent::Ended {
            id,
            status: 200,
            duration_ms: 1,
            held_ms: 0,
            error: false,
        }
    }

    /// A request feed that falls behind leaves whole requests out of it, and
    /// never what is left of one it has the start of, while the requests in
    /// flight are counted all the same.
    #[tokio::test]
    async fn a_feed_that_is_behind_leaves_whole_requests_out() {
        // Nothing reads the output until every request has been reported, so
        // the feed falls behind.
        let (tx, mut out_rx) = mpsc::channel(1);
        let activity = Activity::default();
        let (events_tx, events) = mpsc::channel(PROXY_EVENTS);
        let forward = tokio::spawn(forward_requests(
            events,
            OutputSink::new(tx),
            activity.clone(),
            LogSync::default(),
        ));
        let in_flight = |want: u32| {
            let activity = activity.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while activity.lock().unwrap().get("billing").map(|a| a.in_flight) != Some(want)
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("each request is counted as it comes")
            }
        };
        let requests = REQUEST_FEED_QUEUE as u64 + 10;
        for id in 1..=requests {
            events_tx.send(started(id)).await.unwrap();
        }
        in_flight(requests as u32).await;
        for id in 1..=requests {
            events_tx.send(ended(id)).await.unwrap();
        }
        in_flight(0).await;
        drop(events_tx);

        let mut starts = Vec::new();
        let mut ends = Vec::new();
        while let Some(msg) = out_rx.recv().await {
            match msg.unwrap().msg {
                Some(run_message::Msg::RequestStarted(r)) => starts.push(r.id),
                Some(run_message::Msg::RequestEnded(r)) => {
                    assert!(starts.contains(&r.id), "{} ended before it started", r.id);
                    ends.push(r.id);
                }
                _ => {}
            }
        }
        forward.await.unwrap();
        assert!(
            (1..requests as usize).contains(&starts.len()),
            "{} of {requests} fed",
            starts.len()
        );
        assert_eq!(starts.first(), Some(&1));
        assert_eq!(starts, ends);
    }

    /// A cron job's run is fed as one, and any other request as HTTP.
    #[tokio::test]
    async fn a_cron_jobs_run_is_fed_as_one() {
        let (tx, mut out_rx) = mpsc::channel(64);
        let (events_tx, events) = mpsc::channel(PROXY_EVENTS);
        let forward = tokio::spawn(forward_requests(
            events,
            OutputSink::new(tx),
            Activity::default(),
            LogSync::default(),
        ));
        for (id, cron) in [(1, true), (2, false)] {
            let ProxyRequestEvent::Started { path, service, .. } = started(id) else {
                unreachable!()
            };
            events_tx
                .send(ProxyRequestEvent::Started {
                    id,
                    trace_id: String::new(),
                    span_id: String::new(),
                    parent_span_id: String::new(),
                    method: "POST".into(),
                    path,
                    service,
                    cron,
                    test: String::new(),
                })
                .await
                .unwrap();
        }
        drop(events_tx);
        let mut sources = Vec::new();
        while let Some(msg) = out_rx.recv().await {
            if let Some(run_message::Msg::RequestStarted(r)) = msg.unwrap().msg {
                sources.push((r.id, r.source));
            }
        }
        forward.await.unwrap();
        assert_eq!(
            sources,
            [
                (1, RunRequestSource::Cron as i32),
                (2, RunRequestSource::Http as i32)
            ]
        );
    }

    /// What a service printed while it handled a request comes before the
    /// request's end.
    #[tokio::test]
    async fn a_requests_lines_come_before_its_end() {
        let (tx, mut out_rx) = mpsc::channel(64);
        let logs = RunLogs::start(tx.clone(), Tails::default()).unwrap();
        let (events_tx, events) = mpsc::channel(PROXY_EVENTS);
        let forward = tokio::spawn(forward_requests(
            events,
            OutputSink::new(tx),
            Activity::default(),
            logs.sync(),
        ));
        events_tx
            .send(ProxyRequestEvent::Started {
                id: 1,
                trace_id: String::new(),
                span_id: String::new(),
                parent_span_id: String::new(),
                method: "GET".into(),
                path: "/billing/".into(),
                service: "billing".into(),
                cron: false,
                test: String::new(),
            })
            .await
            .unwrap();
        print(
            &logs.process_logs().path(&UnitName::from("billing")),
            "handling",
        );
        events_tx
            .send(ProxyRequestEvent::Ended {
                id: 1,
                status: 200,
                duration_ms: 1,
                held_ms: 0,
                error: false,
            })
            .await
            .unwrap();
        let mut seen = Vec::new();
        loop {
            match out_rx.recv().await.unwrap().unwrap().msg {
                Some(run_message::Msg::Output(o)) => {
                    seen.push(String::from_utf8_lossy(&o.stdout).trim().to_string());
                }
                Some(run_message::Msg::RequestStarted(_)) => seen.push("started".into()),
                Some(run_message::Msg::RequestEnded(_)) => {
                    seen.push("ended".into());
                    break;
                }
                _ => {}
            }
        }
        drop(events_tx);
        forward.await.unwrap();
        logs.shutdown(Duration::from_secs(5)).await;
        assert_eq!(seen, ["started", "handling", "ended"]);
    }

    #[test]
    fn a_failed_start_is_a_problem_with_its_output_until_the_unit_comes_up() {
        let fact = UnitFact {
            port: Some(4103),
            lang: "rs".into(),
            command: "cargo run".into(),
            ..Default::default()
        };
        let mut watch = UnitWatch::default();
        let output = tail(&["error[E0308]: mismatched types"]);
        let failed = change(
            UnitState::Building,
            UnitState::Failed,
            Some((ExitReason::BuildFailed, Some(101))),
        );
        let [run_message::Msg::Problem(problem)] =
            &watch.observe("billing", false, &failed, &fact, Some(&output))[..]
        else {
            panic!("expected a problem");
        };
        assert_eq!(problem.id, "build/billing");
        assert_eq!(problem.kind, RunProblemKind::Build as i32);
        assert_eq!(problem.summary, "build failed · exit code 101");
        assert_eq!(problem.detail, "error[E0308]: mismatched types");
        assert_eq!(problem.command, "cargo run");
        assert_eq!((problem.exit_code, problem.attempts), (Some(101), 1));
        assert!(!problem.previous_build);
        // It is the service's, as a dashboard links it.
        assert_eq!(
            problem.resource,
            Some(resource_ref(RunResourceKind::Service, "billing"))
        );

        // The same failure again is the same problem, one attempt on.
        let [run_message::Msg::Problem(again)] =
            &watch.observe("billing", false, &failed, &fact, Some(&output))[..]
        else {
            panic!("expected a problem");
        };
        assert_eq!((again.id.as_str(), again.attempts), ("build/billing", 2));

        // It builds now, but won't start: that is a different problem, and the
        // old one is over.
        let wont_start = change(
            UnitState::Starting,
            UnitState::Failed,
            Some((ExitReason::Exited, Some(1))),
        );
        let msgs = watch.observe("billing", false, &wont_start, &fact, None);
        let [
            run_message::Msg::ProblemResolved(old),
            run_message::Msg::Problem(new),
        ] = &msgs[..]
        else {
            panic!("expected the build problem to give way to a startup one, got {msgs:?}");
        };
        assert_eq!(
            (old.id.as_str(), new.id.as_str()),
            ("build/billing", "startup/billing")
        );

        // Coming up resolves it.
        let up = change(UnitState::Starting, UnitState::Active, None);
        let [run_message::Msg::ProblemResolved(resolved)] =
            &watch.observe("billing", false, &up, &fact, None)[..]
        else {
            panic!("expected the problem to resolve");
        };
        assert_eq!(resolved.id, "startup/billing");
        assert!(watch.observe("billing", false, &up, &fact, None).is_empty());
    }

    #[test]
    fn a_unit_that_was_up_and_died_is_a_crash() {
        let mut watch = UnitWatch::default();
        let died = change(
            UnitState::Active,
            UnitState::Failed,
            Some((ExitReason::Exited, Some(2))),
        );
        let output = tail(&["panic: nil map"]);
        let [run_message::Msg::Problem(problem)] =
            &watch.observe("orders", false, &died, &UnitFact::default(), Some(&output))[..]
        else {
            panic!("expected a problem");
        };
        assert_eq!(problem.id, "crash/orders");
        assert_eq!(problem.kind, RunProblemKind::Crash as i32);
        assert_eq!(problem.summary, "exited · exit code 2");
        assert_eq!(problem.detail, "panic: nil map");
    }

    #[test]
    fn a_rebuild_that_fails_leaves_the_previous_build_serving() {
        let mut watch = UnitWatch::default();
        let fact = UnitFact {
            replacing: true,
            ..Default::default()
        };
        let failed = change(
            UnitState::Building,
            UnitState::Failed,
            Some((ExitReason::BuildFailed, Some(1))),
        );
        let [run_message::Msg::Problem(problem)] =
            &watch.observe("email", false, &failed, &fact, None)[..]
        else {
            panic!("expected a problem");
        };
        assert!(problem.previous_build);
    }

    #[test]
    fn a_frontends_problem_is_the_frontends() {
        let mut watch = UnitWatch::default();
        let failed = change(
            UnitState::Starting,
            UnitState::Failed,
            Some((ExitReason::Exited, Some(1))),
        );
        let [run_message::Msg::Problem(problem)] =
            &watch.observe("web", true, &failed, &UnitFact::default(), None)[..]
        else {
            panic!("expected a problem");
        };
        assert_eq!(problem.unit, "web");
        assert_eq!(
            problem.resource,
            Some(resource_ref(RunResourceKind::Frontend, "web"))
        );
    }

    #[test]
    fn a_frontend_that_was_never_ready_never_listened_on_its_port() {
        let mut watch = UnitWatch::default();
        let fact = UnitFact {
            port: Some(5173),
            ..Default::default()
        };
        // Stopped by the run for not coming up: its exit code is not the news.
        let failed = change(
            UnitState::Stopping,
            UnitState::Failed,
            Some((ExitReason::NotReady, Some(143))),
        );
        let [run_message::Msg::Problem(problem)] =
            &watch.observe("web", true, &failed, &fact, None)[..]
        else {
            panic!("expected a problem");
        };
        assert_eq!(problem.id, "startup/web");
        assert_eq!(
            problem.summary,
            "failed to start · never listened on port 5173, the port it was given; \
             it may be listening on a different port, or ignoring PORT/ENCORE_LISTEN_ADDR"
        );
    }

    #[test]
    fn a_services_serving_instance_has_its_process_observed() {
        let process = |name: &str, id, pid, launch_id: &str| encore_procmgr::MeasuredProcess {
            unit: UnitName::from(name),
            instance: InstanceId(id),
            pid,
            service_instance_id: launch_id.into(),
        };
        let meta = meta_with_services(&["users", "billing", "orders"]);
        // billing serves from its second instance, beside the first on its
        // way down; orders is building its first.
        let serving = HashMap::from([
            ("users".to_string(), InstanceId(1)),
            ("billing".to_string(), InstanceId(3)),
            ("orders".to_string(), InstanceId(4)),
        ]);
        let processes = [
            process("users", 1, 10, "users-a"),
            process("billing", 2, 20, "billing-a"),
            process("billing", 3, 11, "billing-b"),
        ];
        let mut measured: Vec<_> = serving_processes(Some(&meta), &serving, &processes).collect();
        measured.sort();
        assert_eq!(
            measured,
            [("billing", 11, "billing-b"), ("users", 10, "users-a")]
        );
    }

    #[test]
    fn an_instances_log_name_is_not_part_of_its_services_name() {
        let log = encore_procmgr::instance_log_name(&UnitName::from("orders"), InstanceId(2));
        assert_eq!(
            classify_service(log.as_str()),
            Some(("orders".to_string(), false))
        );
        assert_eq!(unit_label(log.as_str()), "orders");
        let log = encore_procmgr::instance_log_name(&UnitName::from("frontend:web"), InstanceId(3));
        assert_eq!(
            classify_service(log.as_str()),
            Some(("web".to_string(), true))
        );
        assert_eq!(classify_service("infra:pubsub"), None);
        assert_eq!(service_label("orders#12"), "orders");
    }

    #[test]
    fn a_workers_state_is_its_own_and_its_records_its_services() {
        let unit = "worker:orders.indexer";
        assert_eq!(
            classify_service(unit),
            Some(("orders.indexer".to_string(), false))
        );
        assert_eq!(
            classify_worker(unit),
            Some(("orders".to_string(), "indexer".to_string()))
        );
        assert_eq!(service_label(unit), "orders");
        assert_eq!(classify_worker("orders"), None);
        assert_eq!(classify_worker("frontend:web"), None);
    }

    #[tokio::test]
    async fn reload_with_no_running_services_reports_no_effect() {
        let dir = std::env::temp_dir().join(format!("encore_reload_ok_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.ts");
        std::fs::write(
            &file,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"uploads\");\n",
        )
        .unwrap();

        let (mut out_rx, ctrl) = spawn_over_dir(dir.clone());
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();

        // A valid edit; no services are running, so nothing restarts.
        std::fs::write(
            &file,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"uploads\", { versioned: true });\n",
        )
        .unwrap();
        reload(&ctrl, vec![file]).await;
        assert_eq!(state_of(&ctrl).await, Some(State::Running));

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;

        let mut output = String::new();
        while let Some(item) = out_rx.recv().await {
            if let Some(run_message::Msg::Output(o)) = item.unwrap().msg {
                output.push_str(&String::from_utf8_lossy(&o.stdout));
                output.push_str(&String::from_utf8_lossy(&o.stderr));
            }
        }
        assert!(
            output.contains("reloaded: no running services affected"),
            "expected a no-op reload:\n{output}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_passthrough_routes_its_whole_subtree() {
        let routes = |prefix: &str| -> Vec<encore_gateway::Route> {
            let encoding = ir::EndpointEncoding::Http {
                prefix: prefix.to_string(),
                methods: vec!["GET".to_string()],
            };
            encoding
                .route()
                .router_paths()
                .into_iter()
                .map(|path| encore_gateway::Route {
                    path,
                    methods: vec!["GET".to_string()],
                    service: "svc".to_string(),
                    service_path: String::new(),
                })
                .collect()
        };

        let (router, conflicts) = encore_gateway::Router::build(&routes("/go"));
        assert!(conflicts.is_empty(), "{conflicts:?}");
        for path in ["/go", "/go/", "/go/whoami", "/go/a/b"] {
            assert_eq!(router.route("GET", path), Ok("svc"), "{path}");
        }
        assert!(router.route("GET", "/gopher").is_err());

        let (router, conflicts) = encore_gateway::Router::build(&routes("/"));
        assert!(conflicts.is_empty(), "{conflicts:?}");
        for path in ["/", "/whoami", "/a/b"] {
            assert_eq!(router.route("GET", path), Ok("svc"), "{path}");
        }
    }

    // ---- clients, leases and staleness --------------------------------------

    /// Metadata declaring the named services.
    fn meta_with_services(names: &[&str]) -> AppProto {
        use encore_lib::metapb::Service;
        let services = names
            .iter()
            .map(|name| {
                (
                    name.to_string(),
                    Service {
                        name: name.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    services,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A run for clients to attach to: nothing of its own to keep up, and
    /// services stopped after `idle` with nothing needing them.
    fn spawn_for_clients(
        readier: Arc<FakeReadier>,
        app_root: PathBuf,
        meta: Option<AppProto>,
        idle: Option<Duration>,
    ) -> (Arc<Mutex<Vec<RunMessage>>>, mpsc::Sender<Control>) {
        spawn_with_proxy(readier, app_root, meta, idle, Arc::new(NoopProxy))
    }

    /// [`spawn_for_clients`], its run proxy served by `proxy`.
    fn spawn_with_proxy(
        readier: Arc<FakeReadier>,
        app_root: PathBuf,
        meta: Option<AppProto>,
        idle: Option<Duration>,
        proxy: Arc<dyn ProxyServer>,
    ) -> (Arc<Mutex<Vec<RunMessage>>>, mpsc::Sender<Control>) {
        spawn_with(readier, app_root, meta, idle, proxy, Arc::new(NoopGateway))
    }

    /// [`spawn_with_proxy`], its gateways served by `gateway`.
    fn spawn_with(
        readier: Arc<FakeReadier>,
        app_root: PathBuf,
        meta: Option<AppProto>,
        idle: Option<Duration>,
        proxy: Arc<dyn ProxyServer>,
        gateway: Arc<dyn GatewayServer>,
    ) -> (Arc<Mutex<Vec<RunMessage>>>, mpsc::Sender<Control>) {
        spawn_with_secrets(
            readier,
            app_root,
            meta,
            idle,
            proxy,
            gateway,
            offline_secrets(),
        )
    }

    /// [`spawn_with`], with Encore Cloud's values from `secrets`.
    fn spawn_with_secrets(
        readier: Arc<FakeReadier>,
        app_root: PathBuf,
        meta: Option<AppProto>,
        idle: Option<Duration>,
        proxy: Arc<dyn ProxyServer>,
        gateway: Arc<dyn GatewayServer>,
        secrets: Arc<crate::daemon::secrets::SecretManager>,
    ) -> (Arc<Mutex<Vec<RunMessage>>>, mpsc::Sender<Control>) {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets,
            infra,
            app_root,
            readier,
            gateway,
            listen_plan: test_listen_plan(),
            proxy,
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: false,
            idle,
            fronts_after: 0,
        });
        // Keep everything the run says, so the output channel never fills and
        // a test can look for what it expects.
        let said = Arc::new(Mutex::new(Vec::new()));
        let keep = said.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                keep.lock().unwrap().push(item.unwrap());
            }
        });
        (said, ctrl)
    }

    fn client(id: u64, services: Option<&str>) -> super::super::Attach {
        super::super::Attach {
            client: id,
            service_set: services.map(|s| svcset::parse(s, &HashMap::new()).unwrap()),
            frontends: false,
            env: None,
            reset: false,
            redact: None,
        }
    }

    async fn attach(
        ctrl: &mpsc::Sender<Control>,
        attach: super::super::Attach,
    ) -> super::super::Attached {
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Attach(attach, tx)).await.unwrap();
        rx.await.unwrap()
    }

    async fn detach(ctrl: &mpsc::Sender<Control>, client: u64) {
        ctrl.send(Control::Detach(client)).await.unwrap();
        // Processed in order: once the run answers something sent after it,
        // the detach has been carried out.
        state_of(ctrl).await;
    }

    async fn rebuild(ctrl: &mpsc::Sender<Control>) -> Vec<String> {
        rebuilding(ctrl).await.started
    }

    async fn rebuilding(ctrl: &mpsc::Sender<Control>) -> super::super::Rebuilding {
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Rebuild(Vec::new(), tx)).await.unwrap();
        rx.await.unwrap()
    }

    async fn stop(ctrl: &mpsc::Sender<Control>) {
        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
    }

    /// The states the run has reported for service `name`, in order.
    fn states_of(said: &Mutex<Vec<RunMessage>>, name: &str) -> Vec<RunUnitState> {
        said.lock()
            .unwrap()
            .iter()
            .filter_map(|msg| match &msg.msg {
                Some(run_message::Msg::ServiceState(s)) if s.name == name => {
                    RunUnitState::try_from(s.state).ok()
                }
                _ => None,
            })
            .collect()
    }

    /// Whether service `name` was stopped after it started: reported cold
    /// after any other state. A serving run reports every service cold
    /// first, which is not a stop.
    fn stopped_after_starting(said: &Mutex<Vec<RunMessage>>, name: &str) -> bool {
        states_of(said, name)
            .into_iter()
            .skip_while(|s| *s == RunUnitState::Inactive)
            .any(|s| s == RunUnitState::Inactive)
    }

    /// The sets of stale services the run has reported, in order.
    fn stale_reports(said: &Mutex<Vec<RunMessage>>) -> Vec<Vec<String>> {
        said.lock()
            .unwrap()
            .iter()
            .filter_map(|msg| match &msg.msg {
                Some(run_message::Msg::Stale(s)) => Some(s.services.clone()),
                _ => None,
            })
            .collect()
    }

    /// Why each service was stale, in every report the run has made.
    fn stale_reasons(said: &Mutex<Vec<RunMessage>>) -> Vec<Vec<RunStaleReasons>> {
        said.lock()
            .unwrap()
            .iter()
            .filter_map(|msg| match &msg.msg {
                Some(run_message::Msg::Stale(s)) => Some(s.reasons.clone()),
                _ => None,
            })
            .collect()
    }

    fn reloads(said: &Mutex<Vec<RunMessage>>) -> Vec<RunReload> {
        said.lock()
            .unwrap()
            .iter()
            .filter_map(|msg| match &msg.msg {
                Some(run_message::Msg::Reload(r)) => Some(r.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_client_keeps_its_services_up_until_it_leaves() {
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(
            readier.clone(),
            PathBuf::new(),
            Some(meta_with_services(&["users", "orders"])),
            None,
        );

        // Attaching starts what the client's service set selects, and nothing
        // else.
        let attached = attach(&ctrl, client(1, Some("users"))).await;
        assert_eq!(attached.services, ["users"]);
        ensure(&ctrl, "users").await.expect("users is up");
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);
        assert_eq!(*readier.units.lock().unwrap(), ["users"]);

        // When it leaves, what only it kept up is stopped at once: the service
        // is cold again…
        detach(&ctrl, 1).await;
        assert_eq!(
            states_of(&said, "users").last(),
            Some(&RunUnitState::Inactive)
        );
        // …and the next thing to need it starts it afresh, as an instance of
        // its own that need not wait for the old one to go.
        ensure(&ctrl, "users").await.expect("users starts again");
        assert_eq!(*readier.units.lock().unwrap(), ["users", "users"]);
        assert_distinct(&readier.instances.lock().unwrap());

        stop(&ctrl).await;
    }

    #[tokio::test]
    async fn what_another_client_keeps_up_survives_a_client_leaving() {
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(
            readier.clone(),
            PathBuf::new(),
            Some(meta_with_services(&["users", "orders"])),
            None,
        );

        attach(&ctrl, client(1, Some("users"))).await;
        attach(&ctrl, client(2, Some("users | orders"))).await;
        ensure(&ctrl, "users").await.unwrap();
        ensure(&ctrl, "orders").await.unwrap();
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);

        // The second client leaves: `orders` was only its, `users` is not.
        detach(&ctrl, 2).await;
        assert_eq!(
            states_of(&said, "orders").last(),
            Some(&RunUnitState::Inactive)
        );
        assert!(!stopped_after_starting(&said, "users"));
        ensure(&ctrl, "users").await.unwrap();
        assert_eq!(
            readier.count.load(Ordering::SeqCst),
            2,
            "users kept running"
        );

        stop(&ctrl).await;
    }

    #[tokio::test]
    async fn a_service_nothing_needs_is_stopped_when_idle() {
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(
            readier.clone(),
            PathBuf::new(),
            Some(meta_with_services(&["users", "orders"])),
            Some(Duration::from_millis(200)),
        );

        // One service a client keeps up, one started for a request and then
        // left alone.
        attach(&ctrl, client(1, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();
        ensure(&ctrl, "orders").await.unwrap();

        // The one nothing needs goes cold once the idle time has passed…
        wait_until(|| states_of(&said, "orders").last() == Some(&RunUnitState::Inactive)).await;
        // …and the one a client keeps up does not, however quiet it is.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!stopped_after_starting(&said, "users"));

        // A request for the stopped one starts it again.
        ensure(&ctrl, "orders").await.expect("orders starts again");
        assert_eq!(readier.count.load(Ordering::SeqCst), 3);

        stop(&ctrl).await;
    }

    #[tokio::test]
    async fn a_client_can_stop_and_restart_a_service() {
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(
            readier.clone(),
            PathBuf::new(),
            Some(meta_with_services(&["users"])),
            None,
        );
        let command = |cmd| {
            let ctrl = ctrl.clone();
            async move {
                ctrl.send(Control::Command(RunCommand { cmd: Some(cmd) }))
                    .await
                    .unwrap();
                state_of(&ctrl).await;
            }
        };
        attach(&ctrl, client(1, Some("users"))).await;
        let before = ensure(&ctrl, "users").await.unwrap();

        // Restarted while up, it is replaced by a new build that comes up
        // beside it and takes over.
        command(run_command::Cmd::Restart(crate::daemon::pb::RunRestart {
            unit: "users".into(),
        }))
        .await;
        {
            let readier = readier.clone();
            wait_until(move || readier.count.load(Ordering::SeqCst) == 2).await;
        }
        assert_eq!(*readier.units.lock().unwrap(), ["users", "users"]);
        assert_distinct(&readier.instances.lock().unwrap());
        loop {
            if ensure(&ctrl, "users").await.unwrap().addr != before.addr {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The build it replaced is said to have been stopped.
        let last_exit = |said: &Mutex<Vec<RunMessage>>| {
            said.lock()
                .unwrap()
                .iter()
                .rev()
                .find_map(|msg| match &msg.msg {
                    Some(run_message::Msg::ServiceState(s)) if s.name == "users" => {
                        s.last_exit.as_ref().map(|e| e.reason)
                    }
                    _ => None,
                })
        };
        {
            let said = said.clone();
            wait_until(move || last_exit(&said) == Some(RunExitReason::Stopped as i32)).await;
        }

        // Stopped, it is cold, though a client keeps it up, and says the
        // daemon stopped it…
        command(run_command::Cmd::Stop(RunStop {
            unit: "users".into(),
        }))
        .await;
        {
            let said = said.clone();
            wait_until(move || states_of(&said, "users").last() == Some(&RunUnitState::Inactive))
                .await;
        }
        assert_eq!(last_exit(&said), Some(RunExitReason::Stopped as i32));

        // …and restarted while cold, it is started.
        command(run_command::Cmd::Restart(crate::daemon::pb::RunRestart {
            unit: "users".into(),
        }))
        .await;
        {
            let readier = readier.clone();
            wait_until(move || readier.count.load(Ordering::SeqCst) == 3).await;
        }

        stop(&ctrl).await;
    }

    #[tokio::test]
    async fn a_restart_asked_for_while_a_service_starts_follows_the_source() {
        let (dir, api) = users_app("restart_starting");
        let readier = Arc::new(FakeReadier::new());
        let (_said, ctrl) = spawn_for_clients(readier.clone(), dir.clone(), None, None);
        parse(&ctrl).await;
        let restart = || {
            let restart = run_command::Cmd::Restart(RunRestart {
                unit: "users".into(),
            });
            ctrl.send(Control::Command(RunCommand { cmd: Some(restart) }))
        };
        let starting = || {
            let ctrl = ctrl.clone();
            tokio::spawn(async move { ensure(&ctrl, "users").await })
        };
        let starts = || readier.count.load(Ordering::SeqCst);

        // Asked while it starts from the source as it is, it is started once.
        let start = starting();
        wait_until(|| starts() == 1).await;
        restart().await.unwrap();
        start.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(starts(), 1);

        // Asked while it starts from a source that has changed since, it is
        // built again once it is up.
        let stop_users = run_command::Cmd::Stop(RunStop {
            unit: "users".into(),
        });
        ctrl.send(Control::Command(RunCommand {
            cmd: Some(stop_users),
        }))
        .await
        .unwrap();
        let start = starting();
        wait_until(|| starts() == 2).await;
        set_versioned(&api, true);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![api.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        restart().await.unwrap();
        start.await.unwrap().unwrap();
        wait_until(|| starts() == 3).await;

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A [`ProxyServer`] that serves nothing and keeps the call tracing it
    /// is handed, which records what the run proxy hands services.
    #[derive(Default)]
    struct TracingProxy(Arc<Mutex<Option<CallTracing>>>);

    #[async_trait]
    impl ProxyServer for TracingProxy {
        async fn serve(
            &self,
            _listener: std::net::TcpListener,
            _calls: std::net::TcpListener,
            _resolver: Arc<ControllerResolver>,
            _app: Arc<AppPort>,
            cancel: CancellationToken,
            _events: mpsc::Sender<ProxyRequestEvent>,
            tracing: CallTracing,
            _listeners_closed: Option<oneshot::Sender<()>>,
        ) -> anyhow::Result<()> {
            *self.0.lock().unwrap() = Some(tracing);
            cancel.cancelled().await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_run_proxy_records_sensitive_values_as_sent_unless_the_run_redacts() {
        let mut meta = meta_with_services(&["users"]);
        let users = meta
            .data
            .resources
            .as_mut()
            .unwrap()
            .services
            .get_mut("users");
        let api = |name: &str, prefix: &str, sensitive| encore_lib::apipb::ApiSpec {
            spec: Some(encore_lib::apipb::api_spec::Spec::Http(
                encore_lib::apipb::HttpApi {
                    prefix: prefix.into(),
                    name: name.into(),
                    sensitive,
                    ..Default::default()
                },
            )),
        };
        users.unwrap().api_specs = vec![
            api("Secret", "/secret", true),
            api("Hooks", "/hooks", false),
        ];
        let proxy = Arc::new(TracingProxy::default());
        let (_said, ctrl) = spawn_with_proxy(
            Arc::new(FakeReadier::new()),
            PathBuf::new(),
            Some(meta),
            None,
            proxy.clone(),
        );
        let redacting = |id, redact| super::super::Attach {
            redact: Some(redact),
            ..client(id, Some("users"))
        };
        let capture = |path: &str| {
            let tracing = proxy.0.lock().unwrap().clone().expect("the proxy serves");
            tracing
                .routes
                .endpoint("users", "POST", path)
                .expect("the route")
                .capture
        };

        // By default, recorded as sent: no Sensitive Endpoint.
        attach(&ctrl, client(1, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();
        assert!(!capture("/secret/x").sensitive);
        // A passthrough's bodies are withheld whatever the setting.
        assert!(capture("/hooks/x").request.is_none());

        // A reset that redacts changes what the running proxy records.
        let (tx, reset) = oneshot::channel();
        ctrl.send(Control::Reset(None, Some(true), tx))
            .await
            .unwrap();
        reset.await.unwrap();
        assert!(capture("/secret/x").sensitive);
        assert!(capture("/hooks/x").request.is_none());
        let still = attach(&ctrl, redacting(2, true)).await;
        assert!(!still.redaction_differs);

        stop(&ctrl).await;
    }

    #[tokio::test]
    async fn a_reset_takes_the_redaction_it_is_asked_for() {
        let readier = Arc::new(FakeReadier::new());
        let (_said, ctrl) = spawn_for_clients(
            readier.clone(),
            PathBuf::new(),
            Some(meta_with_services(&["users"])),
            None,
        );
        let redacting = |id, redact| super::super::Attach {
            redact: Some(redact),
            ..client(id, Some("users"))
        };
        attach(&ctrl, redacting(1, true)).await;
        ensure(&ctrl, "users").await.unwrap();

        // A reset that says nothing of it keeps the app's.
        let (tx, reset) = oneshot::channel();
        ctrl.send(Control::Reset(None, None, tx)).await.unwrap();
        reset.await.unwrap();
        ensure(&ctrl, "users").await.unwrap();
        let redacting_still = attach(&ctrl, redacting(2, true)).await;
        assert!(!redacting_still.redaction_differs);

        // Reset apart from attaching, recording as sent.
        let (tx, reset) = oneshot::channel();
        ctrl.send(Control::Reset(None, Some(false), tx))
            .await
            .unwrap();
        reset.await.unwrap();
        ensure(&ctrl, "users").await.unwrap();
        let recording = attach(&ctrl, redacting(3, false)).await;
        assert!(!recording.redaction_differs);

        stop(&ctrl).await;
    }

    #[tokio::test]
    async fn the_app_keeps_the_redaction_it_was_started_with() {
        let readier = Arc::new(FakeReadier::new());
        let (_said, ctrl) = spawn_for_clients(
            readier.clone(),
            PathBuf::new(),
            Some(meta_with_services(&["users"])),
            None,
        );
        let redacting = |id, redact, reset| super::super::Attach {
            redact: Some(redact),
            reset,
            ..client(id, Some("users"))
        };

        // The first client finds nothing running: its setting is the app's.
        let first = attach(&ctrl, redacting(1, true, false)).await;
        assert!(!first.redaction_differs);
        ensure(&ctrl, "users").await.unwrap();

        // A later one asking otherwise is told, and nothing restarts.
        let second = attach(&ctrl, redacting(2, false, false)).await;
        assert!(second.redaction_differs);
        let same = attach(&ctrl, redacting(3, true, false)).await;
        assert!(!same.redaction_differs);
        // One that keeps nothing up brings no setting.
        let watcher = attach(&ctrl, client(4, None)).await;
        assert!(!watcher.redaction_differs);
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);

        // A reset takes the client's.
        let reset = attach(&ctrl, redacting(5, false, true)).await;
        assert!(!reset.redaction_differs);
        ensure(&ctrl, "users").await.unwrap();
        let after = attach(&ctrl, redacting(6, true, false)).await;
        assert!(after.redaction_differs);

        attach(&ctrl, redacting(7, true, true)).await;
        ensure(&ctrl, "users").await.unwrap();

        // With everything stopped, a client bringing no setting keeps the
        // app's: still redacting.
        for id in 1..=7 {
            detach(&ctrl, id).await;
        }
        attach(&ctrl, client(8, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();
        let redacting_still = attach(&ctrl, redacting(9, true, false)).await;
        assert!(!redacting_still.redaction_differs);

        stop(&ctrl).await;
    }

    #[tokio::test]
    async fn the_app_keeps_the_environment_it_was_started_in() {
        let readier = Arc::new(FakeReadier::new());
        let (_said, ctrl) = spawn_for_clients(
            readier.clone(),
            PathBuf::new(),
            Some(meta_with_services(&["users"])),
            None,
        );
        let env = |mode: &str, shell: &str| {
            Some(Arc::new(BTreeMap::from([
                ("NODE_ENV".to_string(), mode.to_string()),
                // Differs between any two shells, and means nothing.
                ("SHLVL".to_string(), shell.to_string()),
            ])))
        };

        // The first client finds nothing running: its environment is the
        // app's.
        let first = attach(
            &ctrl,
            super::super::Attach {
                env: env("development", "1"),
                ..client(1, Some("users"))
            },
        )
        .await;
        assert!(first.env_differs.is_empty());
        ensure(&ctrl, "users").await.unwrap();

        // A later one, with something running, is told where its own differs —
        // and nothing is restarted for it.
        let second = attach(
            &ctrl,
            super::super::Attach {
                env: env("test", "2"),
                ..client(2, Some("users"))
            },
        )
        .await;
        assert_eq!(second.env_differs, ["NODE_ENV"]);
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);

        // One that asks for a reset has everything restarted in its own.
        let third = attach(
            &ctrl,
            super::super::Attach {
                env: env("test", "3"),
                reset: true,
                redact: None,
                ..client(3, Some("users"))
            },
        )
        .await;
        assert!(third.env_differs.is_empty());
        ensure(&ctrl, "users").await.unwrap();
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);

        // With everything stopped, the next client's environment is taken as
        // it comes.
        for id in 1..=3 {
            detach(&ctrl, id).await;
        }
        let fourth = attach(
            &ctrl,
            super::super::Attach {
                env: env("production", "4"),
                ..client(4, None)
            },
        )
        .await;
        assert!(fourth.env_differs.is_empty());

        stop(&ctrl).await;
    }

    /// An app on disk with one service, `users`, whose `api.ts` an edit can
    /// change the fingerprint of. Returns the app root and that file.
    fn users_app(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("encore_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let svc = dir.join("users");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let api = svc.join("api.ts");
        std::fs::write(
            &api,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const avatars = new Bucket(\"avatars\");\n",
        )
        .unwrap();
        (dir, api)
    }

    fn set_versioned(api: &std::path::Path, versioned: bool) {
        std::fs::write(
            api,
            format!(
                "import {{ Bucket }} from \"@encore.dev/sdk/storage/objects\";\n\
                 export const avatars = new Bucket(\"avatars\", {{ versioned: {versioned} }});\n"
            ),
        )
        .unwrap();
    }

    async fn parse(ctrl: &mpsc::Sender<Control>) {
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        rx.await.unwrap();
    }

    #[test]
    fn a_service_uses_its_own_secrets_the_apps_and_the_shared_ones_it_reads() {
        use encore_lib::metapb::{
            ResourceUsage, Resources, Secret, SecretUsage, Service, ServiceDef,
            secret::{GlobalScope, Scope, ServiceScope, SharedScope},
        };
        let secret = |name: &str, scope: Scope| {
            (
                name.to_string(),
                Secret {
                    name: name.into(),
                    scope: Some(scope),
                    ..Default::default()
                },
            )
        };
        let own = |service: &str| {
            Scope::Local(ServiceScope {
                service: service.into(),
            })
        };
        let reads = |secrets: &[&str]| Service {
            def: Some(ServiceDef {
                resource_usage: Some(ResourceUsage {
                    secrets: secrets
                        .iter()
                        .map(|name| SecretUsage {
                            secret: name.to_string(),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let meta = AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    secrets: [
                        secret("Mine", own("users")),
                        secret("Theirs", own("billing")),
                        secret("Everyone", Scope::Global(GlobalScope {})),
                        secret("Read", Scope::Shared(SharedScope {})),
                        secret("Unread", Scope::Shared(SharedScope {})),
                    ]
                    .into(),
                    services: [("users".to_string(), reads(&["Read"]))].into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut used = secrets_used_by(&meta, "users");
        used.sort();
        assert_eq!(
            used,
            [
                ("Everyone".to_string(), None),
                ("Mine".to_string(), Some("users".to_string())),
                ("Read".to_string(), None),
            ]
        );
    }

    /// A database the app's team points elsewhere for Local on Encore Cloud,
    /// changing under a running service that uses it, leaves the service
    /// stale: its process reached the database where it was pointed as it
    /// started. Started again, it reaches it where it is pointed now.
    #[tokio::test]
    async fn a_database_its_team_points_elsewhere_changing_leaves_its_service_stale() {
        let (dir, api) = users_app("stale_team_db");
        let app_id = format!("stale-team-db-{}", std::process::id());
        std::fs::write(
            dir.join("encore.app.json"),
            format!(r#"{{ "id": "{app_id}" }}"#),
        )
        .unwrap();
        std::fs::write(
            &api,
            "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
             const db = new Database(\"users\");\n\
             export async function count() {\n\
               return await db.queryRow`SELECT count(*) FROM users`;\n\
             }\n",
        )
        .unwrap();
        let manager = Arc::new(crate::daemon::secrets::SecretManager::offline());
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_with_secrets(
            readier.clone(),
            dir.clone(),
            None,
            None,
            Arc::new(NoopProxy),
            Arc::new(NoopGateway),
            manager.clone(),
        );
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();
        assert!(stale_reasons(&said).iter().all(Vec::is_empty));

        let value = r#"{"connection_string": "postgresql://app:pw@team.example.com/users"}"#;
        manager.store_values(&app_id, [("sqldb::users", value.to_string())]);
        let expected = vec![RunStaleReasons {
            service: "users".into(),
            reasons: vec![RunStaleReason {
                kind: RunStaleKind::Config as i32,
                secrets: Vec::new(),
                changed: vec!["external database users".into()],
            }],
        }];
        wait_until_or(
            || stale_reasons(&said).last() == Some(&expected),
            || format!("{:?}", stale_reasons(&said)),
        )
        .await;

        // Started again, it reaches it where it is pointed now.
        let restarted = rebuilding(&ctrl).await;
        assert_eq!(restarted.started, ["users"]);
        assert!(restarted.outcome.await.unwrap().is_empty());
        assert_eq!(stale_reasons(&said).last(), Some(&Vec::new()));

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Worker a client stopped keeps what it started with, but is not
    /// running, and a rebuild leaves it stopped: a database its team points
    /// elsewhere changing leaves its service stale only until the service is
    /// started again.
    #[tokio::test]
    async fn a_stopped_worker_on_an_old_team_database_leaves_its_service_up_to_date() {
        let (dir, api) = users_app("stopped_worker_team_db");
        let app_id = format!("stopped-worker-team-db-{}", std::process::id());
        std::fs::write(
            dir.join("encore.app.json"),
            format!(r#"{{ "id": "{app_id}" }}"#),
        )
        .unwrap();
        std::fs::write(
            dir.join("users/encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] },
                "workers": { "indexer": { "dev": { "cmd": ["sleep", "30"] } } } }"#,
        )
        .unwrap();
        std::fs::write(
            &api,
            "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
             const db = new Database(\"users\");\n\
             export async function count() {\n\
               return await db.queryRow`SELECT count(*) FROM users`;\n\
             }\n",
        )
        .unwrap();
        let manager = Arc::new(crate::daemon::secrets::SecretManager::offline());
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_with_secrets(
            readier.clone(),
            dir.clone(),
            None,
            None,
            Arc::new(NoopProxy),
            Arc::new(NoopGateway),
            manager.clone(),
        );
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();
        wait_until(|| states_of(&said, "users.indexer").last() == Some(&RunUnitState::Active))
            .await;
        ctrl.send(Control::Command(RunCommand {
            cmd: Some(run_command::Cmd::Stop(RunStop {
                unit: "users.indexer".into(),
            })),
        }))
        .await
        .unwrap();
        wait_until(|| states_of(&said, "users.indexer").last() == Some(&RunUnitState::Inactive))
            .await;

        let value = r#"{"connection_string": "postgresql://app:pw@team.example.com/users"}"#;
        manager.store_values(&app_id, [("sqldb::users", value.to_string())]);
        wait_until_or(
            || stale_reasons(&said).last().is_some_and(|r| !r.is_empty()),
            || format!("{:?}", stale_reasons(&said)),
        )
        .await;

        // Started again, its main process is on the database where it is
        // pointed now, and the Worker stays stopped.
        let restarted = rebuilding(&ctrl).await;
        assert_eq!(restarted.started, ["users"]);
        assert!(restarted.outcome.await.unwrap().is_empty());
        assert_eq!(stale_reasons(&said).last(), Some(&Vec::new()));
        assert_eq!(
            states_of(&said, "users.indexer").last(),
            Some(&RunUnitState::Inactive)
        );

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_secret_changing_under_a_running_service_leaves_it_stale() {
        let (dir, api) = users_app("stale_secret");
        std::fs::write(
            &api,
            "import { secret } from \"@encore.dev/sdk/config\";\n\
             export const apiKey = secret(\"ApiKey\");\n",
        )
        .unwrap();
        let file = dir.join(encore_lib::secrets_user::FILE);
        let set = |api_key: &str, other: &str| {
            std::fs::write(
                &file,
                format!("[shared]\nOther = \"{other}\"\n\n[users]\nApiKey = \"{api_key}\"\n"),
            )
            .unwrap()
        };
        set("one", "x");
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier.clone(), dir.clone(), None, None);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();
        let watched = |ctrl: &mpsc::Sender<Control>| {
            let (ctrl, file) = (ctrl.clone(), file.clone());
            async move {
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Watched(vec![file], tx)).await.unwrap();
                rx.await.unwrap();
            }
        };

        // A secret it does not use changes: it is not behind on anything.
        set("one", "y");
        watched(&ctrl).await;
        assert!(stale_reasons(&said).iter().all(Vec::is_empty));

        // One it uses does: it is behind on that one, and only that.
        set("two", "y");
        watched(&ctrl).await;
        let reported = stale_reasons(&said).pop().unwrap();
        assert_eq!(
            reported,
            [RunStaleReasons {
                service: "users".into(),
                reasons: vec![RunStaleReason {
                    kind: RunStaleKind::Secrets as i32,
                    secrets: vec!["ApiKey".into()],
                    changed: Vec::new(),
                }],
            }]
        );
        assert_eq!(
            stale_reports(&said).last(),
            Some(&vec!["users".to_string()])
        );

        // Started again, it has the value there is now.
        let restarted = rebuilding(&ctrl).await;
        assert_eq!(restarted.started, ["users"]);
        assert!(restarted.outcome.await.unwrap().is_empty());
        assert_eq!(stale_reasons(&said).last(), Some(&Vec::new()));

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An app linked to Encore Cloud while it runs gets the values the
    /// platform shares for it from then on, as an edit to
    /// `secrets.user.toml` would give them: a running service that uses one
    /// is behind on it, and so it is when they are synced again.
    #[tokio::test]
    async fn an_app_linked_while_it_runs_gets_encore_clouds_values() {
        let (dir, api) = users_app("linked_secret");
        std::fs::write(
            &api,
            "import { secret } from \"@encore.dev/sdk/config\";\n\
             export const apiKey = secret(\"ApiKey\");\n",
        )
        .unwrap();
        let manager = offline_secrets();
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_with_secrets(
            readier.clone(),
            dir.clone(),
            None,
            None,
            Arc::new(NoopProxy),
            Arc::new(NoopGateway),
            manager.clone(),
        );
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();
        let api_key = |value: &str| {
            [("users.ApiKey".to_string(), value.to_string())]
                .into_iter()
                .collect()
        };
        let behind = || {
            vec![RunStaleReasons {
                service: "users".into(),
                reasons: vec![RunStaleReason {
                    kind: RunStaleKind::Secrets as i32,
                    secrets: vec!["ApiKey".into()],
                    changed: Vec::new(),
                }],
            }]
        };
        let until_stale = |said: Arc<Mutex<Vec<RunMessage>>>| async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while stale_reasons(&said).last() != Some(&behind()) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the service is behind on ApiKey");
        };

        // The app's values are synced before the run knows it is that app:
        // they are another app's to it.
        manager.supply("shop-a4b2", api_key("one"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(stale_reasons(&said).iter().all(Vec::is_empty));

        // Linked, it is that app.
        let manifest = dir.join("encore.app.json");
        std::fs::write(&manifest, r#"{ "id": "shop-a4b2" }"#).unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Watched(vec![manifest], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        assert_eq!(stale_reasons(&said).last(), Some(&behind()));

        // Started again, it has the value there is now.
        let restarted = rebuilding(&ctrl).await;
        assert_eq!(restarted.started, ["users"]);
        assert!(restarted.outcome.await.unwrap().is_empty());
        assert_eq!(stale_reasons(&said).last(), Some(&Vec::new()));

        // Synced again with another value: behind on it once more.
        manager.supply("shop-a4b2", api_key("two"));
        until_stale(said.clone()).await;

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An app linked while a service of it starts: the service comes up with
    /// the values it began with, which are behind from the moment it is up,
    /// though it was not running to be told when the app was linked.
    #[tokio::test]
    async fn a_service_starting_as_its_app_is_linked_is_behind_once_up() {
        let (dir, api) = users_app("linked_while_starting");
        std::fs::write(
            &api,
            "import { secret } from \"@encore.dev/sdk/config\";\n\
             export const apiKey = secret(\"ApiKey\");\n",
        )
        .unwrap();
        let manager = offline_secrets();
        manager.supply(
            "shop-a4b2",
            [("users.ApiKey".to_string(), "one".to_string())]
                .into_iter()
                .collect(),
        );
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_with_secrets(
            readier.clone(),
            dir.clone(),
            None,
            None,
            Arc::new(NoopProxy),
            Arc::new(NoopGateway),
            manager,
        );
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("users"))).await;

        // Linked while the readier holds it on its way up.
        let starting = tokio::spawn({
            let ctrl = ctrl.clone();
            async move { ensure(&ctrl, "users").await }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while readier.units.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the service starts");
        let manifest = dir.join("encore.app.json");
        std::fs::write(&manifest, r#"{ "id": "shop-a4b2" }"#).unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Watched(vec![manifest], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        assert!(stale_reasons(&said).iter().all(Vec::is_empty), "not up yet");

        starting.await.unwrap().unwrap();
        assert_eq!(
            stale_reasons(&said).last(),
            Some(&vec![RunStaleReasons {
                service: "users".into(),
                reasons: vec![RunStaleReason {
                    kind: RunStaleKind::Secrets as i32,
                    secrets: vec!["ApiKey".into()],
                    changed: Vec::new(),
                }],
            }]),
        );

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Worker a client stopped keeps the secrets it started with, but is
    /// not running, and a rebuild leaves it stopped: a secret changing leaves
    /// its service stale on the Workers that run, until they are replaced.
    #[tokio::test]
    async fn a_stopped_worker_on_an_old_secret_leaves_its_service_up_to_date() {
        let (dir, api) = users_app("stopped_worker_secret");
        std::fs::write(
            dir.join("users/encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] },
                "workers": {
                  "indexer": { "dev": { "cmd": ["sleep", "30"] } },
                  "mailer": { "dev": { "cmd": ["sleep", "30"] } } } }"#,
        )
        .unwrap();
        std::fs::write(
            &api,
            "import { secret } from \"@encore.dev/sdk/config\";\n\
             export const apiKey = secret(\"ApiKey\");\n",
        )
        .unwrap();
        let file = dir.join(encore_lib::secrets_user::FILE);
        let set = |api_key: &str| {
            std::fs::write(&file, format!("[users]\nApiKey = \"{api_key}\"\n")).unwrap()
        };
        set("one");
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier.clone(), dir.clone(), None, None);
        parse(&ctrl).await;
        let command = |cmd| {
            let ctrl = ctrl.clone();
            async move {
                ctrl.send(Control::Command(RunCommand { cmd: Some(cmd) }))
                    .await
                    .unwrap();
                state_of(&ctrl).await;
            }
        };
        // Its Workers run, its main process not; then a client stops one.
        for worker in ["users.indexer", "users.mailer"] {
            command(run_command::Cmd::Restart(RunRestart {
                unit: worker.into(),
            }))
            .await;
            wait_until(|| states_of(&said, worker).last() == Some(&RunUnitState::Active)).await;
        }
        command(run_command::Cmd::Stop(RunStop {
            unit: "users.indexer".into(),
        }))
        .await;
        wait_until(|| states_of(&said, "users.indexer").last() == Some(&RunUnitState::Inactive))
            .await;

        set("two");
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Watched(vec![file.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        assert_eq!(
            stale_reasons(&said).pop().unwrap(),
            [RunStaleReasons {
                service: "users".into(),
                reasons: vec![RunStaleReason {
                    kind: RunStaleKind::Secrets as i32,
                    secrets: vec!["ApiKey".into()],
                    changed: Vec::new(),
                }],
            }]
        );

        // The Worker that runs is replaced, with the value there is now; the
        // stopped one stays stopped.
        let restarted = rebuilding(&ctrl).await;
        assert!(restarted.outcome.await.unwrap().is_empty());
        assert_eq!(stale_reasons(&said).last(), Some(&Vec::new()));
        assert_eq!(
            states_of(&said, "users.indexer").last(),
            Some(&RunUnitState::Inactive)
        );

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_bucket_declared_after_the_first_parse_starts_the_emulator() {
        let (dir, api) = users_app("late_bucket");
        std::fs::write(&api, "export const nothing = 1;\n").unwrap();
        let readier = Arc::new(FakeReadier::new());
        let (_said, ctrl) = spawn_for_clients(readier, dir.clone(), None, None);
        let objects = || async {
            let (tx, rx) = oneshot::channel();
            ctrl.send(Control::Outputs(tx)).await.unwrap();
            let outputs = rx.await.unwrap();
            let objects = outputs.lock().unwrap().objects.clone();
            objects.map(|o| o.endpoint)
        };
        parse(&ctrl).await;
        assert_eq!(objects().await, None, "no bucket, no emulator");

        // The first bucket arrives with a change, not with the first parse.
        set_versioned(&api, false);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![api.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        let endpoint = objects().await.expect("the emulator is started");

        // Another change leaves the one running where it is.
        set_versioned(&api, true);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![api.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        assert_eq!(objects().await, Some(endpoint));

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_subscription_declared_while_nsq_runs_gets_its_channel() {
        let (dir, api) = users_app("late_subscription");
        let topic = "import { Topic, Subscription } from \"@encore.dev/sdk/pubsub\";\n\
                     export const signups = new Topic<{ id: string }>(\"signups\", \
                     { deliveryGuarantee: \"at-least-once\" });\n";
        std::fs::write(&api, topic).unwrap();
        let readier = Arc::new(FakeReadier::new());
        let (_said, ctrl) = spawn_for_clients(readier, dir.clone(), None, None);
        let channels = || async {
            let (tx, rx) = oneshot::channel();
            ctrl.send(Control::Outputs(tx)).await.unwrap();
            let outputs = rx.await.unwrap();
            let nsqd = outputs.lock().unwrap().pubsub_nsqd.clone();
            let mut channels: Vec<(String, String)> = nsqd
                .expect("the NSQ server is running")
                .channels()
                .await
                .into_iter()
                .map(|c| (c.topic, c.channel))
                .collect();
            channels.sort();
            channels
        };
        parse(&ctrl).await;
        assert!(channels().await.is_empty(), "nothing subscribes yet");

        // A subscription arrives with a change, the server already running.
        std::fs::write(
            &api,
            format!(
                "{topic}export const welcome = new Subscription(signups, \"send-welcome\", \
                 {{ handler: async () => {{}} }});\n"
            ),
        )
        .unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![api.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        assert_eq!(
            channels().await,
            [("signups".to_string(), "send-welcome".to_string())]
        );

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_change_leaves_a_service_stale_until_a_client_asks_for_a_rebuild() {
        let (dir, api) = users_app("stale");
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier.clone(), dir.clone(), None, None);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);

        // The source changes. The run says what that left stale…
        set_versioned(&api, true);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![api.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        assert_eq!(stale_reports(&said), [vec!["users".to_string()]]);
        let ended = reloads(&said).pop().unwrap();
        assert!(ended.ended);
        assert_eq!(ended.affected, ["users"]);
        // …and rebuilds nothing: the service answers from the build it has.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);
        ensure(&ctrl, "users").await.expect("still serving");

        // A client asks. The new build comes up beside the old one, and once
        // it has taken over nothing is stale.
        let first = rebuilding(&ctrl).await;
        assert_eq!(first.started, ["users"]);
        // Asking again about the same source is not another build — but
        // whoever asks hears how the one in flight comes out all the same.
        let second = rebuilding(&ctrl).await;
        assert!(second.started.is_empty());
        assert!(first.outcome.await.unwrap().is_empty(), "nothing failed");
        assert!(second.outcome.await.unwrap().is_empty());
        assert_eq!(stale_reports(&said).last(), Some(&Vec::new()));
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);
        assert!(rebuild(&ctrl).await.is_empty());
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An app whose `users` service exposes `/users` on the gateway the
    /// `edge` service hosts. Returns the app's directory and users' service
    /// config, whose endpoints decide edge's routes.
    fn gateway_app(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("encore_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for name in ["users", "edge"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        std::fs::write(
            dir.join("edge").join("encore.service.json"),
            r#"{ "name": "edge", "lang": "typescript", "gateway": {},
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let users = dir.join("users").join("encore.service.json");
        expose_users(&users, &["/users"]);
        (dir, users)
    }

    /// Writes users' config, exposing a passthrough on edge at each prefix.
    fn expose_users(config: &std::path::Path, prefixes: &[&str]) {
        let specs: Vec<String> = prefixes
            .iter()
            .enumerate()
            .map(|(i, prefix)| {
                format!(r#"{{ "type": "http", "prefix": "{prefix}", "name": "users{i}" }}"#)
            })
            .collect();
        let expose: Vec<String> = prefixes
            .iter()
            .flat_map(|prefix| [prefix.to_string(), format!("{prefix}/{{*rest}}")])
            .map(|path| format!(r#"{{ "gateway": "edge", "path": "{path}" }}"#))
            .collect();
        std::fs::write(
            config,
            format!(
                r#"{{ "name": "users", "lang": "typescript",
                    "dev": {{ "cmd": ["true"] }},
                    "api": {{ "specs": [{}], "expose": [{}] }} }}"#,
                specs.join(", "),
                expose.join(", ")
            ),
        )
        .unwrap();
    }

    /// What the run printed, line by line.
    fn printed(said: &Mutex<Vec<RunMessage>>) -> Vec<String> {
        said.lock()
            .unwrap()
            .iter()
            .filter_map(|msg| match &msg.msg {
                Some(run_message::Msg::Output(o)) if o.unit.is_empty() => {
                    Some(String::from_utf8_lossy(&o.stdout).trim_end().to_string())
                }
                _ => None,
            })
            .collect()
    }

    /// A reload that changes what serves a gateway replaces its listener's
    /// server: a stock gateway a service comes to host is served by that
    /// service's program from then on, not on through the stock route past
    /// its Middleware, and back again.
    #[tokio::test]
    async fn a_reload_reserves_a_gateway_whose_host_changed() {
        let dir = std::env::temp_dir().join(format!("encore_gw_rehost_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for name in ["users", "edge"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        let users = dir.join("users").join("encore.service.json");
        expose_users(&users, &["/users"]);
        let stock = dir.join("edge").join("encore.gateway.json");
        let hosted = dir.join("edge").join("encore.service.json");
        std::fs::write(&stock, r#"{ "name": "edge" }"#).unwrap();

        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier, dir.clone(), None, None);
        parse(&ctrl).await;
        attach(&ctrl, client(1, None)).await;

        let change = |paths: Vec<PathBuf>| {
            let ctrl = ctrl.clone();
            async move {
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Change(paths, tx)).await.unwrap();
                rx.await.unwrap();
                state_of(&ctrl).await;
            }
        };

        // The stock gateway becomes a service's.
        std::fs::remove_file(&stock).unwrap();
        std::fs::write(
            &hosted,
            r#"{ "name": "edge", "lang": "typescript", "gateway": {},
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        change(vec![stock.clone(), hosted.clone()]).await;
        let lines = printed(&said);
        assert!(
            lines
                .iter()
                .any(|l| l == "gateway edge is now served by service edge"),
            "{lines:#?}"
        );

        // And back.
        std::fs::remove_file(&hosted).unwrap();
        std::fs::write(&stock, r#"{ "name": "edge" }"#).unwrap();
        change(vec![stock.clone(), hosted.clone()]).await;
        let lines = printed(&said);
        assert!(
            lines
                .iter()
                .any(|l| l == "gateway edge is now served by Encore's gateway"),
            "{lines:#?}"
        );

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The gateways the run last advertised: the sole gateway's name (empty
    /// when there are several, or none), and every gateway's URL.
    fn advertised(said: &Mutex<Vec<RunMessage>>) -> (String, BTreeMap<String, String>) {
        said.lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|msg| match &msg.msg {
                Some(run_message::Msg::Gateways(gw)) => Some((
                    gw.default_gateway.clone(),
                    gw.urls.clone().into_iter().collect(),
                )),
                _ => None,
            })
            .expect("the run advertised its gateways")
    }

    /// The app's only gateway is advertised as the one a call naming no
    /// gateway reaches, at its own name on the app port. One that declares
    /// several has none (parser ADR 0020); one that removes every gateway
    /// leaves the run with none: Encore adds no gateway of its own.
    #[tokio::test]
    async fn the_sole_gateway_is_advertised_by_its_name() {
        let dir = std::env::temp_dir().join(format!("encore_gw_default_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for name in ["users", "api", "edge"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        std::fs::write(
            dir.join("users").join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let api = dir.join("api").join("encore.gateway.json");
        std::fs::write(&api, r#"{ "name": "api" }"#).unwrap();
        let edge = dir.join("edge").join("encore.gateway.json");

        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier, dir.clone(), None, None);
        parse(&ctrl).await;
        attach(&ctrl, client(1, None)).await;
        let (default, urls) = advertised(&said);
        assert_eq!(default, "api");
        let url = urls["api"].clone();
        assert!(url.starts_with("http://api.localhost:"), "{url}");

        let change = |paths: Vec<PathBuf>| {
            let ctrl = ctrl.clone();
            async move {
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Change(paths, tx)).await.unwrap();
                rx.await.unwrap();
                state_of(&ctrl).await;
            }
        };

        // A second gateway: neither is the app's only one.
        std::fs::write(&edge, r#"{ "name": "edge" }"#).unwrap();
        change(vec![edge.clone()]).await;
        let (default, urls) = advertised(&said);
        assert_eq!(default, "");
        assert_eq!(urls.len(), 2, "{urls:?}");

        // The one left once the other goes is the sole gateway.
        std::fs::remove_file(&api).unwrap();
        change(vec![api.clone()]).await;
        let (default, urls) = advertised(&said);
        assert_eq!(default, "edge");
        assert_eq!(
            urls,
            BTreeMap::from([("edge".to_string(), url.replace("//api.", "//edge."))])
        );

        // With no gateway declared, the run has none.
        std::fs::remove_file(&edge).unwrap();
        change(vec![edge.clone()]).await;
        let (default, urls) = advertised(&said);
        assert_eq!(default, "");
        assert!(urls.is_empty(), "{urls:?}");

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A gateway's program reads its routes as it starts: a change to what
    /// the services expose on the gateway leaves it stale on its config,
    /// however unchanged its own source is, until a client asks for a
    /// rebuild.
    #[tokio::test]
    async fn a_gateway_program_is_stale_when_its_routes_change() {
        let (dir, users) = gateway_app("gw_stale");
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier.clone(), dir.clone(), None, None);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("edge"))).await;
        ensure(&ctrl, "edge").await.unwrap();
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);

        expose_users(&users, &["/users", "/accounts"]);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![users.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        assert_eq!(
            stale_reasons(&said).last().unwrap(),
            &[RunStaleReasons {
                service: "edge".into(),
                reasons: vec![RunStaleReason {
                    kind: RunStaleKind::Config as i32,
                    secrets: Vec::new(),
                    changed: Vec::new(),
                }],
            }]
        );

        let rebuilt = rebuilding(&ctrl).await;
        assert_eq!(rebuilt.started, ["edge"]);
        assert!(rebuilt.outcome.await.unwrap().is_empty(), "nothing failed");
        assert_eq!(stale_reports(&said).last(), Some(&Vec::new()));
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A gateway Encore serves is never stale: a change to its routes or its
    /// CORS policy serves it anew as the change is parsed, on the socket it
    /// has, before any rebuild. A frontend listing it that the same change
    /// declares is allowed at once, though only a rebuild serves it.
    #[tokio::test]
    async fn a_stock_gateway_takes_a_change_without_a_rebuild() {
        let (dir, users) = gateway_app("stock_gw_change");
        let _ = std::fs::remove_file(dir.join("edge").join("encore.service.json"));
        let decl = dir.join("edge").join("encore.gateway.json");
        let write_gateway = |cors: &str| {
            std::fs::write(&decl, format!(r#"{{ "name": "edge", "cors": {cors} }}"#)).unwrap();
        };
        write_gateway(r#"{ "allow_origins_with_credentials": ["https://a.example"] }"#);
        let gateway = Arc::new(RecordingGateway::default());
        let (said, ctrl) = spawn_with(
            Arc::new(FakeReadier::new()),
            dir.clone(),
            None,
            None,
            Arc::new(NoopProxy),
            gateway.clone(),
        );
        let change = |paths: Vec<PathBuf>| {
            let ctrl = ctrl.clone();
            async move {
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Change(paths, tx)).await.unwrap();
                rx.await.unwrap();
            }
        };
        let allows = |served: &(String, Vec<String>, usize), origin: &str| {
            served.1.iter().any(|o| o.starts_with(origin))
        };
        parse(&ctrl).await;
        wait_until(|| gateway.served().len() == 1).await;
        let first = gateway.served()[0].clone();
        assert_eq!(first.0, "edge");
        assert!(allows(&first, "https://a.example"), "{first:?}");

        // More routes on it: served anew with them.
        expose_users(&users, &["/users", "/accounts"]);
        change(vec![users.clone()]).await;
        wait_until(|| gateway.served().len() == 2).await;
        let second = gateway.served()[1].clone();
        assert!(second.2 > first.2, "{first:?} then {second:?}");

        // Another policy, and a frontend added that lists it: served anew
        // with both, the frontend at its name on the app port.
        write_gateway(r#"{ "allow_origins_with_credentials": ["https://b.example"] }"#);
        let web = dir.join("web");
        std::fs::create_dir_all(&web).unwrap();
        let frontend = web.join("encore.frontend.json");
        std::fs::write(
            &frontend,
            r#"{ "name": "web", "lang": "typescript", "gateways": ["edge"] }"#,
        )
        .unwrap();
        change(vec![decl.clone(), frontend]).await;
        wait_until(|| gateway.served().len() == 3).await;
        let third = gateway.served()[2].clone();
        assert!(allows(&third, "https://b.example"), "{third:?}");
        assert!(!allows(&third, "https://a.example"), "{third:?}");
        assert!(allows(&third, "http://web.localhost:"), "{third:?}");

        // None of it waited for a rebuild, and nothing was left stale.
        assert!(stale_reports(&said).iter().all(Vec::is_empty));
        assert!(
            printed(&said)
                .iter()
                .any(|line| line == "gateway edge reloaded its routes and CORS policy")
        );
        // A rebuild, serving the frontend, has nothing to change on it.
        rebuild(&ctrl).await;
        assert_eq!(gateway.served().len(), 3);

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A service's app metadata lists the frontends and gateways its code
    /// names, and those it hosts, read as its process starts: one it does not
    /// name, declared since, changes nothing it was given, so it is not left
    /// stale.
    #[tokio::test]
    async fn a_service_is_given_only_the_frontends_and_gateways_its_code_names() {
        let (dir, api) = users_app("named_components");
        for (name, decl) in [
            ("web", r#"{ "name": "web", "lang": "typescript" }"#),
            ("docs", r#"{ "name": "docs", "lang": "typescript" }"#),
        ] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("encore.frontend.json"), decl).unwrap();
        }
        std::fs::write(
            &api,
            "import * as env from \"@encore.dev/sdk/env\";\n\
             export const web = env.frontend(\"web\").url;\n",
        )
        .unwrap();
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier.clone(), dir.clone(), None, None);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();

        let given = || async {
            let (tx, rx) = oneshot::channel();
            ctrl.send(Control::Given("users".into(), tx)).await.unwrap();
            rx.await.unwrap().expect("users is serving")
        };
        let (gateways, frontends) = given().await;
        assert!(gateways.is_empty(), "{gateways:?}");
        assert_eq!(frontends.keys().collect::<Vec<_>>(), ["web"]);
        assert!(frontends["web"][0].starts_with("http://web.localhost:"));

        // A gateway and a frontend it does not name, declared since.
        let admin = dir.join("admin");
        std::fs::create_dir_all(&admin).unwrap();
        let gateway = admin.join("encore.gateway.json");
        std::fs::write(&gateway, r#"{ "name": "admin" }"#).unwrap();
        let shop = dir.join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        let frontend = shop.join("encore.frontend.json");
        std::fs::write(&frontend, r#"{ "name": "shop", "lang": "typescript" }"#).unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![gateway, frontend], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        let (_, urls) = advertised(&said);
        assert!(urls.contains_key("admin"), "{urls:?}");
        assert!(
            stale_reasons(&said).iter().all(Vec::is_empty),
            "{:?}",
            stale_reasons(&said)
        );
        assert_eq!(given().await, (gateways, frontends));

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_rebuild_that_fails_is_not_tried_again_until_the_source_changes() {
        let (dir, api) = users_app("failed_rebuild");
        // The first start works; every build after it fails.
        let readier = Arc::new(FakeReadier::failing_after(1));
        let (said, ctrl) = spawn_for_clients(readier.clone(), dir.clone(), None, None);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();

        let change = |versioned| {
            let (ctrl, api) = (ctrl.clone(), api.clone());
            async move {
                set_versioned(&api, versioned);
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Change(vec![api], tx)).await.unwrap();
                rx.await.unwrap();
            }
        };
        change(true).await;
        assert_eq!(rebuild(&ctrl).await, ["users"]);
        wait_until(|| readier.count.load(Ordering::SeqCst) == 2).await;
        // The build failed; the previous one keeps serving, still stale.
        ensure(&ctrl, "users")
            .await
            .expect("the previous build serves");
        state_of(&ctrl).await;
        assert!(
            rebuild(&ctrl).await.is_empty(),
            "the same source would fail the same way"
        );
        assert_eq!(readier.count.load(Ordering::SeqCst), 2);
        assert_eq!(
            stale_reports(&said).last(),
            Some(&vec!["users".to_string()])
        );

        // Whoever asks is told it failed, without a build being run to say so.
        let again = rebuilding(&ctrl).await;
        assert!(again.started.is_empty());
        assert_eq!(again.outcome.await.unwrap(), ["users"]);

        // New source is worth another try, and its outcome is heard of too.
        change(false).await;
        let retried = rebuilding(&ctrl).await;
        assert_eq!(retried.started, ["users"]);
        assert_eq!(retried.outcome.await.unwrap(), ["users"]);

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A config file's edit is no source change: nothing is parsed or left
    /// stale, and the new value reaches the live file running services watch —
    /// unless it is wrong, which is a problem until it is fixed, while the
    /// file keeps the last right value. An overlay made, or removed, is taken
    /// in the same way.
    #[tokio::test]
    async fn a_config_edit_reaches_the_live_file_without_a_reparse() {
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let write = |path: &str, text: &str| crate::daemon::config::tests::write(&root, path, text);
        write(
            "orders/encore.service.json",
            r#"{ "name": "orders", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        );
        write(
            "orders/checkout.ts",
            "import { config, type Min } from \"@encore.dev/sdk/config\";\n\
             interface Checkout { max_items: number & Min<1>; }\n\
             export const checkout = config<Checkout>(\"checkout\");\n",
        );
        write("orders/checkout.config.toml", "max_items = 5\n");
        let file = root.join("orders/checkout.config.toml");
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier, root.clone(), None, None);
        parse(&ctrl).await;
        let watched = |path: PathBuf| {
            let ctrl = ctrl.clone();
            async move {
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Watched(vec![path], tx)).await.unwrap();
                rx.await.unwrap();
            }
        };
        let live = crate::daemon::config::live_path(&root);
        let checkout = || {
            let file = encore_appconfig::live::read(&live).unwrap();
            let value = file
                .configs
                .into_iter()
                .find(|c| c.name == "checkout")
                .unwrap()
                .value;
            (file.revision, value)
        };
        let problems = |said: &Mutex<Vec<RunMessage>>| -> Vec<String> {
            said.lock()
                .unwrap()
                .iter()
                .filter_map(|m| match &m.msg {
                    Some(run_message::Msg::Problem(p)) if p.id == CONFIG_PROBLEM => {
                        Some(format!("problem: {}", p.summary))
                    }
                    Some(run_message::Msg::ProblemResolved(r)) if r.id == CONFIG_PROBLEM => {
                        Some("resolved".to_string())
                    }
                    _ => None,
                })
                .collect()
        };

        // The parse gives the first value.
        assert_eq!(
            checkout(),
            ("1".to_string(), serde_json::json!({"max_items": 5}))
        );

        write("orders/checkout.config.toml", "max_items = 0\n");
        watched(file.clone()).await;
        assert_eq!(problems(&said), ["problem: 1 config error"]);
        assert_eq!(checkout().0, "1", "a wrong value is not live");

        write("orders/checkout.config.toml", "max_items = 7\n");
        watched(file.clone()).await;
        assert_eq!(problems(&said), ["problem: 1 config error", "resolved"]);
        assert_eq!(
            checkout(),
            ("2".to_string(), serde_json::json!({"max_items": 7}))
        );

        let overlay = root.join("orders/checkout.local.config.toml");
        write("orders/checkout.local.config.toml", "max_items = 9\n");
        watched(overlay.clone()).await;
        assert_eq!(
            checkout(),
            ("3".to_string(), serde_json::json!({"max_items": 9}))
        );
        std::fs::remove_file(&overlay).unwrap();
        watched(overlay).await;
        assert_eq!(
            checkout(),
            ("4".to_string(), serde_json::json!({"max_items": 7}))
        );

        assert!(reloads(&said).is_empty(), "nothing was parsed");
        assert!(stale_reports(&said).is_empty(), "nothing was left stale");
        stop(&ctrl).await;
        let _ = std::fs::remove_file(&live);
    }

    #[tokio::test]
    async fn a_change_nobody_is_there_for_is_parsed_when_somebody_is() {
        let (dir, api) = users_app("deferred");
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier.clone(), dir.clone(), None, None);
        parse(&ctrl).await;
        // Started for a request, with no client attached.
        ensure(&ctrl, "users").await.unwrap();

        // The watcher reports changes, twice. With nobody attached they are
        // noted, not parsed.
        for versioned in [true, false, true] {
            set_versioned(&api, versioned);
            let (tx, rx) = oneshot::channel();
            ctrl.send(Control::Watched(vec![api.clone()], tx))
                .await
                .unwrap();
            rx.await.unwrap();
        }
        assert!(reloads(&said).is_empty(), "nothing was parsed for nobody");
        assert!(stale_reports(&said).is_empty());

        // A client attaches: the changes are parsed, once, and it learns what
        // they left stale.
        attach(&ctrl, client(1, None)).await;
        let parsed = reloads(&said);
        assert_eq!(parsed.len(), 2, "one reload: its start and its end");
        assert_eq!(parsed[1].affected, ["users"]);
        assert_eq!(stale_reports(&said), [vec!["users".to_string()]]);

        // With a client attached, a change is parsed as it comes.
        set_versioned(&api, false);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Watched(vec![api.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        assert_eq!(reloads(&said).len(), 4);

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn migrating_a_database_parses_a_change_nobody_was_there_for() {
        let (dir, api) = users_app("migrate_deferred");
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier, dir.clone(), None, None);
        parse(&ctrl).await;
        set_versioned(&api, true);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Watched(vec![api], tx)).await.unwrap();
        rx.await.unwrap();
        assert!(reloads(&said).is_empty(), "nothing was parsed for nobody");

        // Which database there is to migrate is the source's as it is now.
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::MigrateDatabase("users-db".into(), tx))
            .await
            .unwrap();
        assert!(matches!(
            rx.await.unwrap(),
            Err(DbResolveError::UnknownDatabase(_))
        ));
        assert_eq!(reloads(&said).len(), 2, "one reload: its start and its end");

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_service_stopped_while_stale_starts_from_the_source_as_it_is() {
        let (dir, api) = users_app("cold_fresh");
        let readier = Arc::new(FakeReadier::new());
        let (said, ctrl) = spawn_for_clients(readier.clone(), dir.clone(), None, None);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("users"))).await;
        ensure(&ctrl, "users").await.unwrap();

        set_versioned(&api, true);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![api.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        assert_eq!(
            stale_reports(&said).last(),
            Some(&vec!["users".to_string()])
        );

        // Stopped, it is no longer stale: there is no old build left to be on.
        detach(&ctrl, 1).await;
        assert_eq!(stale_reports(&said).last(), Some(&Vec::new()));
        // And what starts next is built from the source as it is, so there is
        // nothing to rebuild.
        ensure(&ctrl, "users").await.unwrap();
        assert!(rebuild(&ctrl).await.is_empty());
        assert_eq!(stale_reports(&said).last(), Some(&Vec::new()));

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_database_whose_cluster_was_stopped_is_started_again_on_next_use() {
        // A no-op provisioner so bringing up the database unit doesn't touch a
        // real Postgres server.
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            Arc::new(NoopProvisioner),
        );
        // An app root of its own, and so a cluster of its own: the stop is
        // announced to every run in the process, and only this one should
        // take it for its cluster.
        let app_root = PathBuf::from("/nonexistent/encore-cluster-stopped-test");
        let cluster_id = namespace::cluster_id_for(&app_root);
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root,
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: Some(meta_with_service_and_db("users", "users-db")),
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: false,
            idle: None,
            fronts_after: 0,
        });
        let states = Arc::new(Mutex::new(Vec::new()));
        let seen = states.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(run_message::Msg::DatabaseState(db)) = item.unwrap().msg {
                    seen.lock().unwrap().push(db.state);
                }
            }
        });

        ensure_db(&ctrl, "users-db")
            .await
            .expect("database resolves");

        // The daemon stops the cluster for being idle. The run forgets how the
        // database is reached, and says it is cold again…
        crate::daemon::infra::postgres::usage::ClusterUsage::global().announce_stopped(&cluster_id);
        wait_until(|| states.lock().unwrap().last() == Some(&(RunUnitState::Inactive as i32)))
            .await;

        // …so the next connection brings it up again rather than being handed
        // an address nothing listens on.
        ensure_db(&ctrl, "users-db")
            .await
            .expect("database resolves again");
        let active = RunUnitState::Active as i32;
        wait_until(|| states.lock().unwrap().last() == Some(&active)).await;
        let starting = RunUnitState::Starting as i32;
        let inactive = RunUnitState::Inactive as i32;
        // Cold first: a serving run says what is not started yet.
        assert_eq!(
            *states.lock().unwrap(),
            [inactive, starting, active, inactive, starting, active]
        );

        stop(&ctrl).await;
    }

    #[tokio::test]
    async fn a_database_added_while_the_run_is_up_can_be_started() {
        let (dir, api) = users_app("db_added");
        let declare = |names: &[&str]| {
            let dbs: String = names
                .iter()
                .map(|n| format!("export const {n} = new Database(\"{n}\", {{}});\n"))
                .collect();
            std::fs::write(
                &api,
                format!("import {{ Database }} from \"@encore.dev/sdk/storage/postgres\";\n{dbs}"),
            )
            .unwrap();
        };
        declare(&["users"]);
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            Arc::new(NoopProvisioner),
        );
        let (_out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: false,
            idle: None,
            fronts_after: 0,
        });
        parse(&ctrl).await;
        // Starting one database installs the infrastructure units.
        ensure_db(&ctrl, "users").await.expect("users resolves");

        // A database declared after that has a unit of its own all the same.
        declare(&["users", "orders"]);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![api.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        ensure_db(&ctrl, "orders").await.expect("orders resolves");

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A database taken out of the app is forgotten: its problem with it
    /// goes, and declared again it is provisioned again, not handed the
    /// backend it had.
    #[tokio::test]
    async fn a_removed_database_is_forgotten() {
        let (dir, api) = users_app("db_removed");
        let declare = |names: &[&str]| {
            let dbs: String = names
                .iter()
                .map(|n| format!("export const {n} = new Database(\"{n}\", {{}});\n"))
                .collect();
            std::fs::write(
                &api,
                format!("import {{ Database }} from \"@encore.dev/sdk/storage/postgres\";\n{dbs}"),
            )
            .unwrap();
        };
        let provisioner = Arc::new(MigrationsFail {
            failures: 1,
            calls: AtomicUsize::new(0),
        });
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            provisioner.clone(),
        );
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: false,
            idle: None,
            fronts_after: 0,
        });
        let resolved = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = resolved.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(run_message::Msg::ProblemResolved(r)) = item.unwrap().msg {
                    seen.lock().unwrap().push(r.id);
                }
            }
        });
        let change = |declared: &[&str]| {
            declare(declared);
            let ctrl = ctrl.clone();
            let api = api.clone();
            async move {
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Change(vec![api], tx)).await.unwrap();
                rx.await.unwrap();
            }
        };
        declare(&["users", "orders"]);
        parse(&ctrl).await;

        // Its first start fails, which is a problem with it; taken out of the
        // app, it is not.
        assert!(ensure_db(&ctrl, "orders").await.is_err());
        change(&["users"]).await;
        wait_until(|| {
            resolved
                .lock()
                .unwrap()
                .iter()
                .any(|id| id == "database/orders")
        })
        .await;

        // Up, taken out and declared again, it is provisioned again.
        change(&["users", "orders"]).await;
        ensure_db(&ctrl, "orders").await.expect("orders resolves");
        assert_eq!(provisioner.calls.load(Ordering::SeqCst), 2);
        change(&["users"]).await;
        change(&["users", "orders"]).await;
        ensure_db(&ctrl, "orders").await.expect("orders resolves");
        assert_eq!(provisioner.calls.load(Ordering::SeqCst), 3);

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Records the migrations directory of each database it provisions.
    #[derive(Default)]
    struct RecordingProvisioner {
        dirs: Mutex<Vec<Option<PathBuf>>>,
    }

    #[async_trait]
    impl crate::daemon::infra::postgres::setup::DatabaseProvisioner for RecordingProvisioner {
        async fn provision(
            &self,
            setup: &crate::daemon::infra::postgres::setup::DatabaseSetup<'_>,
        ) -> Result<(), crate::daemon::infra::postgres::setup::SetupError> {
            let dir = setup.migrations.map(|m| m.dir.clone());
            self.dirs.lock().unwrap().push(dir);
            Ok(())
        }

        async fn grant_services(
            &self,
            _setup: &crate::daemon::infra::postgres::setup::DatabaseSetup<'_>,
            _access: &pg_roles::AppAccess,
        ) -> Result<(), crate::daemon::infra::postgres::setup::SetupError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_stopped_database_given_migrations_starts_with_them() {
        let (dir, api) = users_app("db_given_migrations");
        let migrations = dir.join("users").join("migrations");
        std::fs::create_dir_all(&migrations).unwrap();
        std::fs::write(
            migrations.join("1_create.up.sql"),
            "CREATE TABLE orders ();",
        )
        .unwrap();
        let declare = |orders: &str| {
            std::fs::write(
                &api,
                format!(
                    "import {{ Database }} from \"@encore.dev/sdk/storage/postgres\";\n\
                     export const users = new Database(\"users\", {{}});\n\
                     export const orders = new Database(\"orders\", {orders});\n"
                ),
            )
            .unwrap();
        };
        declare("{}");
        let provisioner = Arc::new(RecordingProvisioner::default());
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            provisioner.clone(),
        );
        let (_out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: false,
            idle: None,
            fronts_after: 0,
        });
        parse(&ctrl).await;
        // Starting one database installs every database's unit, `orders`'
        // with no migrations: it has none yet.
        ensure_db(&ctrl, "users").await.expect("users resolves");

        // Its first migrations arrive while it is still stopped.
        declare("{ migrations: \"./migrations\" }");
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![api.clone()], tx))
            .await
            .unwrap();
        rx.await.unwrap();
        ensure_db(&ctrl, "orders").await.expect("orders resolves");

        let dirs = provisioner.dirs.lock().unwrap().clone();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        assert_eq!(dirs[0], None, "users has no migrations");
        assert!(
            dirs[1]
                .as_ref()
                .is_some_and(|d| d.ends_with("users/migrations")),
            "orders is migrated on its start: {dirs:?}"
        );

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_frontend_slow_to_stop_holds_up_neither_the_run_nor_its_own_restart() {
        // An app with one frontend whose "dev server" takes its time over
        // being asked to stop, as a real one draining connections may.
        let dir = std::env::temp_dir().join(format!("encore_frontend_slow_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let web = dir.join("web");
        std::fs::create_dir_all(&web).unwrap();
        write_dev_server(&web);
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd":
                ["sh", "-c", "trap 'sleep 0.6; exit 0' TERM; python3 server.py & wait"] } }"#,
        )
        .unwrap();
        std::fs::write(web.join("app.ts"), "export const version = 1;\n").unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let ports = Arc::new(RecordingPorts::default());
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: Arc::new(FakeReadier::new()),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: ports.clone(),
            env: None,
            frontends: false,
            idle: None,
            fronts_after: 0,
        });
        // The frontend's states, as the run reports them.
        let states = Arc::new(Mutex::new(Vec::new()));
        let seen = states.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(run_message::Msg::ServiceState(s)) = item.unwrap().msg
                    && s.frontend
                    && s.name == "web"
                {
                    seen.lock().unwrap().push(s.state);
                }
            }
        });
        let last = |state: RunUnitState| states.lock().unwrap().last() == Some(&(state as i32));
        let frontends = |id| super::super::Attach {
            frontends: true,
            ..client(id, None)
        };
        parse(&ctrl).await;

        // A client that wants the frontends brings the dev server up.
        attach(&ctrl, frontends(1)).await;
        wait_until(|| last(RunUnitState::Active)).await;
        // Give the shell a moment to install its trap.
        tokio::time::sleep(Duration::from_millis(200)).await;

        // The client leaves, and another arrives at once, while the dev server
        // is still on its way down. Neither waits for it: the run answers
        // straight away, though the old instance has most of its exit ahead.
        let began = std::time::Instant::now();
        detach(&ctrl, 1).await;
        attach(&ctrl, frontends(2)).await;
        assert_eq!(state_of(&ctrl).await, Some(State::Running));
        assert!(
            began.elapsed() < Duration::from_millis(400),
            "the run stood still for {:?}",
            began.elapsed()
        );

        // A new dev server comes up at once, beside the old one still on its
        // way down: on a port of its own, behind the same stable port.
        wait_until(|| {
            states
                .lock()
                .unwrap()
                .iter()
                .filter(|s| **s == RunUnitState::Active as i32)
                .count()
                == 2
        })
        .await;
        assert!(
            began.elapsed() < Duration::from_millis(600),
            "the new dev server waited for the old: {:?}",
            began.elapsed()
        );
        let seen: Vec<i32> = states.lock().unwrap().clone();
        assert_eq!(
            seen,
            [
                // Cold, where its front was bound.
                RunUnitState::Inactive,
                RunUnitState::Starting,
                RunUnitState::Active,
                // Stopped, as the run says: the old dev server's own way
                // down is not the frontend's.
                RunUnitState::Inactive,
                RunUnitState::Starting,
                RunUnitState::Active,
            ]
            .map(|state| state as i32)
        );
        assert_eq!(
            ports.records.lock().unwrap().len(),
            1,
            "it came back on the stable port it had"
        );

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A frontend retried after it failed to start is the run's to keep track
    /// of, like any it starts: once up and quiet, it is stopped as idle.
    #[tokio::test]
    async fn a_retried_frontend_is_kept_track_of() {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).unwrap();
        write_dev_server(&web);
        // Fails the first time, and listens after that.
        std::fs::write(
            web.join("first.py"),
            "import os, sys\n\
             if not os.path.exists('ran'):\n\
             \x20   open('ran', 'w').close()\n\
             \x20   sys.exit(1)\n\
             exec(open('server.py').read())\n",
        )
        .unwrap();
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["python3", "first.py"] } }"#,
        )
        .unwrap();
        let (out_rx, ctrl) = spawn_inner(on_demand_params(
            dir.path().to_path_buf(),
            Arc::new(RecordingPorts::default()),
            Arc::new(FakeReadier::new()),
            Some(Duration::from_millis(300)),
        ));
        let (output, drainer) = drain_into(out_rx);
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();
        let command = |cmd| ctrl.send(Control::Command(RunCommand { cmd: Some(cmd) }));
        parse(&ctrl).await;
        command(run_command::Cmd::Restart(RunRestart { unit: "web".into() }))
            .await
            .unwrap();
        wait_until(|| web.join("ran").exists()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        command(run_command::Cmd::Retry(crate::daemon::pb::RunRetry {
            unit: "web".into(),
        }))
        .await
        .unwrap();
        wait_until(|| count("stopped frontend web: idle") >= 1).await;

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A rebuild that fails to start is reported as it is: the service goes
    /// on serving from its previous build, said to be on it, and the failure
    /// is a problem.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebuild_that_fails_to_start_shows_the_previous_build_serving() {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users");
        std::fs::create_dir_all(&users).unwrap();
        write_dev_server(&users);
        let config = users.join("encore.service.json");
        std::fs::write(
            &config,
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["python3", "server.py"] } }"#,
        )
        .unwrap();
        let (mut out_rx, ctrl) = spawn_over_dir(dir.path().to_path_buf());
        let said = Arc::new(Mutex::new(Vec::<run_message::Msg>::new()));
        let seen = said.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(msg) = item.unwrap().msg {
                    seen.lock().unwrap().push(msg);
                }
            }
        });
        parse(&ctrl).await;
        ensure(&ctrl, "users").await.expect("users starts");

        // A new build that exits as it starts.
        std::fs::write(
            &config,
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["sh", "-c", "exit 3"] } }"#,
        )
        .unwrap();
        reload(&ctrl, vec![config]).await;

        let problem = || {
            said.lock().unwrap().iter().any(|m| {
                matches!(m, run_message::Msg::Problem(p) if p.id == "startup/users" && p.previous_build)
            })
        };
        wait_until(problem).await;
        let last = said
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|m| match m {
                run_message::Msg::ServiceState(s) if s.name == "users" && !s.frontend => {
                    Some(s.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            (last.state, last.previous_build),
            (RunUnitState::Active as i32, true),
            "{last:?}"
        );

        stop(&ctrl).await;
    }

    /// A service's `dev.before` runs in its root before its process starts,
    /// and its `dev.after` once the run has stopped it, told no exit code of
    /// its own; a `before` that fails fails the start as a failed build does,
    /// and the process never runs.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_services_dev_hooks_run_around_its_process() {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users");
        std::fs::create_dir_all(&users).unwrap();
        write_dev_server(&users);
        std::fs::write(
            users.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": {
                    "before": { "command": "echo \"before $WHO\" >> journal", "env": { "WHO": "me" } },
                    "after": "echo \"after=$ENCORE_EXIT_CODE\" >> journal",
                    "cmd": ["sh", "-c", "echo start >> journal; exec python3 server.py"]
                } }"#,
        )
        .unwrap();
        let orders = dir.path().join("orders");
        std::fs::create_dir_all(&orders).unwrap();
        std::fs::write(
            orders.join("encore.service.json"),
            r#"{ "name": "orders", "lang": "typescript",
                "dev": { "before": "exit 4", "cmd": ["sh", "-c", "echo start >> journal"] } }"#,
        )
        .unwrap();
        let (mut out_rx, ctrl) = spawn_over_dir(dir.path().to_path_buf());
        let drainer = tokio::spawn(async move { while out_rx.recv().await.is_some() {} });
        parse(&ctrl).await;

        let journal = |svc: &std::path::Path| {
            std::fs::read_to_string(svc.join("journal")).unwrap_or_default()
        };
        ensure(&ctrl, "users").await.expect("users starts");
        assert_eq!(journal(&users), "before me\nstart\n");

        let err = ensure(&ctrl, "orders")
            .await
            .expect_err("orders fails to start");
        assert!(err.to_string().contains("exit 4"), "{err}");
        assert_eq!(journal(&orders), "", "its process never ran");

        stop(&ctrl).await;
        assert_eq!(journal(&users), "before me\nstart\nafter=\n");
        drainer.abort();
    }

    /// A service taken out of the app is stopped and forgotten: a client is
    /// told it is gone, and a request for it is refused rather than starting
    /// it again at the address it had.
    #[tokio::test]
    async fn a_removed_service_is_forgotten_and_not_started_again() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["users", "orders"] {
            let svc = dir.path().join(name);
            std::fs::create_dir_all(&svc).unwrap();
            std::fs::write(
                svc.join("encore.service.json"),
                format!(
                    r#"{{ "name": "{name}", "lang": "typescript",
                        "dev": {{ "cmd": ["true"] }} }}"#
                ),
            )
            .unwrap();
        }
        let readier = Arc::new(FakeReadier::new());
        let (mut out_rx, ctrl) = spawn_inner(on_demand_params(
            dir.path().to_path_buf(),
            Arc::new(RecordingPorts::default()),
            readier.clone(),
            None,
        ));
        let said = Arc::new(Mutex::new(Vec::<RunServiceState>::new()));
        let seen = said.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(run_message::Msg::ServiceState(s)) = item.unwrap().msg {
                    seen.lock().unwrap().push(s);
                }
            }
        });
        parse(&ctrl).await;
        ensure(&ctrl, "users").await.expect("users starts");

        let gone = dir.path().join("users").join("encore.service.json");
        std::fs::remove_dir_all(dir.path().join("users")).unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![gone], tx)).await.unwrap();
        rx.await.unwrap();

        wait_until(|| {
            said.lock()
                .unwrap()
                .iter()
                .any(|s| s.name == "users" && s.removed)
        })
        .await;
        assert!(
            matches!(
                ensure(&ctrl, "users").await,
                Err(ResolveError::UnknownService(name)) if name == "users"
            ),
            "a removed service was started again"
        );
        assert_eq!(readier.count.load(Ordering::SeqCst), 1);

        stop(&ctrl).await;
    }

    /// A client's service set is worked out again after each change: a
    /// service added that it selects is started and kept up, without the
    /// client attaching again.
    #[tokio::test]
    async fn a_service_added_that_a_clients_set_selects_is_kept_up() {
        let dir = tempfile::tempdir().unwrap();
        let declare = |name: &str| {
            let svc = dir.path().join(name);
            std::fs::create_dir_all(&svc).unwrap();
            let config = svc.join("encore.service.json");
            std::fs::write(
                &config,
                format!(
                    r#"{{ "name": "{name}", "lang": "typescript",
                        "dev": {{ "cmd": ["true"] }} }}"#
                ),
            )
            .unwrap();
            config
        };
        declare("users");
        let readier = Arc::new(FakeReadier::new());
        let params = on_demand_params(
            dir.path().to_path_buf(),
            Arc::new(RecordingPorts::default()),
            readier.clone(),
            None,
        );
        let kept_up = params.kept_up.clone();
        let (out_rx, ctrl) = spawn_inner(params);
        let (_output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("all()"))).await;
        wait_until(|| readier.count.load(Ordering::SeqCst) == 1).await;

        let config = declare("orders");
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![config], tx)).await.unwrap();
        rx.await.unwrap();

        wait_until(|| readier.units.lock().unwrap().iter().any(|u| u == "orders")).await;
        let kept = kept_up.lock().unwrap().get(&1).cloned().unwrap_or_default();
        assert_eq!(kept, ["orders", "users"]);

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A service a client's service set no longer selects after a change is
    /// stopped, as it is when the client detaches.
    #[tokio::test]
    async fn a_service_a_clients_set_no_longer_selects_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let declare = |name: &str, lang: &str| {
            let svc = dir.path().join(name);
            std::fs::create_dir_all(&svc).unwrap();
            let config = svc.join("encore.service.json");
            std::fs::write(
                &config,
                format!(
                    r#"{{ "name": "{name}", "lang": "{lang}",
                        "dev": {{ "cmd": ["true"] }} }}"#
                ),
            )
            .unwrap();
            config
        };
        declare("users", "typescript");
        declare("orders", "typescript");
        let readier = Arc::new(FakeReadier::new());
        let params = on_demand_params(
            dir.path().to_path_buf(),
            Arc::new(RecordingPorts::default()),
            readier.clone(),
            None,
        );
        let kept_up = params.kept_up.clone();
        let (out_rx, ctrl) = spawn_inner(params);
        let (output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("lang(typescript)"))).await;
        wait_until(|| output.lock().unwrap().matches("started service").count() == 2).await;

        let config = declare("orders", "python");
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![config], tx)).await.unwrap();
        rx.await.unwrap();

        wait_until(|| {
            output
                .lock()
                .unwrap()
                .contains("stopped service orders: nothing keeps it up")
        })
        .await;
        let kept = kept_up.lock().unwrap().get(&1).cloned().unwrap_or_default();
        assert_eq!(kept, ["users"]);
        assert!(!output.lock().unwrap().contains("stopped service users"));

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A name in a client's service set that no service has is said, with
    /// the name meant, and the rest of the set is started and kept up.
    #[tokio::test]
    async fn an_unknown_name_in_a_clients_set_is_said_and_the_rest_started() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["users", "billing"] {
            let svc = dir.path().join(name);
            std::fs::create_dir_all(&svc).unwrap();
            std::fs::write(
                svc.join("encore.service.json"),
                format!(
                    r#"{{ "name": "{name}", "lang": "typescript",
                        "dev": {{ "cmd": ["true"] }} }}"#
                ),
            )
            .unwrap();
        }
        let readier = Arc::new(FakeReadier::new());
        let params = on_demand_params(
            dir.path().to_path_buf(),
            Arc::new(RecordingPorts::default()),
            readier.clone(),
            None,
        );
        let kept_up = params.kept_up.clone();
        let (out_rx, ctrl) = spawn_inner(params);
        let (output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("users | billng"))).await;

        wait_until(|| readier.count.load(Ordering::SeqCst) == 1).await;
        let kept = kept_up.lock().unwrap().get(&1).cloned().unwrap_or_default();
        assert_eq!(kept, ["users"]);
        wait_until(|| {
            output
                .lock()
                .unwrap()
                .contains("service set: unknown service `billng`; did you mean `billing`?")
        })
        .await;

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A service a client's service set names that is removed from the app
    /// leaves the rest of the set when it is worked out again after a change:
    /// it goes on selecting what it does, a service added that it selects
    /// too, and the removed one is not said on every change.
    #[tokio::test]
    async fn a_removed_service_a_clients_set_names_leaves_the_rest_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let declare = |name: &str| {
            let svc = dir.path().join(name);
            std::fs::create_dir_all(&svc).unwrap();
            let config = svc.join("encore.service.json");
            std::fs::write(
                &config,
                format!(
                    r#"{{ "name": "{name}", "lang": "typescript",
                        "dev": {{ "cmd": ["true"] }} }}"#
                ),
            )
            .unwrap();
            config
        };
        declare("users");
        let removed = declare("billing");
        let readier = Arc::new(FakeReadier::new());
        let params = on_demand_params(
            dir.path().to_path_buf(),
            Arc::new(RecordingPorts::default()),
            readier.clone(),
            None,
        );
        let kept_up = params.kept_up.clone();
        let (out_rx, ctrl) = spawn_inner(params);
        let (output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some(r#"billing | glob:"u*""#))).await;
        wait_until(|| readier.count.load(Ordering::SeqCst) == 2).await;

        std::fs::remove_dir_all(dir.path().join("billing")).unwrap();
        let added = declare("uploads");
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![removed, added], tx))
            .await
            .unwrap();
        rx.await.unwrap();

        wait_until(|| readier.units.lock().unwrap().iter().any(|u| u == "uploads")).await;
        let kept = kept_up.lock().unwrap().get(&1).cloned().unwrap_or_default();
        assert_eq!(kept, ["uploads", "users"]);
        assert!(!output.lock().unwrap().contains("unknown service"));

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A reset starts again what a client's service set selects, though a
    /// service it names has been removed since the client attached, and says
    /// the removed one.
    #[tokio::test]
    async fn a_reset_starts_the_rest_of_a_set_naming_a_removed_service() {
        let dir = tempfile::tempdir().unwrap();
        let declare = |name: &str| {
            let svc = dir.path().join(name);
            std::fs::create_dir_all(&svc).unwrap();
            let config = svc.join("encore.service.json");
            std::fs::write(
                &config,
                format!(
                    r#"{{ "name": "{name}", "lang": "typescript",
                        "dev": {{ "cmd": ["true"] }} }}"#
                ),
            )
            .unwrap();
            config
        };
        declare("users");
        let removed = declare("billing");
        let readier = Arc::new(FakeReadier::new());
        let params = on_demand_params(
            dir.path().to_path_buf(),
            Arc::new(RecordingPorts::default()),
            readier.clone(),
            None,
        );
        let kept_up = params.kept_up.clone();
        let (out_rx, ctrl) = spawn_inner(params);
        let (output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        attach(&ctrl, client(1, Some("billing | users"))).await;
        wait_until(|| readier.count.load(Ordering::SeqCst) == 2).await;

        std::fs::remove_dir_all(dir.path().join("billing")).unwrap();
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Change(vec![removed], tx)).await.unwrap();
        rx.await.unwrap();

        let (tx, reset) = oneshot::channel();
        ctrl.send(Control::Reset(None, None, tx)).await.unwrap();
        reset.await.unwrap();

        wait_until(|| readier.count.load(Ordering::SeqCst) == 3).await;
        let kept = kept_up.lock().unwrap().get(&1).cloned().unwrap_or_default();
        assert_eq!(kept, ["users"]);
        assert!(
            output
                .lock()
                .unwrap()
                .contains("service set: unknown service `billing`")
        );

        stop(&ctrl).await;
        drainer.abort();
    }

    /// While a restarted frontend's new dev server comes up, the one it
    /// replaces goes on answering on the stable port; once the new one
    /// listens, it takes over there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restarted_frontend_is_answered_by_the_old_dev_server_until_the_new_listens() {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::write(web.join("index.html"), "hello from web\n").unwrap();
        // A dev server that takes a while to listen. It holds its port
        // meanwhile, bound but not listening: free, the port could be taken
        // by another test's server, whose answer to the readiness probe would
        // pass for this one coming up. The probe tries both loopback
        // addresses, so it holds both.
        std::fs::write(
            web.join("slow.py"),
            "import os, socket, time\n\
             from http.server import HTTPServer, SimpleHTTPRequestHandler\n\
             port = int(os.environ['PORT'])\n\
             v6 = socket.socket(socket.AF_INET6)\n\
             try:\n\
             \x20   v6.bind(('::1', port))\n\
             except OSError:\n\
             \x20   pass\n\
             server = HTTPServer(('127.0.0.1', port), SimpleHTTPRequestHandler, bind_and_activate=False)\n\
             server.server_bind()\n\
             time.sleep(0.8)\n\
             server.server_activate()\n\
             server.serve_forever()\n",
        )
        .unwrap();
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["python3", "slow.py"] } }"#,
        )
        .unwrap();
        let ports = Arc::new(RecordingPorts::default());
        let (out_rx, ctrl) = spawn_inner(on_demand_params(
            dir.path().to_path_buf(),
            ports.clone(),
            Arc::new(FakeReadier::new()),
            None,
        ));
        let (output, drainer) = drain_into(out_rx);
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();
        parse(&ctrl).await;
        let stable = SocketAddr::from(([127, 0, 0, 1], ports.records.lock().unwrap()[0].1));
        let page = http_get(stable, "/", &[]).await;
        assert!(page.ends_with("hello from web\n"), "{page}");

        ctrl.send(Control::Command(RunCommand {
            cmd: Some(run_command::Cmd::Restart(crate::daemon::pb::RunRestart {
                unit: "web".into(),
            })),
        }))
        .await
        .unwrap();
        // The new one is still on its way: the old one answers, at once.
        let began = std::time::Instant::now();
        let page = http_get(stable, "/", &[]).await;
        assert!(page.ends_with("hello from web\n"), "{page}");
        assert!(
            began.elapsed() < Duration::from_millis(500),
            "the request waited for the new dev server: {:?}",
            began.elapsed()
        );
        assert_eq!(count("frontend web running at"), 1);

        wait_until(|| count("frontend web running at") == 2).await;
        let page = http_get(stable, "/", &[]).await;
        assert!(page.ends_with("hello from web\n"), "{page}");

        stop(&ctrl).await;
        drainer.abort();
    }

    #[tokio::test]
    async fn a_client_stops_and_restarts_a_frontend() {
        let dir = std::env::temp_dir().join(format!("encore_frontend_stop_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let web = dir.join("web");
        std::fs::create_dir_all(&web).unwrap();
        write_dev_server(&web);
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["python3", "server.py"] } }"#,
        )
        .unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        // Its stable port, one no other process is handed while it is down.
        let ports = Arc::new(RecordingPorts::default());
        let (port, _claim) = port_below_ephemeral();
        ports.record("web", port);
        let (mut out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: Arc::new(FakeReadier::new()),
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: ports.clone(),
            env: None,
            frontends: false,
            idle: None,
            fronts_after: 0,
        });
        // The frontend's states, as the run reports them.
        let said = Arc::new(Mutex::new(Vec::<RunServiceState>::new()));
        let seen = said.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(run_message::Msg::ServiceState(s)) = item.unwrap().msg
                    && s.frontend
                    && s.name == "web"
                {
                    seen.lock().unwrap().push(s);
                }
            }
        });
        let last = |state: RunUnitState| {
            said.lock().unwrap().last().map(|s| s.state) == Some(state as i32)
        };
        let command = |cmd| ctrl.send(Control::Command(RunCommand { cmd: Some(cmd) }));
        parse(&ctrl).await;
        attach(
            &ctrl,
            super::super::Attach {
                frontends: true,
                ..client(1, None)
            },
        )
        .await;
        wait_until(|| last(RunUnitState::Active)).await;

        // Stopped, it is down, said to have been stopped by the daemon, and
        // stays down though a client wants the frontends up.
        let actives = || {
            said.lock()
                .unwrap()
                .iter()
                .filter(|s| s.state == RunUnitState::Active as i32)
                .count()
        };
        command(run_command::Cmd::Stop(RunStop { unit: "web".into() }))
            .await
            .unwrap();
        wait_until(|| last(RunUnitState::Inactive)).await;
        let last_exit = said.lock().unwrap().last().unwrap().last_exit;
        assert_eq!(
            last_exit.map(|e| e.reason),
            Some(RunExitReason::Stopped as i32)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(last(RunUnitState::Inactive));
        // A client that arrives wanting the frontends brings it up, as one
        // wanting a stopped service does.
        detach(&ctrl, 1).await;
        attach(
            &ctrl,
            super::super::Attach {
                frontends: true,
                ..client(2, None)
            },
        )
        .await;
        wait_until(|| actives() == 2).await;

        // Restarted, it comes back, on the port it had.
        command(run_command::Cmd::Restart(crate::daemon::pb::RunRestart {
            unit: "web".into(),
        }))
        .await
        .unwrap();
        wait_until(|| actives() == 3).await;
        assert_eq!(
            ports.records.lock().unwrap().len(),
            1,
            "it came back on the port it had"
        );

        stop(&ctrl).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The spawn parameters of a run over `dir` with test stand-ins, keeping
    /// nothing up itself, its frontends' stable ports recorded in `ports`.
    fn on_demand_params(
        dir: PathBuf,
        ports: Arc<RecordingPorts>,
        readier: Arc<FakeReadier>,
        idle: Option<Duration>,
    ) -> SpawnParams {
        SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra: InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432"))),
            app_root: dir,
            readier,
            gateway: Arc::new(NoopGateway),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: ports,
            env: None,
            frontends: false,
            idle,
            fronts_after: 0,
        }
    }

    /// The app port reaches each part of the app by its name: a frontend
    /// whole by the name in its host, started for the request; a gateway by
    /// its path, the segment taken off; and `/` lists them. A frontend's
    /// name in a path, and a name that names nothing, are pages saying so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_app_port_reaches_each_part_of_the_app_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::write(web.join("index.html"), "hello from web\n").unwrap();
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api"], "dev": { "cmd":
                ["python3", "-m", "http.server", "${port}", "--bind", "127.0.0.1"] } }"#,
        )
        .unwrap();
        let api = dir.path().join("api");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::write(api.join("encore.gateway.json"), r#"{ "name": "api" }"#).unwrap();
        let ports = Arc::new(RecordingPorts::default());
        let mut params = on_demand_params(
            dir.path().to_path_buf(),
            ports.clone(),
            Arc::new(FakeReadier::new()),
            None,
        );
        params.proxy = Arc::new(PingoraProxyServer);
        params.gateway = Arc::new(PingoraGatewayServer);
        let (out_rx, ctrl) = spawn_inner(params);
        let (output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        let listening = "app port listening on ";
        wait_until(|| output.lock().unwrap().contains(listening)).await;
        let app: SocketAddr = {
            let output = output.lock().unwrap();
            let line = output.lines().find_map(|l| l.strip_prefix(listening));
            line.unwrap().trim().parse().unwrap()
        };
        wait_until(|| output.lock().unwrap().contains("gateway api listening on ")).await;
        let host = format!("localhost:{}", app.port());
        let body = |resp: &str| resp.split_once("\r\n\r\n").unwrap().1.to_string();

        // A frontend by its name, started for the request.
        let named = format!("web.localhost:{}", app.port());
        let page = http_get(app, "/", &[("host", named.as_str())]).await;
        assert!(page.ends_with("hello from web\n"), "{page}");

        // The index, as JSON when asked.
        let index = http_get(
            app,
            "/",
            &[("host", host.as_str()), ("accept", "application/json")],
        )
        .await;
        assert!(index.starts_with("HTTP/1.1 200"), "{index}");
        let index: serde_json::Value = serde_json::from_str(&body(&index)).unwrap();
        let fallback = format!("http://localhost:{}", ports.lookup("web").unwrap());
        let components = index["components"].as_array().unwrap();
        assert!(
            components.iter().any(|c| c["name"] == "web"
                && c["running"] == true
                && c["urls"][1] == fallback.as_str()),
            "{index}"
        );
        assert!(
            components
                .iter()
                .any(|c| c["name"] == "api" && c["kind"] == "gateway"),
            "{index}"
        );

        // A gateway by its path: what answers is the gateway, which has no
        // route there.
        let resp = http_get(app, "/api/nowhere", &[("host", host.as_str())]).await;
        assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");
        assert!(!resp.contains("the app has nothing named"), "{resp}");

        // A frontend by its path, and a name naming nothing.
        let resp = http_get(app, "/web/", &[("host", host.as_str())]).await;
        assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");
        assert!(
            resp.contains(&format!("http://web.localhost:{}/", app.port())),
            "{resp}"
        );
        let resp = http_get(app, "/wbe/", &[("host", host.as_str())]).await;
        assert!(resp.contains("did you mean \"web\"?"), "{resp}");

        // The gateway allows the frontend by its name on the app port,
        // exactly: the app port is the session's, which every client
        // reaches it at. The gateway started before the frontend's front
        // was bound, which makes no difference.
        let gateway = format!("api.localhost:{}", app.port());
        let origin = format!("http://{named}");
        let resp = http_options(app, &gateway, &origin).await.to_lowercase();
        assert!(
            resp.contains(&format!("access-control-allow-origin: {origin}"))
                && resp.contains("access-control-allow-credentials: true"),
            "{resp}"
        );
        // Its name on another port is not the frontend, and is not trusted
        // with credentials.
        let elsewhere = format!("http://web.localhost:{}", app.port().wrapping_add(1));
        let resp = http_options(app, &gateway, &elsewhere).await.to_lowercase();
        assert!(
            !resp.contains("access-control-allow-credentials: true"),
            "{resp}"
        );

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A surface's fallback port is the first free one after the app
    /// port's, past the ones the app's other surfaces have.
    #[test]
    fn a_fallback_port_is_the_first_free_one_after_the_app_ports() {
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let held_port = held.local_addr().unwrap().port();
        let base = held_port - 1;
        let loopback = std::net::IpAddr::from([127, 0, 0, 1]);
        let first = first_free_after(loopback, base, &HashSet::new()).unwrap();
        assert!(first > held_port, "{first} skips the held {held_port}");
        let next = first_free_after(loopback, base, &HashSet::from([first])).unwrap();
        assert!(next > first, "{next} skips another surface's {first}");
        assert_eq!(first_free_after(loopback, 0, &HashSet::new()), None);
    }

    /// A port is free for a front only where it binds: one taken on the
    /// wildcard the app port is on is skipped, though loopback has it free.
    #[test]
    fn a_fallback_port_is_free_on_the_app_ports_interface() {
        let held = TcpListener::bind("0.0.0.0:0").unwrap();
        let held_port = held.local_addr().unwrap().port();
        let wildcard = std::net::IpAddr::from([0, 0, 0, 0]);
        assert!(!super::super::front::front_port_free(wildcard, held_port));
        let first = first_free_after(wildcard, held_port - 1, &HashSet::new()).unwrap();
        assert!(
            first > held_port,
            "{first} skips {held_port}, held on the wildcard"
        );
    }

    /// Nothing starts a frontend before its page is opened: the first
    /// connection to its stable port does, and is answered by the dev server
    /// once it listens, on a port of its own. Idle, it is stopped, and the
    /// next connection starts it again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_frontend_starts_on_its_first_connection_and_stops_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::write(web.join("index.html"), "hello from web\n").unwrap();
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd":
                ["python3", "-m", "http.server", "${port}", "--bind", "127.0.0.1"] } }"#,
        )
        .unwrap();
        let ports = Arc::new(RecordingPorts::default());
        let (out_rx, ctrl) = spawn_inner(on_demand_params(
            dir.path().to_path_buf(),
            ports.clone(),
            Arc::new(FakeReadier::new()),
            Some(Duration::from_millis(600)),
        ));
        let (output, drainer) = drain_into(out_rx);
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();

        parse(&ctrl).await;
        let port = ports.records.lock().unwrap()[0].1;
        // By name on the app port, and at its front.
        let fallback = format!("http://localhost:{port}");
        wait_until(|| count(&format!("(or {fallback})")) == 1).await;
        assert_eq!(count("frontend web at http://web.localhost:"), 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(count("frontend web running at"), 0, "started unasked");
        let url = "frontend web running at http://web.localhost:";

        let stable = SocketAddr::from(([127, 0, 0, 1], port));
        let page = http_get(stable, "/", &[]).await;
        assert!(page.ends_with("hello from web\n"), "{page}");
        assert_eq!(count(url), 1);

        // Nothing has needed it for the idle time: stopped, and started again
        // by the next connection, on the same stable port.
        wait_until(|| count("stopped frontend web: idle") == 1).await;
        let page = http_get(stable, "/", &[]).await;
        assert!(page.ends_with("hello from web\n"), "{page}");
        assert_eq!(count(url), 2);
        assert_eq!(ports.records.lock().unwrap().len(), 1);

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A frontend added while the frontends are kept up is started at once,
    /// and every state it reports carries its front's URL: the front is bound
    /// before it starts.
    #[tokio::test]
    async fn a_frontend_added_while_kept_up_reports_its_url() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        std::fs::create_dir_all(&first).unwrap();
        write_dev_server(&first);
        std::fs::write(
            first.join("encore.frontend.json"),
            r#"{ "name": "first", "lang": "typescript", "dev": { "cmd": ["python3", "server.py"] } }"#,
        )
        .unwrap();
        let ports = Arc::new(RecordingPorts::default());
        let mut params = on_demand_params(
            dir.path().to_path_buf(),
            ports.clone(),
            Arc::new(FakeReadier::new()),
            None,
        );
        params.frontends = true;
        let (mut out_rx, ctrl) = spawn_inner(params);
        let said = Arc::new(Mutex::new(Vec::<RunServiceState>::new()));
        let seen = said.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(run_message::Msg::ServiceState(s)) = item.unwrap().msg
                    && s.frontend
                    && s.name == "web"
                {
                    seen.lock().unwrap().push(s);
                }
            }
        });
        parse(&ctrl).await;

        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).unwrap();
        write_dev_server(&web);
        let config = web.join("encore.frontend.json");
        std::fs::write(
            &config,
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["python3", "server.py"] } }"#,
        )
        .unwrap();
        reload(&ctrl, vec![config]).await;

        let active = RunUnitState::Active as i32;
        wait_until(|| said.lock().unwrap().iter().any(|s| s.state == active)).await;
        let port = ports.lookup("web").expect("web has a stable port");
        let fallback = Some(format!("http://localhost:{port}"));
        let said = said.lock().unwrap().clone();
        assert!(
            said.iter().all(|s| s.fallback_url == fallback
                && s.url
                    .as_deref()
                    .is_some_and(|u| u.starts_with("http://web.localhost:"))),
            "a state without the frontend's URLs: {said:?}"
        );

        stop(&ctrl).await;
    }

    /// A service's frontend replaced, in one change, by a file-declared
    /// frontend of the same name is served as a frontend from then on: its
    /// front is bound again for it, on the port it had, and a connection
    /// starts the dev server rather than going to the service.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_frontend_that_changes_kind_is_resolved_as_what_it_is_now() {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).unwrap();
        let service = web.join("encore.service.json");
        std::fs::write(
            &service,
            r#"{ "name": "web", "lang": "typescript", "frontend": {},
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let ports = Arc::new(RecordingPorts::default());
        let (out_rx, ctrl) = spawn_inner(on_demand_params(
            dir.path().to_path_buf(),
            ports.clone(),
            Arc::new(FakeReadier::new()),
            None,
        ));
        let (_output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        let port = ports.lookup("web").expect("a stable port");

        std::fs::remove_file(&service).unwrap();
        std::fs::write(web.join("index.html"), "hello from web\n").unwrap();
        // The dev server binds its port before it loads `http.server`: until
        // it does, the port is free, and another test's server can take it and
        // answer in its place.
        std::fs::write(
            web.join("serve.py"),
            "import os, socket\n\
             s = socket.socket()\n\
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
             s.bind(('127.0.0.1', int(os.environ['PORT'])))\n\
             from http.server import HTTPServer, SimpleHTTPRequestHandler\n\
             server = HTTPServer(s.getsockname(), SimpleHTTPRequestHandler, bind_and_activate=False)\n\
             server.socket = s\n\
             server.server_activate()\n\
             server.serve_forever()\n",
        )
        .unwrap();
        let frontend = web.join("encore.frontend.json");
        std::fs::write(
            &frontend,
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["python3", "serve.py"] } }"#,
        )
        .unwrap();
        reload(&ctrl, vec![service, frontend]).await;

        let page = http_get(SocketAddr::from(([127, 0, 0, 1], port)), "/", &[]).await;
        assert!(page.ends_with("hello from web\n"), "{page}");
        assert_eq!(ports.lookup("web"), Some(port), "the origin is kept");

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A service that takes up hosting a frontend while it runs says where
    /// its frontend is: the state that follows carries the front's URL.
    #[tokio::test]
    async fn a_running_service_that_takes_up_a_frontend_reports_its_url() {
        let dir = tempfile::tempdir().unwrap();
        let shop = dir.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        let config = shop.join("encore.service.json");
        std::fs::write(
            &config,
            r#"{ "name": "shop", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let ports = Arc::new(RecordingPorts::default());
        let (mut out_rx, ctrl) = spawn_inner(on_demand_params(
            dir.path().to_path_buf(),
            ports.clone(),
            Arc::new(FakeReadier::new()),
            None,
        ));
        let said = Arc::new(Mutex::new(Vec::<RunServiceState>::new()));
        let seen = said.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(run_message::Msg::ServiceState(s)) = item.unwrap().msg
                    && s.name == "shop"
                    && !s.frontend
                {
                    seen.lock().unwrap().push(s);
                }
            }
        });
        parse(&ctrl).await;
        ensure(&ctrl, "shop").await.expect("shop starts");

        std::fs::write(
            &config,
            r#"{ "name": "shop", "lang": "typescript", "frontend": {},
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        reload(&ctrl, vec![config]).await;

        wait_until(|| ports.lookup("shop").is_some()).await;
        let fallback = format!("http://localhost:{}", ports.lookup("shop").unwrap());
        wait_until(|| {
            said.lock().unwrap().iter().any(|s| {
                s.fallback_url.as_deref() == Some(fallback.as_str())
                    && s.url
                        .as_deref()
                        .is_some_and(|u| u.starts_with("http://shop.localhost:"))
            })
        })
        .await;

        stop(&ctrl).await;
    }

    /// A running service that stops hosting a frontend says it has no URL
    /// any more: its front is gone, and nothing listens at the old origin.
    #[tokio::test]
    async fn a_service_that_stops_hosting_a_frontend_reports_no_url() {
        let dir = tempfile::tempdir().unwrap();
        let shop = dir.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        let config = shop.join("encore.service.json");
        std::fs::write(
            &config,
            r#"{ "name": "shop", "lang": "typescript", "frontend": {},
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let (mut out_rx, ctrl) = spawn_inner(on_demand_params(
            dir.path().to_path_buf(),
            Arc::new(RecordingPorts::default()),
            Arc::new(FakeReadier::new()),
            None,
        ));
        let said = Arc::new(Mutex::new(Vec::<RunServiceState>::new()));
        let seen = said.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(run_message::Msg::ServiceState(s)) = item.unwrap().msg
                    && s.name == "shop"
                    && !s.frontend
                {
                    seen.lock().unwrap().push(s);
                }
            }
        });
        parse(&ctrl).await;
        ensure(&ctrl, "shop").await.expect("shop starts");
        assert!(
            said.lock()
                .unwrap()
                .iter()
                .any(|s| s.url.as_deref().is_some_and(|u| !u.is_empty()))
        );

        std::fs::write(
            &config,
            r#"{ "name": "shop", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        reload(&ctrl, vec![config]).await;

        wait_until(|| {
            said.lock()
                .unwrap()
                .iter()
                .any(|s| s.url.as_deref() == Some(""))
        })
        .await;

        stop(&ctrl).await;
    }

    /// While the frontends are kept up, a frontend that moves to another
    /// service takes that with it: the service it left, which only it kept
    /// up, is stopped, and the one it moved to is started.
    #[tokio::test]
    async fn a_frontend_that_moves_to_another_service_moves_what_is_kept_up() {
        let dir = tempfile::tempdir().unwrap();
        let config = |name: &str, hosts: bool| {
            let frontend = if hosts { r#""frontend": {},"# } else { "" };
            format!(
                r#"{{ "name": "{name}", "lang": "typescript", {frontend}
                    "dev": {{ "cmd": ["sleep", "300"] }} }}"#
            )
        };
        let mut configs = Vec::new();
        for (name, hosts) in [("shop", true), ("store", false)] {
            let svc = dir.path().join(name);
            std::fs::create_dir_all(&svc).unwrap();
            std::fs::write(svc.join("encore.service.json"), config(name, hosts)).unwrap();
            configs.push(svc.join("encore.service.json"));
        }
        let (out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            frontends: true,
            ..on_demand_params(
                dir.path().to_path_buf(),
                Arc::new(RecordingPorts::default()),
                Arc::new(FakeReadier::new()),
                None,
            )
        });
        let (output, drainer) = drain_into(out_rx);
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();
        parse(&ctrl).await;
        wait_until(|| count("started service shop") >= 1).await;
        assert_eq!(count("started service store"), 0);

        std::fs::write(&configs[0], config("shop", false)).unwrap();
        std::fs::write(&configs[1], config("store", true)).unwrap();
        reload(&ctrl, configs).await;
        rebuild(&ctrl).await;

        wait_until(|| count("stopped service shop: it hosts no frontend now") >= 1).await;
        wait_until(|| count("started service store") >= 1).await;

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A service hosting a frontend that was stopped, though the frontends
    /// are kept up, stays stopped through a rebuild: it starts again when
    /// something next needs it.
    #[tokio::test]
    async fn a_stopped_frontend_host_is_not_started_again_by_a_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let shop = dir.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        std::fs::write(
            shop.join("encore.service.json"),
            r#"{ "name": "shop", "lang": "typescript", "frontend": {},
                "dev": { "cmd": ["sleep", "300"] } }"#,
        )
        .unwrap();
        let (out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            frontends: true,
            ..on_demand_params(
                dir.path().to_path_buf(),
                Arc::new(RecordingPorts::default()),
                Arc::new(FakeReadier::new()),
                None,
            )
        });
        let (output, drainer) = drain_into(out_rx);
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();
        parse(&ctrl).await;
        wait_until(|| count("started service shop") >= 1).await;

        ctrl.send(Control::Command(RunCommand {
            cmd: Some(run_command::Cmd::Stop(RunStop {
                unit: "shop".into(),
            })),
        }))
        .await
        .unwrap();
        wait_until(|| count("stopped service shop") >= 1).await;
        rebuild(&ctrl).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            count("started service shop"),
            1,
            "{}",
            output.lock().unwrap()
        );

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A server that says which process it is (a `pid` file in its
    /// directory) and answers HTTP where it is told. Told to (see
    /// [`End::Exit`]), it exits cleanly.
    ///
    /// It binds its port before it loads `http.server`, which takes about as
    /// long as Python's own start: until it does, the port is free, and another
    /// test's server can take it, failing this one's start or answering in
    /// its place. Not with `SO_REUSEADDR` on Windows, where that lets it bind
    /// a port another socket holds.
    fn write_pid_server(dir: &std::path::Path) {
        std::fs::write(dir.join("index.html"), "hello\n").unwrap();
        std::fs::write(
            dir.join("server.py"),
            "import os, signal, socket, threading, time\n\
             s = socket.socket()\n\
             if os.name != 'nt':\n\
             \x20   s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
             s.bind(('127.0.0.1', int(os.environ['PORT'])))\n\
             def exit_when_told():\n\
             \x20   while not os.path.exists('exit'):\n\
             \x20       time.sleep(0.01)\n\
             \x20   os.remove('exit')\n\
             \x20   os._exit(0)\n\
             if hasattr(signal, 'SIGUSR1'):\n\
             \x20   signal.signal(signal.SIGUSR1, lambda *_: os._exit(0))\n\
             else:\n\
             \x20   threading.Thread(target=exit_when_told, daemon=True).start()\n\
             open('pid.tmp', 'w').write(str(os.getpid()))\n\
             os.replace('pid.tmp', 'pid')\n\
             import http.server\n\
             server = http.server.ThreadingHTTPServer(\n\
             \x20   s.getsockname(),\n\
             \x20   http.server.SimpleHTTPRequestHandler,\n\
             \x20   bind_and_activate=False,\n\
             )\n\
             server.socket = s\n\
             server.server_activate()\n\
             server.serve_forever()\n",
        )
        .unwrap();
    }

    /// How a test ends a process.
    #[derive(Clone, Copy)]
    enum End {
        /// At once, as `kill -9` does.
        Crash,
        /// By the process's own exit: `SIGUSR1` to the [`write_pid_server`],
        /// or on Windows, which has no such signal, an `exit` file beside it.
        Exit,
    }

    /// Kills the process whose id `dir`'s `pid` file holds, returning it.
    fn kill_pid_server(dir: &std::path::Path) -> String {
        end_pid_server(dir, End::Crash)
    }

    /// Ends the process whose id `dir`'s `pid` file holds as `how` says,
    /// returning it.
    fn end_pid_server(dir: &std::path::Path, how: End) -> String {
        let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
        match how {
            End::Crash => assert!(kill_now(&pid), "{pid} was not killed"),
            End::Exit if cfg!(windows) => std::fs::write(dir.join("exit"), "").unwrap(),
            End::Exit => {
                let sent = std::process::Command::new("kill")
                    .args(["-USR1", pid.as_str()])
                    .status()
                    .unwrap();
                assert!(sent.success());
            }
        }
        pid
    }

    /// Kills the process `pid` at once, as `kill -9` does (`taskkill /F` on
    /// Windows). Whether it was.
    fn kill_now(pid: &str) -> bool {
        let mut kill = if cfg!(windows) {
            let mut kill = std::process::Command::new("taskkill");
            kill.args(["/F", "/PID", pid]);
            kill
        } else {
            let mut kill = std::process::Command::new("kill");
            kill.args(["-9", pid]);
            kill
        };
        kill.stdout(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    /// Whether the process `pid` still runs.
    fn alive(pid: &str) -> bool {
        if cfg!(windows) {
            let filter = format!("PID eq {pid}");
            let listed = std::process::Command::new("tasklist")
                .args(["/FI", filter.as_str(), "/FO", "CSV", "/NH"])
                .output()
                .unwrap();
            return String::from_utf8_lossy(&listed.stdout).contains(&format!("\"{pid}\""));
        }
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    /// A service whose process dies by itself is not taken for up: the next
    /// request starts it again, rather than being handed a port nothing
    /// listens on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_that_crashed_is_started_again_by_the_next_request() {
        a_service_that_went_down_is_started_again_by_the_next_request(End::Crash).await;
    }

    /// One that exits cleanly by itself is as down as one that crashed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_that_exited_cleanly_is_started_again_by_the_next_request() {
        a_service_that_went_down_is_started_again_by_the_next_request(End::Exit).await;
    }

    /// Ends the process of a service that is up as `how` says, and checks
    /// that the next request starts it again.
    async fn a_service_that_went_down_is_started_again_by_the_next_request(how: End) {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users");
        std::fs::create_dir_all(&users).unwrap();
        write_pid_server(&users);
        std::fs::write(
            users.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["python3", "server.py"] } }"#,
        )
        .unwrap();
        let (out_rx, ctrl) = spawn_over_dir(dir.path().to_path_buf());
        let (_output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        ensure(&ctrl, "users").await.expect("users starts");
        let first = end_pid_server(&users, how);

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "users was never started again"
            );
            if let Ok(upstream) = ensure(&ctrl, "users").await {
                let pid = std::fs::read_to_string(users.join("pid")).unwrap_or_default();
                if pid != first && tokio::net::TcpStream::connect(upstream.addr).await.is_ok() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A service that went down comes back where it was, unless something
    /// else has taken its port since: then it comes back on another, rather
    /// than failing to listen there while what does passes for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_whose_port_was_taken_while_it_was_down_comes_back_on_another() {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users");
        std::fs::create_dir_all(&users).unwrap();
        write_pid_server(&users);
        std::fs::write(
            users.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["python3", "server.py"] } }"#,
        )
        .unwrap();
        let (out_rx, ctrl) = spawn_over_dir(dir.path().to_path_buf());
        let (_output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        let was = ensure(&ctrl, "users").await.expect("users starts").addr;
        let first = kill_pid_server(&users);

        // Something else listens where it was, as soon as it is gone.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let _taken = loop {
            assert!(std::time::Instant::now() < deadline, "users never went");
            match TcpListener::bind(was) {
                Ok(listener) => break listener,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let now = loop {
            assert!(
                std::time::Instant::now() < deadline,
                "users was never started again"
            );
            if let Ok(upstream) = ensure(&ctrl, "users").await {
                let pid = std::fs::read_to_string(users.join("pid")).unwrap_or_default();
                if pid != first && upstream.addr != was {
                    break upstream.addr;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(tokio::net::TcpStream::connect(now).await.is_ok());

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A readier whose first start finds something else serving where the
    /// service was to listen, recording the addresses it is asked to ready.
    #[derive(Default)]
    struct TakenReadier {
        requested: Mutex<Vec<SocketAddr>>,
    }

    #[async_trait]
    impl ServiceReadier for TakenReadier {
        async fn ready(
            &self,
            service: String,
            _instance: InstanceId,
            addr: SocketAddr,
            _cause: String,
            _manager: Manager,
            _cancel: CancellationToken,
        ) -> Result<Upstream, ResolveError> {
            let mut requested = self.requested.lock().unwrap();
            requested.push(addr);
            if requested.len() == 1 {
                return Err(ResolveError::AddressTaken {
                    service,
                    detail: format!("something else already serves at {addr}"),
                });
            }
            Ok(localhost_upstream(addr))
        }
    }

    /// A start that found something else serving at the service's address
    /// leaves the address behind: the next start is on a port of its own.
    #[tokio::test]
    async fn a_service_whose_address_was_taken_starts_on_another_next() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let readier = Arc::new(TakenReadier::default());
        let (_out_rx, ctrl) = spawn_with_meta(infra, readier.clone(), meta_with_service("users"));

        assert!(matches!(
            ensure(&ctrl, "users").await,
            Err(ResolveError::AddressTaken { .. })
        ));
        let taken = readier.requested.lock().unwrap()[0];
        // The port it had is let go, and kept here from being picked again
        // by chance.
        let _held = proc::bind_once_let_go(|| proc::ReservedPort::at(taken))
            .expect("its port was released");

        let upstream = ensure(&ctrl, "users").await.expect("users starts");
        assert_ne!(upstream.addr, taken);
        assert_eq!(*readier.requested.lock().unwrap(), [taken, upstream.addr]);

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
    }

    /// A connection to a hosting service's front that found nothing where the
    /// run said the service was waits for the run to start it again there,
    /// rather than being turned away: the run may not have heard yet that it
    /// went down.
    #[tokio::test]
    async fn a_hosting_service_found_down_is_waited_for() {
        use super::super::front::FrontResolver as _;
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let (ctrl, mut rx) = mpsc::channel(8);
        // A run that hears of the crash at its third ask, and has the service
        // listening again where it was.
        let run = tokio::spawn(async move {
            let mut asked = 0;
            let mut listener = None;
            while let Some(Control::EnsureService(_, _, reply)) = rx.recv().await {
                asked += 1;
                if asked == 3 {
                    listener = Some(TcpListener::bind(addr).unwrap());
                }
                let _ = reply.send(Ok(localhost_upstream(addr)));
            }
            (asked, listener)
        });
        let resolver = HostResolver {
            controller: ControllerResolver {
                ctrl: ctrl.downgrade(),
            },
            name: "shop".into(),
        };

        assert_eq!(resolver.resolve(Some(port)).await, Ok(port));
        assert!(tokio::net::TcpStream::connect(addr).await.is_ok());
        drop(resolver);
        drop(ctrl);
        let (asked, _listener) = run.await.unwrap();
        assert_eq!(asked, 3);
    }

    /// Starts a service as the run does, but on the start it is told to has
    /// its process die once it is up, and only then says it is: the run hears
    /// it went down before it hears it came up.
    struct DyingReadier {
        dir: PathBuf,
        die_on: usize,
        count: AtomicUsize,
    }

    #[async_trait]
    impl ServiceReadier for DyingReadier {
        async fn ready(
            &self,
            service: String,
            instance: InstanceId,
            addr: SocketAddr,
            cause: String,
            manager: Manager,
            cancel: CancellationToken,
        ) -> Result<Upstream, ResolveError> {
            let start = self.count.fetch_add(1, Ordering::SeqCst);
            let result = ManagerReadier
                .ready(service, instance, addr, cause, manager, cancel)
                .await;
            if start == self.die_on && result.is_ok() {
                kill_pid_server(&self.dir);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            result
        }
    }

    /// A run over `dir`, whose service `users` serves its pid, started by a
    /// [`DyingReadier`] that kills start `die_on`.
    fn spawn_dying(
        dir: &std::path::Path,
        die_on: usize,
    ) -> (
        PathBuf,
        mpsc::Receiver<Result<RunMessage, Status>>,
        mpsc::Sender<Control>,
    ) {
        let users = dir.join("users");
        std::fs::create_dir_all(&users).unwrap();
        write_pid_server(&users);
        std::fs::write(
            users.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["python3", "server.py"] } }"#,
        )
        .unwrap();
        let mut params = on_demand_params(
            dir.to_path_buf(),
            Arc::new(RecordingPorts::default()),
            Arc::new(FakeReadier::new()),
            None,
        );
        params.readier = Arc::new(DyingReadier {
            dir: users.clone(),
            die_on,
            count: AtomicUsize::new(0),
        });
        let (out_rx, ctrl) = spawn_inner(params);
        (users, out_rx, ctrl)
    }

    /// A start whose process dies after it is up, before the run hears it
    /// is, failed: the run does not hand out the port nothing listens on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_that_died_as_it_started_is_not_taken_for_up() {
        let dir = tempfile::tempdir().unwrap();
        let (_users, out_rx, ctrl) = spawn_dying(dir.path(), 0);
        let (_output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;

        let err = ensure(&ctrl, "users").await.expect_err("its start failed");
        assert!(err.to_string().contains("exited as it started"), "{err}");
        let upstream = ensure(&ctrl, "users").await.expect("started again");
        assert!(tokio::net::TcpStream::connect(upstream.addr).await.is_ok());

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A new build whose process dies after it is up, before the run hears
    /// it is, does not take over: the build serving carries on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_build_that_died_as_it_started_does_not_take_over() {
        let dir = tempfile::tempdir().unwrap();
        let (_users, out_rx, ctrl) = spawn_dying(dir.path(), 1);
        let (output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        let first = ensure(&ctrl, "users").await.expect("users starts");

        ctrl.send(Control::Command(RunCommand {
            cmd: Some(run_command::Cmd::Restart(RunRestart {
                unit: "users".into(),
            })),
        }))
        .await
        .unwrap();
        wait_until(|| {
            output
                .lock()
                .unwrap()
                .contains("the previous build of users keeps serving")
        })
        .await;

        let upstream = ensure(&ctrl, "users").await.expect("users serves");
        assert_eq!(upstream.addr, first.addr);
        assert!(tokio::net::TcpStream::connect(upstream.addr).await.is_ok());

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A service whose build goes down while a new one is on its way is
    /// started again by the next request, and the build that was on its way
    /// is stopped: it does not come up beside the one started, untracked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_started_again_while_a_new_build_comes_up_stops_that() {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users");
        std::fs::create_dir_all(&users).unwrap();
        // Each process says which it is in a file of its own, and, once
        // `slow` exists, takes its time to come up.
        std::fs::write(
            users.join("server.py"),
            "import os, time, http.server\n\
             open('pid.tmp', 'w').write(str(os.getpid()))\n\
             os.replace('pid.tmp', 'pid.' + os.environ['PORT'])\n\
             if os.path.exists('slow'): time.sleep(3)\n\
             http.server.ThreadingHTTPServer(\n\
             \x20   ('127.0.0.1', int(os.environ['PORT'])),\n\
             \x20   http.server.SimpleHTTPRequestHandler,\n\
             ).serve_forever()\n",
        )
        .unwrap();
        std::fs::write(
            users.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["python3", "server.py"] } }"#,
        )
        .unwrap();
        let pids = || -> Vec<String> {
            std::fs::read_dir(&users)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.starts_with("pid.") && name != "pid.tmp")
                .map(|name| std::fs::read_to_string(users.join(name)).unwrap())
                .collect()
        };
        let (out_rx, ctrl) = spawn_over_dir(dir.path().to_path_buf());
        let (_output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        ensure(&ctrl, "users").await.expect("users starts");
        let serving = pids().pop().unwrap();

        std::fs::write(users.join("slow"), "").unwrap();
        ctrl.send(Control::Command(RunCommand {
            cmd: Some(run_command::Cmd::Restart(RunRestart {
                unit: "users".into(),
            })),
        }))
        .await
        .unwrap();
        wait_until(|| pids().len() == 2).await;
        let coming = pids().into_iter().find(|pid| *pid != serving).unwrap();
        assert!(kill_now(&serving));
        // Gone, not dying: a connection to a process on its way out is
        // accepted, and then reset.
        while alive(&serving) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "users was never started again"
            );
            if let Ok(upstream) = ensure(&ctrl, "users").await
                && tokio::net::TcpStream::connect(upstream.addr).await.is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while alive(&coming) {
            assert!(
                std::time::Instant::now() < deadline,
                "the build that was on its way still runs"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A new build that fails after the build serving went down is the
    /// service failing to start: nothing is said to keep serving.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_build_failing_after_the_one_serving_went_down_is_the_service_failing() {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users");
        std::fs::create_dir_all(&users).unwrap();
        // Each process says which it is in a file of its own, before
        // anything that could fail. Once `broken` exists, one takes its time,
        // and then exits. It holds its port meanwhile, bound but
        // not listening: free, the port could be taken by another test's
        // server, whose answer to the readiness probe would pass for this
        // build coming up. A port it cannot bind is taken already: it fails
        // all the same, in its time.
        std::fs::write(
            users.join("server.py"),
            "import os, socket, sys, time\n\
             open('pid.tmp', 'w').write(str(os.getpid()))\n\
             os.replace('pid.tmp', 'pid.' + os.environ['PORT'])\n\
             if os.path.exists('broken'):\n\
             \x20   held = socket.socket()\n\
             \x20   try:\n\
             \x20       held.bind(('127.0.0.1', int(os.environ['PORT'])))\n\
             \x20   except OSError as err:\n\
             \x20       print('could not hold the port:', err, file=sys.stderr)\n\
             \x20   time.sleep(2)\n\
             \x20   sys.exit(1)\n\
             import http.server\n\
             http.server.ThreadingHTTPServer(\n\
             \x20   ('127.0.0.1', int(os.environ['PORT'])),\n\
             \x20   http.server.SimpleHTTPRequestHandler,\n\
             ).serve_forever()\n",
        )
        .unwrap();
        std::fs::write(
            users.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["python3", "server.py"] } }"#,
        )
        .unwrap();
        let pids = || -> Vec<String> {
            std::fs::read_dir(&users)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.starts_with("pid.") && name != "pid.tmp")
                .map(|name| std::fs::read_to_string(users.join(name)).unwrap())
                .collect()
        };
        let (mut out_rx, ctrl) = spawn_over_dir(dir.path().to_path_buf());
        let said = Arc::new(Mutex::new(Vec::<run_message::Msg>::new()));
        let seen = said.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(msg) = item.unwrap().msg {
                    seen.lock().unwrap().push(msg);
                }
            }
        });
        let states = || -> Vec<RunServiceState> {
            said.lock()
                .unwrap()
                .iter()
                .filter_map(|msg| match msg {
                    run_message::Msg::ServiceState(s) if s.name == "users" && !s.frontend => {
                        Some(s.clone())
                    }
                    _ => None,
                })
                .collect()
        };
        // What the run said, as a reader would: a failure shows it.
        let report = || -> String {
            said.lock()
                .unwrap()
                .iter()
                .map(|msg| match msg {
                    run_message::Msg::Output(o) => format!(
                        "{}{}",
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    ),
                    other => format!("{other:?}\n"),
                })
                .collect()
        };
        let said_text = |needle: &str| {
            said.lock().unwrap().iter().any(|msg| match msg {
                run_message::Msg::Output(o) => {
                    String::from_utf8_lossy(&o.stdout).contains(needle)
                        || String::from_utf8_lossy(&o.stderr).contains(needle)
                }
                _ => false,
            })
        };
        parse(&ctrl).await;
        ensure(&ctrl, "users").await.expect("users starts");
        let serving = pids().pop().unwrap();

        std::fs::write(users.join("broken"), "").unwrap();
        ctrl.send(Control::Command(RunCommand {
            cmd: Some(run_command::Cmd::Restart(RunRestart {
                unit: "users".into(),
            })),
        }))
        .await
        .unwrap();
        wait_until_or(|| pids().len() == 2, report).await;
        assert!(kill_now(&serving), "{}", report());

        // The new build fails: the service is down, and failed, not said to
        // be on a previous build.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !said_text("reload: ") {
            assert!(std::time::Instant::now() < deadline, "{}", report());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!said_text("keeps serving"), "{}", report());
        wait_until_or(
            || {
                states()
                    .last()
                    .is_some_and(|s| s.state == RunUnitState::Failed as i32 && !s.previous_build)
            },
            report,
        )
        .await;

        stop(&ctrl).await;
    }

    /// A service hosting a frontend whose process dies by itself is started
    /// again by the next connection to its front: the first, though it comes
    /// before the run has heard the service went down.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_frontend_hosting_service_that_crashed_is_started_again_by_its_front() {
        let dir = tempfile::tempdir().unwrap();
        let shop = dir.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        write_pid_server(&shop);
        std::fs::write(
            shop.join("encore.service.json"),
            r#"{ "name": "shop", "lang": "typescript", "frontend": {},
                "dev": { "cmd": ["python3", "server.py"] } }"#,
        )
        .unwrap();
        let ports = Arc::new(RecordingPorts::default());
        let mut params = on_demand_params(
            dir.path().to_path_buf(),
            ports.clone(),
            Arc::new(FakeReadier::new()),
            None,
        );
        params.readier = Arc::new(ManagerReadier);
        let (out_rx, ctrl) = spawn_inner(params);
        let (_output, drainer) = drain_into(out_rx);
        parse(&ctrl).await;
        let front = SocketAddr::from(([127, 0, 0, 1], ports.lookup("shop").unwrap()));
        let page = http_get(front, "/", &[]).await;
        assert!(page.ends_with("hello\n"), "{page}");
        let first = kill_pid_server(&shop);
        // Gone, not dying: a connection to a process on its way out is
        // accepted, and then reset.
        let gone = || !alive(&first);
        while !gone() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        let page = http_get(front, "/", &[]).await;
        assert!(page.ends_with("hello\n"), "{page}");
        let pid = std::fs::read_to_string(shop.join("pid")).unwrap();
        assert_ne!(pid, first, "served by the process started again");

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A reload says when it changed the frontends, which a client following
    /// changes rebuilds to apply; a source edit under a frontend does not.
    #[tokio::test]
    async fn a_reload_says_when_it_changed_the_frontends() {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["sleep", "300"] } }"#,
        )
        .unwrap();
        let page = web.join("page.ts");
        std::fs::write(&page, "export const page = 1;\n").unwrap();
        let (mut out_rx, ctrl) = spawn_inner(on_demand_params(
            dir.path().to_path_buf(),
            Arc::new(RecordingPorts::default()),
            Arc::new(FakeReadier::new()),
            None,
        ));
        let ended = Arc::new(Mutex::new(Vec::<RunReload>::new()));
        let seen = ended.clone();
        tokio::spawn(async move {
            while let Some(item) = out_rx.recv().await {
                if let Some(run_message::Msg::Reload(r)) = item.unwrap().msg
                    && r.ended
                {
                    seen.lock().unwrap().push(r);
                }
            }
        });
        parse(&ctrl).await;
        let change = |paths: Vec<PathBuf>| {
            let ctrl = ctrl.clone();
            async move {
                let (tx, rx) = oneshot::channel();
                ctrl.send(Control::Change(paths, tx)).await.unwrap();
                rx.await.unwrap();
            }
        };

        std::fs::write(&page, "export const page = 2;\n").unwrap();
        change(vec![page.clone()]).await;
        wait_until(|| ended.lock().unwrap().len() == 1).await;
        assert!(!ended.lock().unwrap()[0].frontends_changed, "a source edit");

        let admin = dir.path().join("admin");
        std::fs::create_dir_all(&admin).unwrap();
        let config = admin.join("encore.frontend.json");
        std::fs::write(
            &config,
            r#"{ "name": "admin", "lang": "typescript", "dev": { "cmd": ["sleep", "300"] } }"#,
        )
        .unwrap();
        change(vec![config]).await;
        wait_until(|| ended.lock().unwrap().len() == 2).await;
        assert!(
            ended.lock().unwrap()[1].frontends_changed,
            "a frontend added"
        );

        stop(&ctrl).await;
    }

    /// A connection to a frontend whose dev server cannot start is answered
    /// with why, rather than reset.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_to_a_frontend_that_fails_to_start_is_told_why() {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "dev": { "cmd": ["sh", "-c", "echo 'Error: Found another Vite dev process for this project at http://localhost:5000/' >&2; exit 1"] } }"#,
        )
        .unwrap();
        let ports = Arc::new(RecordingPorts::default());
        let (out_rx, ctrl) = spawn_inner(on_demand_params(
            dir.path().to_path_buf(),
            ports.clone(),
            Arc::new(FakeReadier::new()),
            None,
        ));
        let (_output, drainer) = drain_into(out_rx);

        parse(&ctrl).await;
        let port = ports.records.lock().unwrap()[0].1;
        let page = http_get(SocketAddr::from(([127, 0, 0, 1], port)), "/", &[]).await;
        assert!(
            page.starts_with("HTTP/1.1 502 Bad Gateway\r\n")
                && page.contains("failed to start frontend web")
                && page.contains("cacheDir")
                && page.contains("process.env.PORT"),
            "{page}"
        );

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A service hosting a frontend is a web surface like a frontend: a
    /// front holds its stable port, and the first connection to it starts
    /// the service, which listens on a port of its own.
    #[tokio::test]
    async fn a_service_hosting_a_frontend_starts_on_a_connection_to_its_front() {
        let dir = tempfile::tempdir().unwrap();
        let shop = dir.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        std::fs::write(
            shop.join("encore.service.json"),
            r#"{ "name": "shop", "lang": "typescript", "frontend": {},
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let ports = Arc::new(RecordingPorts::default());
        let readier = Arc::new(FakeReadier::new());
        let (out_rx, ctrl) = spawn_inner(on_demand_params(
            dir.path().to_path_buf(),
            ports.clone(),
            readier.clone(),
            None,
        ));
        let (output, drainer) = drain_into(out_rx);
        let count = |needle: &str| output.lock().unwrap().matches(needle).count();

        parse(&ctrl).await;
        let port = ports.records.lock().unwrap()[0].1;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(readier.count.load(Ordering::SeqCst), 0, "started unasked");

        let _conn = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        wait_until(|| readier.count.load(Ordering::SeqCst) == 1).await;
        wait_until(|| count("frontend shop running at http://shop.localhost:") == 1).await;
        let requested = readier.requested.lock().unwrap()[0];
        assert_ne!(requested.port(), port, "the service has a port of its own");

        stop(&ctrl).await;
        drainer.abort();
    }

    /// A stand-in Gateway Program: serves on the address `ENCORE_GATEWAY_LISTEN`
    /// names, answering each request with the head it received and the
    /// runtime config the program was given.
    const STAND_IN_PROGRAM: &str = "import os, socket\n\
        kind, addr = os.environ['ENCORE_GATEWAY_LISTEN'].split(':', 1)\n\
        assert kind == 'tcp', kind\n\
        host, port = addr.rsplit(':', 1)\n\
        s = socket.socket()\n\
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
        s.bind((host, int(port)))\n\
        s.listen()\n\
        while True:\n\
        \x20   c, _ = s.accept()\n\
        \x20   try:\n\
        \x20       head = c.recv(65536).decode().split('\\r\\n\\r\\n')[0]\n\
        \x20       body = (head + '\\n\\nconfig ' + os.environ['ENCORE_RUNTIME_CONFIG']).encode()\n\
        \x20       c.sendall(b'HTTP/1.1 200 OK\\r\\ncontent-length: %d\\r\\nconnection: close\\r\\n\\r\\n' % len(body) + body)\n\
        \x20   except OSError:\n\
        \x20       pass\n\
        \x20   c.close()\n";

    /// Sends a CORS preflight from `origin` to `host` at `addr`, returning
    /// the response.
    async fn http_options(addr: SocketAddr, host: &str, origin: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "OPTIONS /x HTTP/1.1\r\nhost: {host}\r\norigin: {origin}\r\n\
             access-control-request-method: POST\r\nconnection: close\r\n\r\n"
        );
        conn.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    /// Sends `GET path` with `headers` to `addr`, returning the response.
    async fn http_get(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req = format!("GET {path} HTTP/1.1\r\nconnection: close\r\n");
        for (name, value) in headers {
            req.push_str(&format!("{name}: {value}\r\n"));
        }
        req.push_str("\r\n");
        conn.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    /// A gateway a service hosts is served by the service's process, its
    /// Gateway Program, started on demand by the first request to the
    /// gateway: each request reaches it as the client sent it, whatever
    /// service the client named, and the program serves the gateway with
    /// the routes exposed on it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_hosted_gateways_requests_reach_its_program() {
        let dir = std::env::temp_dir().join(format!("encore_gw_program_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let users = dir.join("users");
        let edge = dir.join("edge");
        std::fs::create_dir_all(&users).unwrap();
        std::fs::create_dir_all(&edge).unwrap();
        std::fs::write(
            users.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["sleep", "300"] },
                "api": {"specs": [{"type": "http", "prefix": "/users", "name": "users"}], "expose": [{"gateway": "edge", "path": "/users"}, {"gateway": "edge", "path": "/users/{*rest}"}]} }"#,
        )
        .unwrap();
        std::fs::write(
            edge.join("encore.service.json"),
            r#"{ "name": "edge", "lang": "typescript", "gateway": {},
                "dev": { "cmd": ["python3", "program.py"] } }"#,
        )
        .unwrap();
        std::fs::write(edge.join("program.py"), STAND_IN_PROGRAM).unwrap();

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("localhost:5432")));
        let (out_rx, ctrl) = spawn_inner(SpawnParams {
            mode: Default::default(),
            kept_up: Default::default(),
            secrets: offline_secrets(),
            infra,
            app_root: dir.clone(),
            readier: Arc::new(ManagerReadier),
            gateway: Arc::new(PingoraGatewayServer),
            listen_plan: test_listen_plan(),
            proxy: Arc::new(NoopProxy),
            proxy_addr: test_proxy_addr().into(),
            db_proxy: Arc::new(NoopDbProxy),
            db_proxy_addr: test_proxy_addr().into(),
            dashboard: None,
            meta: None,
            parse: None,
            service_set: None,
            color: false,
            watch: false,
            resource_bindings: Arc::new(ResourceBindings::default()),
            sampling: Default::default(),
            frontend_ports: Arc::new(crate::daemon::run::ports::NoopFrontendPorts),
            env: None,
            frontends: true,
            idle: None,
            fronts_after: 0,
        });
        let (output, drainer) = drain_into(out_rx);
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Parse(tx)).await.unwrap();
        if rx.await.is_err() {
            drainer.await.unwrap();
            panic!("the run ended:\n{}", output.lock().unwrap());
        }
        let listening = "gateway edge listening on ";
        wait_until(|| output.lock().unwrap().contains(listening)).await;
        let addr: SocketAddr = {
            let output = output.lock().unwrap();
            let line = output
                .lines()
                .find_map(|l| l.split_once(listening))
                .unwrap_or_else(|| panic!("no gateway listening:\n{output}"))
                .1;
            assert!(line.ends_with(", served by service edge"), "{line}");
            line.split(' ').next().unwrap().parse().unwrap()
        };
        // Its URL, by name on the app port.
        let url = {
            let output = output.lock().unwrap();
            let app = output
                .lines()
                .find_map(|l| l.strip_prefix("app port listening on "))
                .unwrap_or_else(|| panic!("no app port:\n{output}"));
            let app: SocketAddr = app.trim().parse().unwrap();
            format!("http://edge.localhost:{}", app.port())
        };

        let resp = http_get(
            addr,
            "/users/me?x=1",
            &[("host", "localhost:4000"), ("x-encore-service", "billing")],
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        let (head, config) = resp
            .split_once("\r\n\r\n")
            .unwrap()
            .1
            .split_once("\n\nconfig ")
            .unwrap();
        let head = head.to_lowercase();
        assert!(head.starts_with("get /users/me?x=1 http/1.1"), "{head}");
        assert!(head.contains("host: localhost:4000"), "{head}");
        assert!(!head.contains("x-encore-service"), "{head}");

        let config = encore_runtimecfg::encoding::decode_env_value(config.trim()).unwrap();
        assert_eq!(config.deployment.unwrap().hosted_gateways, ["gw:edge"]);
        let gateways = config.infra.unwrap().resources.unwrap().gateways;
        assert_eq!(gateways[0].encore_name, "edge");
        assert_eq!(gateways[0].origins, [url]);
        assert!(
            gateways[0].routes.iter().any(|r| r.service == "users"),
            "{:?}",
            gateways[0].routes
        );
        // The local CORS policy, as the gateway declares none.
        assert_eq!(
            gateways[0].cors,
            Some(gateway_cors(
                None,
                std::net::IpAddr::from([127, 0, 0, 1]),
                None,
                &BTreeMap::new(),
            ))
        );

        // The program serves the next request as it is.
        let resp = http_get(addr, "/users/you", &[]).await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");

        stop(&ctrl).await;
        drainer.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The run proxy's call spans reach the run's telemetry receiver, once it
    /// is up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn call_spans_are_exported_to_the_runs_telemetry_receiver() {
        use encore_procmgr::{Manager, ProcessLogs};
        let dir = tempfile::tempdir().unwrap();
        let outputs = resources::shared_outputs();
        let unit =
            resources::build_trace_unit(dir.path().join("traces.db"), "default", outputs.clone());
        let manager = Manager::new(
            [(unit.name.clone(), unit)].into(),
            ProcessLogs::new(dir.path()),
        );
        manager.start(resources::TRACE_UNIT).await.unwrap();
        let trace = outputs.lock().unwrap().trace.clone().unwrap();

        let req =
            encore_runtime_proxy::RequestHeader::build("POST", b"/billing/charge", None).unwrap();
        let call = |tracing: &CallTracing| {
            CallTracer::start(
                tracing,
                &req,
                "billing",
                "/charge",
                None,
                std::time::SystemTime::now(),
            )
        };
        let tracing = CallTracing::default();
        assert!(call(&tracing).is_none(), "nothing before the receiver");
        tracing.routes.set([(
            "billing",
            &[encore_gateway::ServiceRoute {
                path: "/charge".into(),
                methods: vec!["POST".into()],
                endpoint: Some(encore_lib::runtimepb::Endpoint {
                    name: "Charge".into(),
                    recording: None,
                    handler: String::new(),
                    body_limit: None,
                    ..Default::default()
                }),
            }][..],
        )]);

        tracing.start(in_daemon(encore_gateway::edge::EdgeConfig {
            traces: vec![crate::daemon::run::runtime_config::local_collector(
                &trace.endpoint,
            )],
            metrics: crate::daemon::run::runtime_config::local_metrics(&trace.endpoint),
            routes: Default::default(),
            head: 1.0.into(),
            resource: Default::default(),
            credentials: encore_gateway::edge::Credentials::Recorded,
            redacted_headers: Vec::new(),
            check_propagation: false,
        }));
        let mut span = call(&tracing).expect("recording");
        let trace_id = span.trace_id();
        span.start_upstream("POST", "billing", false, "127.0.0.1:4000", "/charge");
        span.upstream_response(&encore_runtime_proxy::ResponseHeader::build(200, None).unwrap());
        span.end(200, None);
        tracing.shutdown().await;

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let row = loop {
            let rows = trace.store.list_traces(&Default::default()).unwrap().traces;
            if let Some(row) = rows.into_iter().next() {
                break row;
            }
            assert!(std::time::Instant::now() < deadline, "no trace stored");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(row.trace_id.to_string(), trace_id);
        assert_eq!(row.root_name, "POST /billing/charge");
        assert_eq!(row.service_name, "encore.daemon");

        // The duration and its span share an attribution.
        use encore_telemetry::otlp::items::{Item, items_from_request};
        use encore_telemetry::otlp::trace::v1::span::SpanKind;
        let stored = trace.store.get_trace(&row.trace_id).unwrap().unwrap();
        let (items, _) = items_from_request(
            encore_telemetry::otlp::collector::trace::v1::ExportTraceServiceRequest {
                resource_spans: stored.resource_spans,
            },
        );
        let server = items
            .iter()
            .find_map(|item| match item {
                Item::Span(s) if s.span.kind() == SpanKind::Server => Some(&s.origin),
                _ => None,
            })
            .unwrap();
        let service = &server.service_name;
        let scope = &server.scope.as_ref().unwrap().name;
        let durations = loop {
            let durations: Vec<_> = trace
                .store
                .list_metrics(
                    None,
                    &Default::default(),
                    &crate::daemon::trace::Window::last(60_000_000_000, 0),
                )
                .unwrap()
                .into_iter()
                .filter(|m| m.metric.name == "http.server.request.duration")
                .map(|m| (m.metric.service, m.metric.scope))
                .collect();
            if !durations.is_empty() {
                break durations;
            }
            assert!(std::time::Instant::now() < deadline, "no duration stored");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(durations, [(service.clone(), scope.clone())]);
        // Naming the endpoint it reached.
        let series = trace
            .store
            .get_metric(&crate::daemon::trace::MetricQuery {
                name: "http.server.request.duration".into(),
                labels: vec![("encore.endpoint.name".into(), "Charge".into())],
                ..Default::default()
            })
            .unwrap();
        assert!(
            series[0]
                .labels
                .contains(&("http.route".to_string(), "/charge".to_string())),
            "{:?}",
            series[0].labels
        );
    }

    #[test]
    fn route_reuse_checks_both_the_declarations_and_the_documents() {
        use encore_lib::apipb;
        let mut meta = meta_with_service("orders");
        meta.data
            .resources
            .as_mut()
            .unwrap()
            .services
            .get_mut("orders")
            .unwrap()
            .api_specs
            .push(apipb::ApiSpec {
                spec: Some(apipb::api_spec::Spec::Openapi(apipb::OpenApiApi {
                    index: 0,
                })),
            });
        meta.repo.type_set = Some(apipb::TypeSet {
            openapi: vec![apipb::OpenApiSpec {
                spec: r#"{ "openapi": "3.0.3", "paths": { "/orders": { "get": { "operationId": "listOrders" } } } }"#.into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let first = changed_routes(None, &meta).unwrap();
        assert_eq!(first.services["orders"][0].path, "/orders");
        let mut edited = meta.clone();
        edited.repo.source_index = Some(Default::default());
        assert!(changed_routes(Some(&meta), &edited).is_none());

        let doc = &mut edited.repo.type_set.as_mut().unwrap().openapi[0].spec;
        *doc = doc.replace("/orders", "/sales");
        let updated = changed_routes(Some(&meta), &edited).unwrap();
        assert_eq!(updated.services["orders"][0].path, "/sales");

        let mut removed = meta.clone();
        removed.data.resources.as_mut().unwrap().services.clear();
        assert!(
            changed_routes(Some(&meta), &removed)
                .unwrap()
                .services
                .is_empty()
        );
    }

    /// A call to a service mounted as a passthrough is named by its
    /// catch-all; one to a service declaring nothing has no route.
    #[test]
    fn call_routes_name_a_passthrough_by_its_catch_all() {
        use encore_lib::{apipb, metapb};
        let service = metapb::Service {
            name: "typescript".into(),
            api_specs: vec![apipb::ApiSpec {
                spec: Some(apipb::api_spec::Spec::Http(apipb::HttpApi {
                    prefix: "/".into(),
                    methods: Vec::new(),
                    name: "typescript".into(),
                    sensitive: false,
                })),
            }],
            ..Default::default()
        };
        let meta = AppProto {
            data: metapb::Data {
                resources: Some(metapb::Resources {
                    services: [("typescript".to_string(), service)].into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            repo: Default::default(),
        };
        let tracing = CallTracing::default();
        tracing.set_routes(&meta_routes(&meta));
        for path in ["/", "/greetings"] {
            assert_eq!(
                tracing.routes.route("typescript", "GET", path).as_deref(),
                Some("/{*rest}"),
                "{path}"
            );
        }
        assert_eq!(tracing.routes.route("python", "GET", "/whoami"), None);
    }

    /// A topic remapped to a name NSQ doesn't take fails the run, naming
    /// the topic and the setting.
    #[test]
    fn a_remapped_topic_nsq_cant_name_is_said() {
        use encore_lib::metapb;
        use encore_lib::settings::{NsqBroker, PubSubBinding};
        let mut resources = metapb::Resources::default();
        for topic in ["orders", "signups"] {
            resources.pubsub_topics.insert(
                topic.into(),
                metapb::PubSubTopic {
                    name: topic.into(),
                    ..Default::default()
                },
            );
        }
        let meta = AppProto {
            data: metapb::Data {
                resources: Some(resources),
                ..Default::default()
            },
            repo: Default::default(),
        };
        let mut bindings = ResourceBindings::default();
        assert_eq!(invalid_remapped_topics(&meta, &bindings), None);
        bindings.pubsub_broker = Some(NsqBroker {
            name: "team".into(),
            hosts: vec!["nsq:4150".into()],
            topic_prefix: Some("p".repeat(60)),
        });
        bindings.pubsub.insert(
            "signups".into(),
            PubSubBinding::Nsq {
                hosts: vec!["nsq:4150".into()],
                topic: None,
            },
        );
        let why = invalid_remapped_topics(&meta, &bindings).unwrap();
        assert!(
            why.starts_with("topic \"orders\" is remapped by [pubsub] default-broker = \"team\", but its name on the NSQ"),
            "{why}"
        );
        assert!(!why.contains("signups"), "{why}");
    }

    /// An ordered topic on an NSQ of its own is said not to be delivered in
    /// order; one on the run's broker, or unordered, is not.
    #[test]
    fn an_ordered_topic_on_an_nsq_is_said_to_be_unordered() {
        use encore_lib::metapb;
        use encore_lib::settings::PubSubBinding;
        let mut resources = metapb::Resources::default();
        for (topic, ordered) in [("carts", true), ("orders", true), ("signups", false)] {
            resources.pubsub_topics.insert(
                topic.into(),
                metapb::PubSubTopic {
                    name: topic.into(),
                    ordered,
                    ..Default::default()
                },
            );
        }
        let meta = AppProto {
            data: metapb::Data {
                resources: Some(resources),
                ..Default::default()
            },
            repo: Default::default(),
        };
        let mut bindings = ResourceBindings::default();
        for topic in ["orders", "signups"] {
            bindings.pubsub.insert(
                topic.into(),
                PubSubBinding::Nsq {
                    hosts: vec!["nsq:4150".into()],
                    topic: None,
                },
            );
        }
        assert_eq!(
            unordered_remapped_topics(&meta, &bindings),
            [(
                "orders".to_string(),
                "topic \"orders\" is ordered, but [resources.pubsub] remaps it to \
                 nsq://nsq:4150, which doesn't deliver messages in order: its subscribers \
                 may handle messages with the same ordering key at once, or out of order"
                    .to_string()
            )]
        );
    }
}
