//! The `encore build` orchestrator.
//!
//! Backs `Builds.Build`. Unlike a local
//! [`run`](super::run), a build touches no infrastructure — it parses the
//! application, selects services with an svcset expression, and runs each
//! selected service's declared **`build`** command, collecting the artifacts
//! under `<output>/release/<service>/`.
//!
//! Each service's `build` command (from its `encore.service.json`) is read
//! straight from the parser's native metadata — it deliberately never enters the
//! `meta.v2` proto, since only the CLI/daemon needs it. The command runs with its
//! working directory set to the service's `root_dir` and is told where to write
//! its artifacts via the `ENCORE_OUTPUT_DIR` environment variable (an absolute
//! path the daemon creates first).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Context as _;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::js_install as install;
use super::parser::Snapshot;
use super::workspace::Registry;
use encore_lib::metapb::Data;
use encore_lib::settings::Integration;
use encore_lib::svcset;

use super::pb::{
    BuildDiagnostic, BuildExit, BuildImage, BuildMessage, BuildOutput as BuildOutputMsg,
    BuildServiceState, BuildStarted, BuildStatus, BuildTargetKind, build_message,
};

mod build_env_file;
mod buildx;
mod cargo_workspace;
pub(crate) mod check;
mod frontends;
pub(crate) mod hooks;
mod image_bins;
mod images;
mod infra_config;
mod metadata;
mod packaging;
mod runtime_image;
mod strategy;

pub use frontends::{FrontendsParams, GatewayUrls};
pub(crate) use strategy::{go_link_args, go_mod_flag};

/// The environment `encore build` runs its subprocesses in: the requesting
/// CLI's, not this daemon's; a service's build commands run in it over what
/// the app's `.env` files and a deployer's `--build-env` file set for the
/// service ([`BuildEnv::with_dotenv`]).
///
/// A daemon outlives any one invocation and carries whatever environment
/// started it, but a build resolves its entire toolchain through the
/// environment — `cargo`, `go`, `uv`, `bun` and `docker` are found on `PATH`,
/// and configured through `CARGO_HOME`, `GOFLAGS`, `npm_config_*`, registry
/// credentials and the like. Building against a stale environment silently
/// picks different tools than the same command run in the user's shell.
///
/// [`Default`] inherits the daemon's, for tests and for callers with no client
/// environment to speak of.
#[derive(Clone, Default)]
pub(crate) struct BuildEnv(Option<Arc<std::collections::BTreeMap<String, String>>>);

impl BuildEnv {
    /// The environment builds run in, already resolved by the caller (see
    /// `daemon::app_environment`).
    pub(crate) fn new(env: std::collections::BTreeMap<String, String>) -> Self {
        Self(Some(Arc::new(env)))
    }

    /// Applies this environment to `cmd`, *replacing* the daemon's rather than
    /// layering over it: leftovers from the daemon's are exactly what this
    /// exists to keep out. A no-op when inheriting.
    pub(super) fn apply(&self, cmd: &mut tokio::process::Command) {
        if let Some(env) = &self.0 {
            cmd.env_clear();
            cmd.envs(env.iter());
        }
    }

    /// This environment over `dotenv`, what the app's `.env` files and the
    /// `--build-env` file set for a service or static frontend (see
    /// `daemon::with_dotenv`): the client's variables win.
    pub(super) fn with_dotenv(&self, dotenv: std::collections::BTreeMap<String, String>) -> Self {
        Self(crate::daemon::with_dotenv(self.0.as_deref(), dotenv).map(Arc::new))
    }

    /// This environment without `key`: the daemon's when inheriting, less
    /// it.
    pub(super) fn without(&self, key: &str) -> Self {
        let mut env: std::collections::BTreeMap<String, String> = match &self.0 {
            Some(env) => (**env).clone(),
            None => std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect(),
        };
        env.remove(key);
        Self(Some(Arc::new(env)))
    }

    /// The underlying map, for handing to a library that spawns on our behalf
    /// (see `ImageBuilder::docker_load`). `None` means inherit.
    pub(crate) fn as_map(&self) -> Option<&std::collections::BTreeMap<String, String>> {
        self.0.as_deref()
    }

    /// This environment's value for `key`, falling back to the daemon's own
    /// when inheriting. Use this rather than [`std::env::var_os`] wherever a
    /// build reads configuration, so what the build *decides* agrees with what
    /// its subprocesses actually see.
    pub(super) fn var(&self, key: &str) -> Option<std::ffi::OsString> {
        match &self.0 {
            Some(env) => env.get(key).map(std::ffi::OsString::from),
            None => std::env::var_os(key),
        }
    }
}

/// The environment variable naming the absolute directory a service's `build`
/// command should write its release artifacts to.
pub(super) const OUTPUT_DIR_ENV: &str = "ENCORE_OUTPUT_DIR";
/// The environment variable naming the service being built.
pub(super) const SERVICE_ENV: &str = "ENCORE_SERVICE";

/// The environment variable naming a pull-through registry proxy that the
/// daemonless backend fetches base images through, as a URL such as
/// `http://127.0.0.1:5000` (see [`encore_docker_build::RegistryProxy`]). Encore
/// Cloud's builder sets it to its host's proxy.
const REGISTRY_PROXY_ENV: &str = "ENCORE_REGISTRY_PROXY";

/// What a build streams (`Builds.Build`): a structured [`BuildMessage`]
/// stream (per-service lifecycle, tagged output, diagnostics,
/// and a final exit), mirroring a run's.
pub type BuildStream = Pin<Box<dyn Stream<Item = Result<BuildMessage, Status>> + Send>>;

/// The raw output channel shared by the build tasks; each message is one
/// [`BuildMessage`] relayed to the client. Prefer [`BuildTx`], which owns the
/// emitting service tag, over sending on this directly.
pub(super) type Tx = mpsc::Sender<Result<BuildMessage, Status>>;

/// A service-scoped handle over the build output channel. It owns the name of
/// the service whose output/state it emits (`None` = build-level status), so the
/// emission sites never repeat a `[service] ` prefix — identity travels in the
/// message tag instead. Cheap to clone.
#[derive(Clone)]
pub(super) struct BuildTx {
    tx: Tx,
    /// The emitting service; `None` for build-level status lines and events.
    service: Option<String>,
}

impl BuildTx {
    /// A build-level handle (untagged output, build-level events).
    pub(super) fn root(tx: Tx) -> Self {
        Self { tx, service: None }
    }

    /// A handle scoped to `service`; its output/state is tagged with that name.
    pub(super) fn service(&self, service: impl Into<String>) -> Self {
        Self {
            tx: self.tx.clone(),
            service: Some(service.into()),
        }
    }

    fn tag(&self) -> String {
        self.service.clone().unwrap_or_default()
    }

    /// Wraps a oneof payload in a freshly-timestamped envelope and sends it, so
    /// every message the CLI receives carries the wall-clock time it was emitted.
    /// Returns whether the client is still connected, so `pump` can stop reading
    /// on disconnect.
    async fn send(&self, msg: build_message::Msg) -> bool {
        self.tx.send(Ok(stamped(msg))).await.is_ok()
    }

    /// Sends a raw output chunk tagged with this handle's service. Returns whether
    /// the client is still connected, so `pump` can stop reading on disconnect.
    async fn out(&self, stdout: Vec<u8>, stderr: Vec<u8>) -> bool {
        self.send(build_message::Msg::Output(BuildOutputMsg {
            stdout,
            stderr,
            service: self.tag(),
        }))
        .await
    }

    /// A stdout status line, terminated with a newline.
    pub(super) async fn status(&self, line: impl AsRef<str>) {
        let _ = self
            .out(format!("{}\n", line.as_ref()).into_bytes(), Vec::new())
            .await;
    }

    /// A stderr line, terminated with a newline.
    pub(super) async fn errline(&self, line: impl Into<String>) {
        let _ = self
            .out(Vec::new(), format!("{}\n", line.into()).into_bytes())
            .await;
    }

    /// Announces the build's identity and service count (build-level).
    async fn started(&self, app: String, target: BuildTargetKind, service_count: u32) {
        self.send(build_message::Msg::Started(BuildStarted {
            app,
            target: target as i32,
            service_count,
        }))
        .await;
    }

    /// Emits a lifecycle transition for this handle's service. `detail` is
    /// terminal-only (a reason on `Failed`, or the target on `Packaging`).
    async fn state(&self, status: BuildStatus, detail: Option<String>) {
        self.send(build_message::Msg::ServiceState(BuildServiceState {
            service: self.tag(),
            status: status as i32,
            detail,
        }))
        .await;
    }

    /// Reports an image that was built.
    async fn image(&self, name: String) {
        self.send(build_message::Msg::Image(BuildImage { name }))
            .await;
    }

    /// Emits a compile/parse diagnostic (build-level Problem).
    async fn diagnostic(&self, summary: String, rendered: String, fatal: bool) {
        self.send(build_message::Msg::Diagnostic(BuildDiagnostic {
            warning: false,
            summary,
            rendered,
            fatal,
        }))
        .await;
    }
}

/// The frontends and gateways service `service`'s code looks up the URL of,
/// by name, and the ClickHouse databases it uses: its usage of them, as the
/// metadata `meta` records it. All a service's processes are given of the
/// environment's, besides the frontend and gateway it hosts, deployed and in
/// a local run alike.
pub(crate) fn named_by(
    meta: &encore_lib::metapb::Data,
    service: &str,
) -> encore_runtimecfg::slice::Named {
    let usage = meta
        .resources
        .as_ref()
        .and_then(|r| r.services.get(service))
        .and_then(|svc| svc.def.as_ref())
        .and_then(|def| def.resource_usage.as_ref());
    encore_runtimecfg::slice::Named {
        frontends: usage
            .into_iter()
            .flat_map(|u| &u.frontends)
            .map(|f| f.frontend.clone())
            .collect(),
        gateways: usage
            .into_iter()
            .flat_map(|u| &u.gateways)
            .map(|g| g.gateway.clone())
            .collect(),
        clickhouse_databases: crate::daemon::infra::clickhouse::roles::service_access(usage)
            .into_iter()
            .map(|(db, access)| (db, clickhouse_access(access)))
            .collect(),
    }
}

fn clickhouse_access(
    access: crate::daemon::infra::clickhouse::roles::Access,
) -> encore_runtimecfg::slice::ClickHouseAccess {
    use crate::daemon::infra::clickhouse::roles::Access;
    use encore_runtimecfg::slice::ClickHouseAccess;
    match access {
        Access::Read => ClickHouseAccess::Read,
        Access::Write => ClickHouseAccess::Write,
        Access::Admin => ClickHouseAccess::Admin,
    }
}

/// A single service's build spec, read from the parser's native metadata.
#[derive(Clone)]
struct ServiceBuild {
    /// The build strategy (from the service's `encore.service.json`), resolved
    /// against its language. Read from the native metadata — it deliberately
    /// never enters the meta proto.
    build: encore_parser::ir::BuildConfig,
    /// The commands run before and after `build` (ADR 0011).
    hooks: encore_parser::ir::BuildHooks,
    /// The service's language. Drives the default base image (independent of the
    /// build strategy — a frontend's Script build still runs on its lang's runtime).
    lang: encore_parser::ir::ServiceLang,
    /// The service's directory — the working directory for its build strategy
    /// (already an absolute path, since the daemon parses with an absolute root).
    root_dir: PathBuf,
    /// The service's `docker` packaging config, if any (base image, entrypoint).
    /// Read from the native metadata; used only by the oci/docker packagers.
    docker: Option<encore_parser::ir::DockerConfig>,
    /// The entry Encore generates for a TypeScript framework service (parser
    /// ADR 0010), bundled in place of its entrypoints; `None` bundles its own.
    ts_entry: Option<PathBuf>,
    /// Whether a TypeScript service's image runs it on Bun: its
    /// `runtime`.
    bun: bool,
    /// The routes of every endpoint it declares, exposed or not, which its
    /// process in the container spec carries.
    routes: Vec<encore_lib::runtimepb::hosted_service::Route>,
    /// Whether it hosts a gateway (parser ADR 0008): its process is then that
    /// gateway's program, built and packaged as a service is: a Go one is
    /// built with the `encore_gateway` tag, linking the SDK core's gateway
    /// variant, and a Python or TypeScript one's image holds its runtime's
    /// gateway variant, which the program loads.
    hosts_gateway: bool,
    /// The frontends and gateways its code looks up the URL of: its usage of
    /// them in the metadata, which its processes in the container spec
    /// carry, and the supervisor gives them only these of the environment's,
    /// with those it hosts.
    named: encore_runtimecfg::slice::Named,
    /// Its Workers (parser ADR 0014), each built from its `entry` into the
    /// service's release layout and run as a process of its own.
    workers: Vec<encore_parser::ir::Worker>,
    /// Whether it has a main process: not when its `run` is `"none"`, and
    /// only its Workers are built and run.
    main: bool,
    /// A Python service's entry, when its `run` names one; detected
    /// otherwise.
    python_entry: Option<String>,
    /// Its `args`, which the command a release starts its main process with
    /// ends with when Encore derives that command from its target, rather
    /// than its `start` giving it.
    args: Vec<String>,
}

/// The parsed application: the metadata proto (for svcset evaluation) plus the
/// per-service build specs (read from the native metadata) and any diagnostics.
struct ParsedApp {
    meta: Data,
    /// The source information `meta`'s paths and types resolve against.
    repo: encore_lib::metapb::RepoInfo,
    diagnostics: Vec<String>,
    footer: Option<String>,
    error_count: usize,
    services: HashMap<String, ServiceBuild>,
    /// Whether the app declares any SQL database. Every image that runs a
    /// service then runs the infra proxy.
    has_sql: bool,
    /// The gateways the app declares with code, by name: its services that
    /// host one. Every image's container spec names them, so that no
    /// container serves one without its program.
    gateways_with_code: Vec<String>,
    /// Non-fatal problems from materializing the generated clients.
    client_warnings: Vec<String>,
    /// The TypeScript services whose `run` command starts Bun but whose
    /// image runs them on Node, which a build warns of.
    bun_locally: HashSet<String>,
    /// The static frontends (`encore.frontend.json`), by name.
    frontends: std::collections::BTreeMap<String, frontends::FrontendBuild>,
    /// The names of the frontends services host, which are built as their
    /// services are.
    hosted_frontends: Vec<String>,
    /// Every value a deployer can give the app's configs, from the config
    /// files as the parse had them (see `daemon::config::deployable`).
    /// `None` when the app declares no configs.
    configs: Option<encore_lib::buildpb::ConfigValues>,
    /// The framework services Encore generates an entry for, with their
    /// parsed APIs: written once their packages are installed, since it goes
    /// into their `node_modules`.
    entries: HashMap<
        String,
        (
            encore_parser::ir::Service,
            Option<encore_parser::ir::ServiceApi>,
        ),
    >,
    /// The app's declared domains, used when generating framework entries so
    /// endpoints inherit domain tags alongside service and endpoint tags.
    domains: Arc<Vec<encore_parser::ir::Domain>>,
}

/// The build output the client selected, with its parameters.
pub enum OutputTarget {
    /// Per-service folders under `<output_dir>/release/<service>/` (the default).
    Dist { output_dir: Option<PathBuf> },
    /// An OCI image layout per image, under `<output_dir>/<name>/`.
    Oci {
        output_dir: Option<PathBuf>,
        tag: Option<String>,
        /// Use the daemonless native assembly rather than the default buildx backend.
        native: bool,
    },
    /// A Docker image loaded into the local daemon, or pushed when `push` is set.
    Docker {
        infra_config: Option<PathBuf>,
        tag: String,
        push: bool,
        native: bool,
    },
}

/// Per-service image packaging step for the `oci`/`docker` outputs. `dist` has
/// none.
#[derive(Clone)]
enum PackageStep {
    Oci {
        out_dir: PathBuf,
        tag: Option<String>,
        native: bool,
    },
    Docker {
        tag: String,
        push: bool,
        native: bool,
    },
}

impl PackageStep {
    /// Whether the daemonless native backend was requested (vs. the default buildx).
    fn native(&self) -> bool {
        match self {
            PackageStep::Oci { native, .. } | PackageStep::Docker { native, .. } => *native,
        }
    }
}

/// The default target platform for *image* outputs when the request leaves it
/// empty: `linux/<host-arch>` (images run in Linux containers).
pub fn default_platform() -> String {
    format!("linux/{}", host_arch())
}

/// The host's own `os/arch` platform (e.g. `darwin/arm64`) — the default (and only
/// supported) target for `dist`, which produces a binary for the machine it runs
/// on rather than a container image. Using the host avoids cross-compiling cgo,
/// which would need a C cross-toolchain we don't require.
pub fn host_platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    format!("{os}/{}", host_arch())
}

/// The host architecture in Go/OCI naming (`arm64`, `amd64`, …).
fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    }
}

/// Application build inputs shared by the output stream and build driver.
pub struct StartParams {
    /// Where the app is parsed: its checkout's parse is the build's.
    pub workspaces: Arc<Registry>,
    pub app_root: PathBuf,
    pub service_set: svcset::Expr,
    pub target: OutputTarget,
    pub platform: String,
    pub build_config: String,
    /// Ignore the image-groups file, and put the selected services that share
    /// a base image into one image (see [`images::group_by_base`]).
    pub group_by_base_image: bool,
    /// Where to write the build's metadata (see [`metadata::write`]), if
    /// anywhere.
    pub metadata_out: Option<PathBuf>,
    /// The static frontends to build, and where to write them.
    pub frontends: FrontendsParams,
    /// The file of a deployer's environment variables for the build commands
    /// of the services and static frontends (ADR 0010), if any: an absolute
    /// path.
    pub build_env: Option<PathBuf>,
    /// Where the gateways the static frontends call are reached, for their
    /// gateway URL variables.
    pub gateway_urls: GatewayUrls,
    /// The optional integrations compiled into the services' runtimes.
    pub integrations: BTreeSet<Integration>,
    pub concurrency: usize,
    pub color: bool,
    pub env: BuildEnv,
}

/// Starts a build and returns its output stream.
///
/// `service_set` is the (already alias-expanded) svcset expression selecting
/// which services to build; `target` is the output kind and its parameters;
/// `platform` is the target OS/arch for image outputs; `concurrency` bounds how
/// many services build in parallel (0 means the number of available CPUs);
/// `color` selects ANSI diagnostics.
///
/// The build is cancelled — its running child processes killed — when the daemon
/// shuts down (`shutdown`) or the client disconnects (the output stream is
/// dropped).
pub fn start(params: StartParams, shutdown: CancellationToken) -> BuildStream {
    let (tx, rx) = mpsc::channel(64);
    let cancel = CancellationToken::new();

    tokio::spawn(async move {
        // Cancel the build (killing its child processes) if the daemon shuts down
        // or the client disconnects, so a build never holds up graceful shutdown
        // or outlives its client. This watcher holds a `Sender` clone only to
        // observe the receiver closing; it is aborted once the build finishes so
        // that clone is dropped and the response stream can end.
        let watcher = {
            let cancel = cancel.clone();
            let closed = tx.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = shutdown.cancelled() => {}
                    _ = closed.closed() => {}
                }
                cancel.cancel();
            })
        };

        let code = run_all(params, tx.clone(), cancel.clone()).await;
        let _ = tx.send(Ok(exit_msg(code))).await;

        // The build is done: stop the watcher so its `Sender` clone is dropped.
        // With `run_all`'s clone already dropped and `tx` dropped at the end of
        // this task, all senders are gone and the response stream ends.
        watcher.abort();
        let _ = watcher.await;
    });

    Box::pin(ReceiverStream::new(rx))
}

/// Drives a build to completion, returning the process exit code to report to the
/// client (0 on full success, 1 on any failure).
async fn run_all(params: StartParams, tx: Tx, cancel: CancellationToken) -> i32 {
    let StartParams {
        workspaces,
        app_root,
        service_set,
        target,
        platform,
        build_config,
        group_by_base_image,
        metadata_out,
        frontends: frontends_params,
        build_env,
        gateway_urls,
        integrations,
        concurrency,
        color,
        env,
    } = params;
    let tx = BuildTx::root(tx);
    // What the build downloads (a runtime, the image binaries) is said in its
    // log as it goes, rather than the build seeming to hang.
    let _downloads = {
        let tx = tx.clone();
        crate::components::feed::follow(&crate::components::Installer::global(), move |line| {
            let tx = tx.clone();
            async move {
                match line {
                    crate::components::feed::Line::Note(text) => tx.status(text).await,
                    crate::components::feed::Line::Error(text) => tx.errline(text).await,
                }
            }
        })
    };

    // A deployer's variables for the build commands, read before the parse so
    // that a bad file fails fast. It may hold secrets: what is wrong with it
    // is said without its values.
    if let Err(e) = gateway_urls.check() {
        tx.errline(format!("error: {e}")).await;
        return 1;
    }
    let build_env = match &build_env {
        Some(path) => match build_env_file::BuildEnvFile::read(path).await {
            Ok(file) => Some(file),
            Err(e) => {
                tx.errline(format!("error: --build-env {}: {e}", path.display()))
                    .await;
                return 1;
            }
        },
        None => None,
    };

    // Parse the application. A parse error (bad app, no sources) or diagnostics
    // with errors mean we can't know what to build, so fail before running.
    // These are code diagnostics — surface them as structured Problems (like
    // `run`), so the TUI can show a real Problems view instead of raw stderr.
    let parsed = match parse(&workspaces, app_root.clone(), color).await {
        Ok(parsed) => parsed,
        Err(e) => {
            tx.diagnostic(format!("{e:#}"), format!("error: {e:#}"), true)
                .await;
            return 1;
        }
    };
    if parsed.error_count > 0 {
        let mut rendered = parsed.diagnostics.join("\n");
        if let Some(footer) = &parsed.footer {
            rendered.push_str(footer);
        }
        let summary = format!("{} build error(s)", parsed.error_count);
        tx.diagnostic(summary, rendered, true).await;
        return 1;
    }
    for w in &parsed.client_warnings {
        tx.errline(format!("generated clients: {w}")).await;
    }

    if let Some(file) = &build_env {
        for name in &file.left_out {
            tx.errline(format!(
                "warning: ignoring {name:?} from `--build-env` because Encore sets it automatically"
            ))
            .await;
        }
        // Services and static frontends are one namespace, and a frontend a
        // service hosts has its name.
        let unknown = file.unknown(|unit| {
            parsed.services.contains_key(unit) || parsed.frontends.contains_key(unit)
        });
        if !unknown.is_empty() {
            let unknown: Vec<String> = unknown.iter().map(|u| format!("{u:?}")).collect();
            tx.errline(format!(
                "warning: ignoring `--build-env` variables for unknown service or static \
                 frontend: {}",
                unknown.join(", ")
            ))
            .await;
        }
    }

    // Select the services to build.
    let mut names = match svcset::eval(&service_set, &parsed.meta) {
        Ok(names) => names,
        Err(e) => {
            tx.errline(format!("error: invalid service selection: {e}"))
                .await;
            return 1;
        }
    };
    // The static frontends, built to files of their own (ADR 0009): where
    // asked to, and by `dist` beside its release unless told not to.
    let staging_base = match &target {
        OutputTarget::Dist { output_dir } => {
            output_dir.clone().unwrap_or_else(|| app_root.join("dist"))
        }
        _ => app_root.join("dist"),
    };
    let dist_base = matches!(target, OutputTarget::Dist { .. }).then_some(staging_base.as_path());
    let selected = frontends::out_dir(&frontends_params, dist_base).and_then(|out| {
        let select = |out| {
            let names = &frontends_params.names;
            frontends::select(&parsed.frontends, &parsed.hosted_frontends, names)
                .map(|names| (Arc::new(out), names))
        };
        out.map(select).transpose()
    });
    let (frontends_out, frontend_names) = match selected {
        Ok(Some((out, names))) => (Some(out), names),
        Ok(None) => (None, Vec::new()),
        Err(e) => {
            tx.errline(format!("error: {e}")).await;
            return 1;
        }
    };
    let frontend_specs: Vec<(String, frontends::FrontendBuild)> = frontend_names
        .iter()
        .map(|name| (name.clone(), parsed.frontends[name].clone()))
        .collect();
    if names.is_empty() && frontend_specs.is_empty() {
        tx.errline(empty_selection_error(&parsed, &target)).await;
        return 1;
    }
    for name in names.iter().filter(|n| parsed.bun_locally.contains(*n)) {
        tx.errline(format!(
            "warning: service {name:?} runs on Bun locally, but its container image defaults \
             to Node; set \"runtime\": \"bun\" in encore.service.json to run it on Bun"
        ))
        .await;
    }
    // A pinned version no runtime image has keeps its language's image, which
    // the app's other services can't share.
    if !matches!(target, OutputTarget::Dist { .. }) {
        for name in &names {
            let Some(spec) = parsed.services.get(name) else {
                continue;
            };
            let own = spec
                .docker
                .as_ref()
                .and_then(|d| d.base_image.as_ref())
                .is_some();
            if let (false, packaging::BaseChoice::Image(base)) = (own, packaging::base_choice(spec))
            {
                tx.status(format!(
                    "note: service {name:?} pins a version no shared runtime image has, so its \
                     image is {base}, which services of other languages can't share"
                ))
                .await;
            }
        }
    }

    // Image outputs package services by image: the selected services that
    // share a base image, or the groups of `encore.build.toml`. A group is
    // built whole, so selecting one of its services builds the others too.
    let images = if matches!(target, OutputTarget::Dist { .. }) {
        Vec::new()
    } else if group_by_base_image {
        let services = names
            .iter()
            .filter_map(|name| Some((name.as_str(), parsed.services.get(name)?)));
        images::group_by_base(packaging::grouping_bases(services))
    } else {
        let groups = if build_config.is_empty() {
            images::load_groups(&app_root.join("encore.build.toml"))
        } else {
            images::load_named_groups(Path::new(&build_config))
        };
        let all_names: Vec<String> = parsed.services.keys().cloned().collect();
        let all_images = match groups.and_then(|g| images::resolve_images(&g, &all_names)) {
            Ok(images) => images,
            Err(e) => {
                tx.errline(format!("error: {e}")).await;
                return 1;
            }
        };
        let selected: std::collections::HashSet<String> = names.iter().cloned().collect();
        let images: Vec<images::Image> = all_images
            .into_iter()
            .filter(|img| img.members.iter().any(|m| selected.contains(m)))
            .collect();
        for img in &images {
            for member in img.members.iter().filter(|m| !selected.contains(*m)) {
                tx.status(format!(
                    "==> image {:?} also holds {member}, so it is built too",
                    img.name
                ))
                .await;
                names.push(member.clone());
            }
        }
        images
    };

    // Check every config before starting any build or push. Package these
    // exact bytes, even if a hook changes the file while the build runs.
    let mut configs = HashMap::new();
    if let OutputTarget::Docker {
        infra_config: Some(path),
        ..
    } = &target
    {
        match infra_config::load(path, &images, &parsed.meta) {
            Ok(validated) => configs = validated,
            Err(errors) => {
                for err in errors {
                    tx.errline(format!("error: {err}")).await;
                }
                return 1;
            }
        }
    }

    // Resolve each service's build spec; one with no `build` command is a
    // hard error (nothing partial gets shipped silently).
    let mut specs: Vec<(String, ServiceBuild)> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for name in &names {
        match parsed.services.get(name) {
            Some(spec) if !strategy::build_missing(&spec.build) => {
                specs.push((name.clone(), spec.clone()))
            }
            _ => missing.push(name.clone()),
        }
    }
    if !missing.is_empty() {
        tx.errline(format!(
            "error: the following selected service(s) have no \"build\".\"cmd\" \
             in their encore.service.json: {}",
            missing.join(", ")
        ))
        .await;
        return 1;
    }

    // Each service's dependency on the SDK made this Encore's before it is
    // built; one on a newer SDK fails the build. The TypeScript services'
    // packages it makes stale are installed again with the others', below.
    let to_align: Vec<(String, ServiceBuild)> = specs.clone();
    let (align_root, align_env) = (app_root.clone(), env.clone());
    let sdk = tokio::task::spawn_blocking(move || {
        crate::sdk_deps::align_for_build(
            &align_root,
            to_align
                .iter()
                .map(|(name, spec)| crate::sdk_deps::ServiceDir {
                    name,
                    dir: &spec.root_dir,
                    lang: spec.lang,
                    install: install::configured(&spec.build),
                }),
            align_env.as_map(),
        )
    })
    .await;
    let stale = match sdk {
        Ok(report) => {
            if !report.errors.is_empty() {
                for err in report.errors {
                    tx.errline(format!("error: {err}")).await;
                }
                return 1;
            }
            report.stale
        }
        Err(e) => {
            tx.errline(format!("error: the SDK dependency task panicked: {e}"))
                .await;
            return 1;
        }
    };

    // Staging: each service's strategy stages into <staging_base>/release/<name>.
    // For dist that directory is the artifact; for oci/docker it is the staging
    // area the image is assembled from (kept under <app_root>/dist).
    let release = staging_base.join("release");

    // For image outputs, resolve each image's packaging step — expanding the
    // {name} tag template and rejecting colliding tags across images.
    let package_steps = match resolve_package_steps(&target, &app_root, &images) {
        Ok(steps) => steps,
        Err(msg) => {
            tx.errline(msg).await;
            return 1;
        }
    };

    // Every image runs the supervisor, which serves the container's edge,
    // built for the image's platform, and in an app with SQL databases the
    // infra proxy.
    let runs_infra_proxy = images
        .iter()
        .any(|image| packaging::runs_infra_proxy(image, parsed.has_sql));
    let bins = if images.is_empty() {
        None
    } else {
        let Some(image_platform) = encore_docker_build::Platform::parse(&platform) else {
            tx.errline(format!(
                "error: invalid --platform {platform:?} (expected os/arch, e.g. linux/amd64)"
            ))
            .await;
            return 1;
        };
        let resolved = async {
            Ok::<_, image_bins::ImageBinError>(packaging::EncoreBins {
                supervisor: image_bins::resolve(image_bins::SUPERVISOR, &image_platform).await?,
                infra_proxy: match runs_infra_proxy {
                    true => {
                        Some(image_bins::resolve(image_bins::INFRA_PROXY, &image_platform).await?)
                    }
                    false => None,
                },
            })
        };
        match resolved.await {
            Ok(bins) => Some(Arc::new(bins)),
            Err(e) => {
                tx.errline(format!("error: {e}")).await;
                return 1;
            }
        }
    };
    let revision = if images.is_empty() && metadata_out.is_none() {
        None
    } else {
        crate::git::run(&app_root, &["rev-parse", "HEAD"]).ok()
    };

    let permits = if concurrency == 0 {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    } else {
        concurrency
    };

    // Announce the build's identity and paint every service as PENDING up
    // front, so the TUI can show the full plan before anything runs.
    tx.started(
        crate::daemon::run::namespace::app_dir_name(&app_root),
        target_kind(&target),
        (specs.len() + frontend_specs.len()) as u32,
    )
    .await;
    let units = specs.iter().map(|(name, _)| name);
    for name in units.chain(frontend_specs.iter().map(|(name, _)| name)) {
        tx.service(name).state(BuildStatus::Pending, None).await;
    }
    let building = match frontend_specs.len() {
        0 => format!("{} service(s)", specs.len()),
        n => format!("{} service(s) and {n} frontend(s)", specs.len()),
    };
    tx.status(format!(
        "==> building {building} (up to {permits} in parallel)"
    ))
    .await;

    // The JavaScript services' and frontends' packages, and then the entries
    // Encore generates into the services'.
    if !install_packages(
        &app_root,
        &specs,
        &frontend_specs,
        &stale,
        &env,
        &tx,
        &cancel,
    )
    .await
    {
        return 1;
    }
    for (name, spec) in &mut specs {
        let Some((svc, api)) = parsed.entries.get(name).cloned() else {
            continue;
        };
        let domains = Arc::clone(&parsed.domains);
        let written = tokio::task::spawn_blocking(move || {
            crate::ts_entry::write_entry(&svc, api.as_ref(), &domains)
        })
        .await;
        match written {
            Ok(Ok(entry)) => spec.ts_entry = entry,
            Ok(Err(e)) => {
                fail_services(&tx, std::slice::from_ref(name), &format!("{e:#}")).await;
                return 1;
            }
            Err(e) => {
                fail_services(&tx, std::slice::from_ref(name), &e.to_string()).await;
                return 1;
            }
        }
    }

    // Build under a shared concurrency limit: each service stages into a fresh
    // `release/<service>/` directory, and for image outputs each image is then
    // assembled from its services.
    let mut cx = TaskCx {
        sem: Arc::new(Semaphore::new(permits)),
        platform: Arc::new(platform),
        integrations: Arc::new(integrations),
        app_root: app_root.clone(),
        release: release.clone(),
        env,
        dotenv: Arc::new(build_dotenv(
            &parsed.meta,
            specs.iter().map(|(name, _)| name),
            frontend_specs
                .iter()
                .map(|(name, spec)| (name, gateway_urls.env(&spec.gateways))),
            build_env.as_ref(),
        )),
        app_has_sql: parsed.has_sql,
        metrics: crate::daemon::run::runtime_config::declared_metrics(&parsed.meta).into(),
        reqctx_fields: crate::daemon::run::runtime_config::declared_reqctx_fields(&parsed.meta)
            .into(),
        app_configs: crate::daemon::config::declared(&parsed.meta).into(),
        gateways_with_code: parsed.gateways_with_code.clone().into(),
        gateway_cors: Arc::new(packaging::declared_gateway_cors(&parsed.meta)),
        gateway_paths: Arc::new(packaging::declared_gateway_paths(&parsed.meta)),
        gateway_csrf: Arc::new(packaging::declared_gateway_csrf(&parsed.meta)),
        worker_subscriptions: packaging::declared_worker_subscriptions(&parsed.meta).into(),
        topics: packaging::declared_topics(&parsed.meta).into(),
        cargo_groups: Default::default(),
        cancel: cancel.clone(),
    };
    let image_count = images.len();
    let by_name: HashMap<String, ServiceBuild> = specs.iter().cloned().collect();
    let jobs: Vec<ImageJob> = images
        .into_iter()
        .map(|image| ImageJob {
            config: configs.remove(&image.name),
            members: image
                .members
                .iter()
                .map(|m| (m.clone(), by_name[m].clone()))
                .collect(),
            step: package_steps[&image.name].clone(),
            labels: image_labels(&image, revision.as_deref()),
            bins: Arc::clone(bins.as_ref().expect("resolved for image outputs")),
            image,
        })
        .collect();
    // The Rust services staged on this host, which the buildx backend does
    // not build, are built with the others of their workspace.
    let native: Vec<(&String, &ServiceBuild)> = if image_count == 0 {
        specs.iter().map(|(name, spec)| (name, spec)).collect()
    } else {
        jobs.iter()
            .filter(|job| buildx_service(&job.members, &job.step).is_none())
            .flat_map(|job| job.members.iter().map(|(name, spec)| (name, spec)))
            .collect()
    };
    let cargo_groups = cargo_workspace::plan(native, &cx, &tx).await;
    cx.cargo_groups = Arc::new(cargo_groups);
    let mut set: JoinSet<Outcome> = JoinSet::new();
    // The frontends beside the services, under the same limit.
    if let Some(out) = &frontends_out {
        for (name, spec) in frontend_specs.clone() {
            let (tx, cx, out) = (tx.service(&name), cx.clone(), Arc::clone(out));
            set.spawn(async move {
                match frontends::build(name, spec, out, cx, tx).await {
                    Some(built) => Outcome::Frontend(built),
                    None => Outcome::Failed,
                }
            });
        }
    }
    if image_count == 0 {
        for (name, spec) in specs.clone() {
            // Scope the handle to this service: all its output/state is tagged
            // with its name (no `[service] ` prefix), so the TUI buckets it.
            let tx = tx.service(&name);
            let cx = cx.clone();
            set.spawn(async move { build_dist(&name, &spec, &cx, &tx).await });
        }
    } else {
        for job in jobs {
            let cx = cx.clone();
            let tx = tx.clone();
            set.spawn(async move { build_image(job, &cx, &tx).await });
        }
    }

    let mut worst = 0;
    let mut delivered = Vec::new();
    let mut built_frontends = Vec::new();
    while let Some(res) = set.join_next().await {
        match res {
            Ok(Outcome::Staged) => {}
            Ok(Outcome::Delivered(image)) => delivered.push(image),
            Ok(Outcome::Frontend(frontend)) => built_frontends.push(frontend),
            // A failed task already emitted per-service FAILED states; just
            // fold it into the overall exit code.
            Ok(Outcome::Failed) => worst = 1,
            Err(e) => {
                worst = 1;
                tx.errline(format!("==> a build task failed: {e}")).await;
            }
        }
    }

    // A failed build delivered nothing to deploy, so it has no metadata.
    if let (0, Some(dir)) = (worst, metadata_out) {
        let info = metadata::build_info(revision, &cx.platform, delivered, built_frontends);
        let (written_to, app_root) = (dir.clone(), app_root.clone());
        let written = tokio::task::spawn_blocking(move || {
            let configs = parsed.configs;
            let (meta, repo) = (&parsed.meta, &parsed.repo);
            metadata::write(&written_to, &app_root, meta, repo, &info, configs.as_ref())
                .map(|()| configs)
        })
        .await;
        match written {
            Ok(Ok(configs)) => {
                // Wrong values don't fail the build: an app may never deploy
                // to the environments they are wrong in. A deploy to one is
                // refused with the same errors.
                let invalid = configs.iter().flat_map(|c| &c.targets);
                for target in invalid.filter(|t| !t.errors.is_empty()) {
                    let env = match target.env_name.as_str() {
                        "" => target.env_type.clone(),
                        name => format!("@{name} as {}", target.env_type),
                    };
                    tx.status(format!(
                        "==> warning: config values for {env} are invalid and would block a \
                         deploy:\n{}",
                        target.errors.join("\n")
                    ))
                    .await;
                }
                tx.status(format!("==> metadata -> {}", dir.display()))
                    .await
            }
            Ok(Err(e)) => {
                worst = 1;
                tx.errline(format!("error: {e}")).await;
            }
            Err(e) => {
                worst = 1;
                tx.errline(format!("==> writing the metadata failed: {e}"))
                    .await;
            }
        }
    }

    if worst != 0 {
        tx.errline("==> build failed").await;
        return worst;
    }
    if image_count > 0 {
        tx.status(format!(
            "==> built {} service(s) into {image_count} image(s)",
            specs.len()
        ))
        .await;
    } else if !specs.is_empty() {
        tx.status(format!(
            "==> built {} service(s) -> {}",
            specs.len(),
            release.display()
        ))
        .await;
    }
    if let (Some(out), false) = (&frontends_out, frontend_specs.is_empty()) {
        tx.status(format!(
            "==> built {} frontend(s) -> {}",
            frontend_specs.len(),
            out.display()
        ))
        .await;
    }
    worst
}

/// Keep the remedy on the error line since it may be all a deployer shows.
fn empty_selection_error(app: &ParsedApp, target: &OutputTarget) -> String {
    // A frontend hosted by a service is built as that service.
    if !app.services.is_empty() {
        return "error: no services matched your selection. Change `--services` or omit it \
                to build all services."
            .into();
    }
    if app.frontends.is_empty() {
        return "error: no services or static frontends found. Add `encore.frontend.json` in your \
                static frontend's directory or `encore.service.json` in your service's directory."
            .into();
    }
    let help = match target {
        OutputTarget::Dist { .. } => "Remove `--no-frontends` to build them.",
        OutputTarget::Oci { .. } => "Pass `--frontends-out <DIR>` to build them.",
        OutputTarget::Docker { .. } => "Use `encore build dist` to build them as files.",
    };
    format!("error: this app has only static frontends. {help}")
}

/// Installs the packages of the JavaScript services in `specs` and of the
/// `frontends` (see [`install`]), one install after another since they may
/// share a `node_modules`, and those of the `stale` services, whose
/// `package.json` was just rewritten, without their lockfiles. Whether they
/// all succeeded: a failed one has failed its services and frontends and
/// said why.
async fn install_packages(
    app_root: &Path,
    specs: &[(String, ServiceBuild)],
    frontends: &[(String, frontends::FrontendBuild)],
    stale: &[String],
    env: &BuildEnv,
    tx: &BuildTx,
    cancel: &CancellationToken,
) -> bool {
    let services: Vec<install::Service<'_>> = specs
        .iter()
        .filter(|(name, spec)| {
            // A stale service whose build installs nothing here, such as a
            // Docker one, still gets a lockfile that matches its rewritten
            // `package.json`, for its own build to install from.
            stale.contains(name)
                || matches!(
                    spec.build,
                    encore_parser::ir::BuildConfig::TypeScript(_)
                        | encore_parser::ir::BuildConfig::Script(_)
                )
        })
        .map(|(name, spec)| install::Service {
            name,
            root_dir: &spec.root_dir,
            install: install::configured(&spec.build),
            stale: stale.contains(name),
        })
        .chain(
            frontends
                .iter()
                .filter(|(_, spec)| spec.installs_packages())
                .map(|(name, spec)| install::Service {
                    name,
                    root_dir: &spec.root_dir,
                    install: install::configured(&spec.build),
                    stale: false,
                }),
        )
        .collect();
    let installs = match install::plan(app_root, &services) {
        Ok(installs) => installs,
        Err(refused) => {
            fail_services(tx, &refused.services, &refused.why).await;
            return false;
        }
    };
    for install in installs {
        let Some((program, args)) = install.cmd.split_first() else {
            continue;
        };
        tx.status(format!(
            "==> installing the packages of {} in {}: {}",
            install.services.join(", "),
            install.dir.display(),
            install.cmd.join(" ")
        ))
        .await;
        for name in &install.services {
            tx.service(name).state(BuildStatus::Building, None).await;
        }
        if let Err(e) = strategy::run_in(&install.dir, env, tx, cancel, program, args, &[]).await {
            let hint = match &e {
                strategy::BuildError::Spawn { .. } => {
                    ": is it installed? A service's \"build\".install names another command"
                }
                _ => "",
            };
            fail_services(
                tx,
                &install.services,
                &format!("installing its packages failed: {e}{hint}"),
            )
            .await;
            return false;
        }
    }
    true
}

/// Fails `services` before they built, saying `why`.
async fn fail_services(tx: &BuildTx, services: &[String], why: &str) {
    for name in services {
        tx.service(name)
            .state(BuildStatus::Failed, Some(why.to_string()))
            .await;
    }
    tx.errline(format!("error: {}: {why}", services.join(", ")))
        .await;
    tx.errline("==> build failed").await;
}

/// What the build commands of `services` and of the static frontends
/// `frontends` run with under the build's environment, by name: for a
/// service, what the app's `.env` files set for it (the app root's, then its
/// own), for a frontend its gateway URL variables (paired with its name), and
/// for both, what a deployer's `--build-env` file gives it over that (its
/// `[all]` values, then its own table's). A frontend gets nothing of the
/// `.env` files (ADR 0009).
fn build_dotenv<'a>(
    meta: &Data,
    services: impl IntoIterator<Item = &'a String>,
    frontends: impl IntoIterator<Item = (&'a String, std::collections::BTreeMap<String, String>)>,
    file: Option<&build_env_file::BuildEnvFile>,
) -> HashMap<String, std::collections::BTreeMap<String, String>> {
    let over = |name: &str, dotenv| match file {
        Some(file) => file.over(name, dotenv),
        None => dotenv,
    };
    let services = services.into_iter().map(|name| {
        // A build is given no secrets: a value reading one is the running
        // service's alone, and left out here.
        let dotenv = crate::daemon::meta_dotenv(Some(meta), Some(name));
        let (dotenv, _) = crate::daemon::resolve_dotenv(None, None, dotenv, None);
        (name.clone(), over(name, dotenv))
    });
    let frontends = frontends
        .into_iter()
        .map(|(name, gateway_urls)| (name.clone(), over(name, gateway_urls)));
    services.chain(frontends).collect()
}

/// What every build task shares.
#[derive(Clone)]
struct TaskCx {
    /// Bounds how many services build at once.
    sem: Arc<Semaphore>,
    platform: Arc<String>,
    integrations: Arc<BTreeSet<Integration>>,
    app_root: PathBuf,
    /// Where services stage: `<release>/<service>/`.
    release: PathBuf,
    env: BuildEnv,
    /// What each service's and static frontend's build commands run with
    /// under `env`, by name ([`build_dotenv`]).
    dotenv: Arc<HashMap<String, std::collections::BTreeMap<String, String>>>,
    /// Whether the app declares any SQL database, which decides the images
    /// that run the infra proxy.
    app_has_sql: bool,
    /// The metrics the app declares, which every image's container spec
    /// carries.
    metrics: Arc<[encore_lib::runtimepb::Metric]>,
    /// The Request Context fields the app declares, which every image's
    /// container spec carries.
    reqctx_fields: Arc<[encore_lib::runtimepb::ReqctxField]>,
    /// The configs the app declares, with their schemas, which every image's
    /// container spec carries.
    app_configs: Arc<[encore_lib::runtimepb::AppConfig]>,
    /// The gateways the app declares with code, which every image's container
    /// spec names.
    gateways_with_code: Arc<[String]>,
    /// The CORS policy each gateway the app declares is served with, which
    /// every image's container spec carries.
    gateway_cors:
        Arc<std::collections::BTreeMap<String, encore_lib::runtimepb::DeclaredGatewayCors>>,
    /// The path-handling policy each gateway the app declares is served with,
    /// which every image's container spec carries.
    gateway_paths: Arc<std::collections::BTreeMap<String, encore_lib::runtimepb::gateway::Paths>>,
    /// The CSRF check each gateway the app declares is served with, which
    /// every image's container spec carries.
    gateway_csrf: Arc<std::collections::BTreeMap<String, encore_lib::runtimepb::gateway::Csrf>>,
    /// The subscriptions the app assigns to Workers, which every image's
    /// container spec carries.
    worker_subscriptions: Arc<[encore_lib::runtimepb::WorkerSubscription]>,
    topics: Arc<[encore_lib::runtimepb::Topic]>,
    /// The `cargo build` each Rust service built with others of its
    /// workspace is built by, by service name.
    cargo_groups: Arc<HashMap<String, Arc<cargo_workspace::Group>>>,
    cancel: CancellationToken,
}

/// One image to build: its services and how to deliver it.
struct ImageJob {
    config: Option<infra_config::Config>,
    image: images::Image,
    members: Vec<(String, ServiceBuild)>,
    step: PackageStep,
    labels: std::collections::BTreeMap<String, String>,
    bins: Arc<packaging::EncoreBins>,
}

/// How one build task ended.
enum Outcome {
    Failed,
    /// A service staged for `dist`.
    Staged,
    /// An image delivered.
    Delivered(metadata::DeliveredImage),
    /// A frontend's files written.
    Frontend(encore_lib::buildpb::Frontend),
}

/// The service of an image of `members` that `docker buildx` builds: the
/// default for an image of one service it can build, unless `--native` asked
/// for the daemonless backend. Not one with a `postbuild` hook, which runs on
/// the release the host's build stages and buildx never makes (ADR 0011).
fn buildx_service<'a>(
    members: &'a [(String, ServiceBuild)],
    step: &PackageStep,
) -> Option<(&'a str, &'a ServiceBuild)> {
    match members {
        [(name, spec)]
            if !step.native()
                && buildx::supports(&spec.build, step)
                && spec.hooks.postbuild.is_none() =>
        {
            Some((name, spec))
        }
        _ => None,
    }
}

/// Where an image was delivered: the tag it was pushed or loaded as, if any.
fn image_reference(step: &PackageStep) -> Option<String> {
    match step {
        PackageStep::Oci { tag, .. } => tag.clone(),
        PackageStep::Docker { tag, .. } => Some(tag.clone()),
    }
}

/// An image's labels: provenance, and what it holds.
fn image_labels(
    image: &images::Image,
    revision: Option<&str>,
) -> std::collections::BTreeMap<String, String> {
    let mut labels = std::collections::BTreeMap::from([
        ("dev.encore.services".to_string(), image.members.join(",")),
        (
            "dev.encore.version".to_string(),
            crate::version::VERSION.clone(),
        ),
    ]);
    if let Some(revision) = revision {
        labels.insert(
            "org.opencontainers.image.revision".to_string(),
            revision.to_string(),
        );
    }
    labels
}

/// The wire target kind for a build's output.
fn target_kind(target: &OutputTarget) -> BuildTargetKind {
    match target {
        OutputTarget::Dist { .. } => BuildTargetKind::Dist,
        OutputTarget::Oci { .. } => BuildTargetKind::Oci,
        OutputTarget::Docker { .. } => BuildTargetKind::Docker,
    }
}

/// The app as its checkout's parse has it (see [`Registry::read`]): the metadata
/// proto (for svcset evaluation), rendered diagnostics, and the per-service
/// build specs read from the parser's native metadata.
async fn parse(
    workspaces: &Arc<Registry>,
    app_root: PathBuf,
    color: bool,
) -> anyhow::Result<ParsedApp> {
    // The config values a deployer is given are those of the files the code
    // is parsed from, taken with it: a file edited while the build runs
    // changes neither.
    let root = app_root.clone();
    let (snapshot, configs) = workspaces
        .read(&app_root, move |session| {
            let configs = crate::daemon::config::deployable_with(
                &root,
                &session.config_decls(),
                session.config_env_names(),
                |target| session.config_values(target),
            );
            (Snapshot::of(session), configs)
        })
        .await
        .map_err(|status| anyhow::anyhow!("{}", status.message()))?;
    // Rendering and writing the generated clients is work of its own: off
    // the async workers.
    let mut parsed = tokio::task::spawn_blocking(move || parsed_app(snapshot, &app_root, color))
        .await
        .context("parser task panicked")??;
    parsed.configs = (!crate::daemon::config::declared(&parsed.meta).is_empty()).then_some(configs);
    Ok(parsed)
}

/// What the build needs of the app's parse.
fn parsed_app(snapshot: Snapshot, app_root: &Path, color: bool) -> anyhow::Result<ParsedApp> {
    anyhow::ensure!(
        !snapshot.empty,
        "no source files found in {}",
        app_root.display()
    );
    // Builds compile against the generated clients, so generate them before
    // any unit builds (clean parses only): what cannot be generated is one
    // of the parse's errors, which the caller gates on before building.
    let mut snapshot = snapshot;
    let generated = super::clients::generate(&mut snapshot);
    let Snapshot {
        output: out, files, ..
    } = snapshot;
    // Reuse the daemon parser's renderer for the metadata proto + diagnostics.
    let rendered = super::parser::render(&out, files, app_root, color);
    let client_warnings = match &generated {
        Some(generated) => super::clients::sync(&out, generated).warnings,
        None => Vec::new(),
    };
    // The `build` command and `root_dir` live only in the native metadata.
    // Each service's routes, derived from the metadata's API specs.
    let mut derived =
        encore_parser::routes::from_meta(&rendered.meta.data, rendered.meta.repo.type_set.as_ref());
    anyhow::ensure!(
        derived.unread.is_empty(),
        "reading the metadata's API specs: {}",
        derived.unread.join("; ")
    );
    let mut services = HashMap::new();
    let mut bun_locally = HashSet::new();
    let mut entries = HashMap::new();
    // A release's Go service gets the SDK from its `go.mod`, and links the
    // core from the runtime module published with it (see `go_link_args`).
    // Any other build links the local SDK's, which `sdk_deps` replaces the
    // SDK with: the whole Go SDK, with its libraries.
    if crate::sdk_deps::go_release().is_none()
        && out
            .metadata
            .services
            .iter()
            .any(|svc| matches!(svc.build, encore_parser::ir::BuildConfig::Go(_)))
    {
        crate::components::runtimes::ensure_blocking("runtime/go")?;
    }
    for svc in &out.metadata.services {
        let root_dir = PathBuf::from(&svc.root_dir);
        let api = out
            .metadata
            .service_apis
            .iter()
            .find(|a| a.service == svc.name);
        if encore_parser::ts_entry::builds_entry(svc) {
            entries.insert(svc.name.clone(), (svc.clone(), api.cloned()));
        }
        let routes = derived.services.remove(&svc.name).unwrap_or_default();
        let bun = matches!(
            &svc.build,
            encore_parser::ir::BuildConfig::TypeScript(ts)
                if ts.runtime == encore_parser::ir::JsRuntime::Bun
        );
        if matches!(svc.build, encore_parser::ir::BuildConfig::TypeScript(_))
            && !bun
            && crate::daemon::js::starts_bun(&svc.run)
        {
            bun_locally.insert(svc.name.clone());
        }
        services.insert(
            svc.name.clone(),
            ServiceBuild {
                build: svc.build.clone(),
                hooks: svc.build_hooks.clone(),
                lang: svc.lang,
                root_dir,
                docker: svc.docker.clone(),
                ts_entry: None,
                bun,
                routes,
                hosts_gateway: svc.hosted_gateway().is_some(),
                named: named_by(&rendered.meta.data, &svc.name),
                workers: svc.workers.clone(),
                main: svc.has_main_process(),
                python_entry: match &svc.run {
                    encore_parser::ir::RunConfig::Python(p) => p.entry.clone(),
                    _ => None,
                },
                args: svc.args.clone(),
            },
        );
    }
    // Every database the app declares, wherever it is declared.
    let has_sql = out
        .metadata
        .resources
        .iter()
        .any(|r| matches!(r.resource, encore_parser::ir::Resource::SqlDatabase(_)));
    let mut gateways_with_code: Vec<String> = out
        .metadata
        .services
        .iter()
        .filter(|svc| svc.hosted_gateway().is_some())
        .map(|svc| svc.name.clone())
        .collect();
    gateways_with_code.sort();
    let frontends = out
        .metadata
        .frontends
        .iter()
        .map(|fe| {
            let build = frontends::FrontendBuild {
                build: fe.build.clone(),
                hooks: fe.build_hooks.clone(),
                lang: fe.lang,
                root_dir: app_root.join(&fe.root_dir),
                output: fe.output.clone(),
                exclude: fe.exclude.clone(),
                serving: fe.serving.clone(),
                gateways: fe.gateways.clone(),
            };
            (fe.name.clone(), build)
        })
        .collect();
    let hosted_frontends = out
        .metadata
        .services
        .iter()
        .filter(|svc| svc.frontend.is_some())
        .map(|svc| svc.name.clone())
        .collect();
    let meta = Arc::unwrap_or_clone(rendered.meta);
    Ok(ParsedApp {
        meta: meta.data,
        repo: meta.repo,
        diagnostics: rendered.diagnostics,
        footer: rendered.footer,
        error_count: rendered.error_count,
        services,
        has_sql,
        gateways_with_code,
        client_warnings,
        bun_locally,
        frontends,
        hosted_frontends,
        // Set by the caller, which has them from the session.
        configs: None,
        entries,
        domains: Arc::new(out.metadata.domains.clone()),
    })
}

/// Builds a service for `dist`: stages its release layout, which is the
/// artifact.
async fn build_dist(name: &str, spec: &ServiceBuild, cx: &TaskCx, tx: &BuildTx) -> Outcome {
    // The permit is released when this returns.
    let (cargo_built, _permit) = match take_turn(name, cx, tx).await {
        Ok(turn) => turn,
        Err(reason) => {
            tx.state(BuildStatus::Failed, Some(reason)).await;
            return Outcome::Failed;
        }
    };
    tx.state(BuildStatus::Building, None).await;
    let dest = cx.release.join(name);
    match stage(name, spec, &dest, false, cargo_built.as_deref(), cx, tx).await {
        Ok(_) => {
            tx.state(BuildStatus::Done, None).await;
            Outcome::Staged
        }
        Err(reason) => {
            tx.state(BuildStatus::Failed, Some(reason)).await;
            Outcome::Failed
        }
    }
}

/// Builds one image: every member service, then the image they share.
async fn build_image(job: ImageJob, cx: &TaskCx, root: &BuildTx) -> Outcome {
    let ImageJob {
        config,
        image,
        members,
        step,
        labels,
        bins,
    } = job;
    for (name, _) in &members {
        root.service(name).state(BuildStatus::Building, None).await;
    }

    // Default backend: `docker buildx` builds a single-service image
    // in-container, bypassing the host build strategy and staging entirely.
    if let Some((name, spec)) = buildx_service(&members, &step) {
        let _permit = Arc::clone(&cx.sem)
            .acquire_owned()
            .await
            .expect("semaphore is never closed");
        let tx = root.service(name);
        let dotenv = cx.dotenv.get(name).cloned().unwrap_or_default();
        // Its prebuild runs on the host before the container build, whose
        // context is the app: what it writes in the service's directory, such
        // as the assets a Go service embeds, is built into the image. There
        // is no release on the host for it to write to.
        let env = cx.env.with_dotenv(dotenv.clone());
        let hooks = service_hooks(name, spec, None, &env, &tx, &cx.cancel);
        if let Err(e) = hooks.run(hooks::Hook::Prebuild, &spec.hooks).await {
            let reason = format!("build failed: {e}");
            tx.errline(format!("error: {reason}")).await;
            tx.state(BuildStatus::Failed, Some(reason)).await;
            return Outcome::Failed;
        }
        let built = buildx::build(buildx::BuildParams {
            app_root: &cx.app_root,
            name,
            spec,
            image: &image,
            infra_config: config.as_ref().map(|cfg| cfg.text.as_str()),
            step: &step,
            platform: cx.platform.as_str(),
            integrations: &cx.integrations,
            bins: &bins,
            labels: &labels,
            app_has_sql: cx.app_has_sql,
            metrics: &cx.metrics,
            reqctx_fields: &cx.reqctx_fields,
            app_configs: &cx.app_configs,
            gateways_with_code: &cx.gateways_with_code,
            gateway_cors: &cx.gateway_cors,
            gateway_paths: &cx.gateway_paths,
            gateway_csrf: &cx.gateway_csrf,
            worker_subscriptions: &cx.worker_subscriptions,
            topics: &cx.topics,
            env: &cx.env,
            dotenv: &dotenv,
            tx: &tx,
            cancel: &cx.cancel,
        })
        .await;
        return match built {
            Ok(()) => {
                if let Some(config) = &config {
                    config.report(&image.name, &step, &cx.env, root).await;
                }
                root.image(image.name.clone()).await;
                tx.status("image ready").await;
                tx.state(BuildStatus::Done, None).await;
                Outcome::Delivered(metadata::buildx_image(
                    &image.name,
                    image_reference(&step),
                    image.members.clone(),
                ))
            }
            Err(e) => {
                let reason = format!("buildx build failed: {e}");
                tx.errline(format!("error: {reason}")).await;
                tx.state(BuildStatus::Failed, Some(reason)).await;
                Outcome::Failed
            }
        };
    }
    // Buildx was the default but can't build this image; note the daemonless
    // fallback so the choice is visible.
    if !step.native() {
        let why = if members.len() > 1 {
            format!(
                "image {:?} holds several services, which the buildx backend does not build yet",
                image.name
            )
        } else if members
            .iter()
            .any(|(_, spec)| spec.hooks.postbuild.is_some())
        {
            format!(
                "service {:?} has a build.after hook, which runs on a release built on this \
                 host, and the buildx backend builds none",
                members[0].0
            )
        } else {
            "buildx backend unavailable for this build".to_string()
        };
        root.status(format!("{why}; using daemonless assembly"))
            .await;
    }

    // Stage every member on the host, each under the shared concurrency limit.
    let mut staging = JoinSet::new();
    for (name, spec) in &members {
        let (name, spec, cx, tx) = (name.clone(), spec.clone(), cx.clone(), root.service(name));
        staging.spawn(async move {
            let dest = cx.release.join(&name);
            let (cargo_built, _permit) = match take_turn(&name, &cx, &tx).await {
                Ok(turn) => turn,
                Err(reason) => return (name, dest, Err(reason)),
            };
            let staged = stage(&name, &spec, &dest, true, cargo_built.as_deref(), &cx, &tx).await;
            (name, dest, staged)
        });
    }
    let mut staged: HashMap<String, (PathBuf, strategy::BuildOutput)> = HashMap::new();
    let mut failed = false;
    while let Some(done) = staging.join_next().await {
        match done {
            Ok((name, dest, Ok(output))) => {
                staged.insert(name, (dest, output));
            }
            Ok((name, _, Err(reason))) => {
                root.service(&name)
                    .state(BuildStatus::Failed, Some(reason))
                    .await;
                failed = true;
            }
            Err(e) => {
                root.errline(format!("==> a build task failed: {e}")).await;
                failed = true;
            }
        }
    }
    if failed {
        // Nothing of the image ships: the members that did build go unpackaged.
        let reason = format!(
            "not packaged: another service in image {:?} failed to build",
            image.name
        );
        for name in staged.keys() {
            root.service(name)
                .state(BuildStatus::Failed, Some(reason.clone()))
                .await;
        }
        return Outcome::Failed;
    }

    // Packaging: assemble the image from the staged layouts.
    for (name, _) in &members {
        root.service(name).state(BuildStatus::Packaging, None).await;
    }
    let inputs: Vec<packaging::Member<'_>> = members
        .iter()
        .map(|(name, spec)| {
            let (dest, output) = &staged[name];
            packaging::Member {
                name,
                spec,
                dest,
                output,
            }
        })
        .collect();
    let packaged = packaging::image_spec(
        packaging::ImageInputs {
            infra_config: config.as_ref().map(|cfg| cfg.text.as_str()),
            image: &image,
            platform: cx.platform.as_str(),
            bins: &bins,
            labels,
            app_has_sql: cx.app_has_sql,
            metrics: &cx.metrics,
            reqctx_fields: &cx.reqctx_fields,
            app_configs: &cx.app_configs,
            gateways_with_code: &cx.gateways_with_code,
            gateway_cors: &cx.gateway_cors,
            gateway_paths: &cx.gateway_paths,
            gateway_csrf: &cx.gateway_csrf,
            worker_subscriptions: &cx.worker_subscriptions,
            topics: &cx.topics,
        },
        &inputs,
    )
    .map_err(|e| e.to_string());
    let tx = match members.as_slice() {
        [(name, _)] => root.service(name),
        _ => root.clone(),
    };
    let delivered = match packaged {
        Ok(packaged) => deliver(&packaged.spec, &step, &cx.env, &tx)
            .await
            .map(|built| {
                metadata::assembled_image(
                    &image.name,
                    image_reference(&step),
                    image.members.clone(),
                    &packaged,
                    &built,
                )
            })
            .map_err(|e| format!("packaging failed: {e}")),
        Err(reason) => Err(reason),
    };
    match delivered {
        Ok(delivered) => {
            if let Some(config) = &config {
                config.report(&image.name, &step, &cx.env, root).await;
            }
            root.image(image.name.clone()).await;
            tx.status(format!("image {:?} ready", image.name)).await;
            for (name, _) in &members {
                root.service(name).state(BuildStatus::Done, None).await;
            }
            Outcome::Delivered(delivered)
        }
        Err(reason) => {
            tx.errline(format!("error: {reason}")).await;
            for (name, _) in &members {
                root.service(name)
                    .state(BuildStatus::Failed, Some(reason.clone()))
                    .await;
            }
            Outcome::Failed
        }
    }
}

/// Service `name`'s turn to stage under the concurrency limit: the permit,
/// with the executables the `cargo build` of its workspace built for it when
/// it is built by one (see [`cargo_workspace`]); `Err` why that build failed,
/// said on `tx`. It waits for that build before taking the permit, as the
/// build takes one of its own, which members waiting with every permit held
/// would keep it from getting.
async fn take_turn(
    name: &str,
    cx: &TaskCx,
    tx: &BuildTx,
) -> Result<(Option<Vec<PathBuf>>, OwnedSemaphorePermit), String> {
    let cargo_built = match cx.cargo_groups.get(name) {
        None => None,
        Some(group) => match group.built(name, cx).await {
            Ok(executables) => Some(executables),
            Err(reason) => {
                tx.errline(format!("error: {reason}")).await;
                return Err(reason);
            }
        },
    };
    let permit = Arc::clone(&cx.sem)
        .acquire_owned()
        .await
        .expect("semaphore is never closed");
    Ok((cargo_built, permit))
}

/// Stages one service's release layout into `dest` with its build strategy,
/// starting from an empty directory so stale artifacts never linger. For an
/// image, `shared_runtimes`, the SDK runtimes are left to the image.
///
/// A Rust service its workspace's `cargo build` built, `cargo_built`, has
/// had its directory emptied and its `build.before` run by that build.
async fn stage(
    name: &str,
    spec: &ServiceBuild,
    dest: &Path,
    shared_runtimes: bool,
    cargo_built: Option<&[PathBuf]>,
    cx: &TaskCx,
    tx: &BuildTx,
) -> Result<strategy::BuildOutput, String> {
    let env = cx
        .env
        .with_dotenv(cx.dotenv.get(name).cloned().unwrap_or_default());
    // The cargo build that built it prepared it.
    if cargo_built.is_none()
        && let Err(reason) = prepare(name, spec, dest, &env, cx, tx).await
    {
        tx.errline(format!("error: {reason}")).await;
        return Err(reason);
    }
    let python = match spec.lang {
        encore_parser::ir::ServiceLang::Python => packaging::image_python(spec),
        _ => None,
    };
    let bcx = strategy::BuildCtx {
        name,
        app_root: &cx.app_root,
        root_dir: &spec.root_dir,
        dest,
        platform: cx.platform.as_str(),
        integrations: &cx.integrations,
        ts_entry: spec.ts_entry.as_deref(),
        bun: spec.bun,
        lang: spec.lang,
        gateway: spec.hosts_gateway,
        workers: &spec.workers,
        main: spec.main,
        python_entry: spec.python_entry.as_deref(),
        python: python.as_deref(),
        shared_runtimes,
        cargo_built,
        env: &env,
        tx,
        cancel: &cx.cancel,
    };
    // Its postbuild hook runs once the release is complete (ADR 0011).
    let hooks = service_hooks(name, spec, Some(dest), &env, tx, &cx.cancel);
    let built = async {
        let mut output = strategy::build_strategy(&spec.build).build(&bcx).await?;
        // The native modules Encore's npm packages load go into a TypeScript
        // service's release whichever strategy built it.
        strategy::stage_ts_native_modules(&bcx, &mut output).await?;
        hooks.run(hooks::Hook::Postbuild, &spec.hooks).await?;
        if matches!(spec.build, encore_parser::ir::BuildConfig::Script(_))
            && !strategy::holds_a_file(dest)
        {
            return Err(strategy::BuildError::EmptyOutput {
                dir: dest.to_owned(),
            });
        }
        Ok::<_, strategy::BuildError>(output)
    }
    .await;
    match built {
        Ok(output) => Ok(output),
        Err(e) => {
            let reason = format!("build failed: {e}");
            tx.errline(format!("error: {reason}")).await;
            Err(reason)
        }
    }
}

/// Empties service `name`'s staging directory `dest` and runs its
/// `build.before` there (ADR 0011); `Err` why either failed.
async fn prepare(
    name: &str,
    spec: &ServiceBuild,
    dest: &Path,
    env: &BuildEnv,
    cx: &TaskCx,
    tx: &BuildTx,
) -> Result<(), String> {
    reset_dir(dest)
        .await
        .map_err(|e| format!("failed to prepare output directory {}: {e}", dest.display()))?;
    service_hooks(name, spec, Some(dest), env, tx, &cx.cancel)
        .run(hooks::Hook::Prebuild, &spec.hooks)
        .await
        .map_err(|e| format!("build failed: {e}"))
}

/// Where and how service `name`'s build hooks run: in its root, in its build's
/// environment `env`, with what Encore sets for its build commands — its name,
/// and the directory its release is staged in when there is one (`dest`).
fn service_hooks<'a>(
    name: &str,
    spec: &'a ServiceBuild,
    dest: Option<&Path>,
    env: &'a BuildEnv,
    tx: &'a BuildTx,
    cancel: &'a CancellationToken,
) -> hooks::HookCx<'a> {
    let mut encore_env = vec![(SERVICE_ENV, name.to_string())];
    if let Some(dest) = dest {
        encore_env.push((OUTPUT_DIR_ENV, dest.to_string_lossy().into_owned()));
    }
    hooks::HookCx {
        unit: format!("service {name:?}"),
        dir: &spec.root_dir,
        env,
        encore_env,
        tx,
        cancel,
    }
}

/// Delivers an assembled image per `step`: to an OCI layout, the local
/// daemon, or a registry.
async fn deliver(
    image_spec: &encore_docker_build::ImageSpec,
    step: &PackageStep,
    env: &BuildEnv,
    tx: &BuildTx,
) -> Result<encore_docker_build::Built, encore_docker_build::ImageError> {
    // A loopback registry in the tag (e.g. localhost:5000) is reached over plain
    // HTTP, like Docker treats it.
    let plain_http = match step {
        PackageStep::Oci { tag, .. } => tag
            .as_deref()
            .map(plain_http_registries)
            .unwrap_or_default(),
        PackageStep::Docker { tag, .. } => plain_http_registries(tag),
    };
    let registry_proxy = match env.var(REGISTRY_PROXY_ENV).filter(|url| !url.is_empty()) {
        Some(url) => Some(encore_docker_build::RegistryProxy::parse(
            &url.to_string_lossy(),
        )?),
        None => None,
    };
    let builder = encore_docker_build::ImageBuilder::new(
        image_spec.platform.clone(),
        plain_http,
        registry_proxy,
    );
    match step {
        PackageStep::Oci { out_dir, tag, .. } => {
            tx.status(format!("writing OCI image -> {}", out_dir.display()))
                .await;
            builder
                .write_oci_layout(image_spec, out_dir, tag.as_deref())
                .await
        }
        PackageStep::Docker {
            tag, push: false, ..
        } => {
            tx.status(format!("loading image {tag} into Docker")).await;
            builder.docker_load(image_spec, tag, env.as_map()).await
        }
        PackageStep::Docker {
            tag, push: true, ..
        } => {
            tx.status(format!("pushing image {tag}")).await;
            builder.push(image_spec, tag).await
        }
    }
}

/// Resolves each image's packaging step for an image output, expanding the
/// `{name}` tag template and erroring if two images yield the same tag.
fn resolve_package_steps(
    target: &OutputTarget,
    app_root: &Path,
    images: &[images::Image],
) -> Result<HashMap<String, PackageStep>, String> {
    let mut steps = HashMap::new();
    match target {
        OutputTarget::Dist { .. } => {}
        OutputTarget::Oci {
            output_dir,
            tag,
            native,
        } => {
            let out_base = output_dir
                .clone()
                .unwrap_or_else(|| app_root.join("dist").join("images"));
            let mut seen: HashMap<String, String> = HashMap::new();
            for image in images {
                let name = &image.name;
                let expanded = tag.as_ref().map(|t| expand_tag(t, name));
                if let Some(t) = &expanded {
                    check_tag_collision(&mut seen, t, name)?;
                }
                steps.insert(
                    name.clone(),
                    PackageStep::Oci {
                        out_dir: out_base.join(name),
                        tag: expanded,
                        native: *native,
                    },
                );
            }
        }
        OutputTarget::Docker {
            tag, push, native, ..
        } => {
            let mut seen: HashMap<String, String> = HashMap::new();
            for image in images {
                let name = &image.name;
                let expanded = expand_tag(tag, name);
                check_tag_collision(&mut seen, &expanded, name)?;
                steps.insert(
                    name.clone(),
                    PackageStep::Docker {
                        tag: expanded,
                        push: *push,
                        native: *native,
                    },
                );
            }
        }
    }
    Ok(steps)
}

/// Expands the `{name}` placeholder in a tag template.
fn expand_tag(template: &str, name: &str) -> String {
    template.replace("{name}", name)
}

/// The registry in `tag` if it is a loopback host (`localhost`/`127.0.0.1`/`::1`),
/// which is reached over plain HTTP; otherwise empty. Uses Docker's heuristic:
/// the first path segment is a registry when it contains a `.` or `:` or is
/// `localhost`.
fn plain_http_registries(tag: &str) -> Vec<String> {
    let first = tag.split('/').next().unwrap_or("");
    let is_registry = first.contains('.') || first.contains(':') || first == "localhost";
    if !is_registry {
        return Vec::new();
    }
    let host = first.split(':').next().unwrap_or(first);
    if matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") {
        vec![first.to_string()]
    } else {
        Vec::new()
    }
}

/// Records `tag` for `name`, erroring if another image already claimed it.
fn check_tag_collision(
    seen: &mut HashMap<String, String>,
    tag: &str,
    name: &str,
) -> Result<(), String> {
    if let Some(prev) = seen.insert(tag.to_string(), name.to_string()) {
        return Err(format!(
            "error: images {prev:?} and {name:?} produce the same image tag {tag:?}; \
             include {{name}} in the tag"
        ));
    }
    Ok(())
}

/// Removes `dir` if it exists, then creates it (and any parents) fresh.
async fn reset_dir(dir: &Path) -> std::io::Result<()> {
    if tokio::fs::try_exists(dir).await.unwrap_or(false) {
        tokio::fs::remove_dir_all(dir).await?;
    }
    tokio::fs::create_dir_all(dir).await
}

/// Reads `reader` line by line and relays each line to the client (on stdout or
/// stderr per `is_stderr`), tagged with `tx`'s service. Stops early if the client
/// disconnects.
pub(super) async fn pump(reader: impl AsyncRead + Unpin, tx: BuildTx, is_stderr: bool) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let text = format!("{line}\n").into_bytes();
        let ok = if is_stderr {
            tx.out(Vec::new(), text).await
        } else {
            tx.out(text, Vec::new()).await
        };
        if !ok {
            break;
        }
    }
}

/// The final message on a build stream: the overall exit code.
pub(super) fn exit_msg(code: i32) -> BuildMessage {
    stamped(build_message::Msg::Exit(BuildExit { code }))
}

/// Wraps a oneof payload in a [`BuildMessage`] envelope stamped with the current
/// wall-clock time, so every message the client receives carries the moment it
/// was emitted (the CLI formats it for display).
fn stamped(msg: build_message::Msg) -> BuildMessage {
    BuildMessage {
        msg: Some(msg),
        ts: Some(now_timestamp()),
    }
}

/// The current wall-clock time as a protobuf [`Timestamp`](prost_types::Timestamp)
/// — the stamp every [`BuildMessage`] carries so the CLI can prefix its logs with
/// a timestamp.
fn now_timestamp() -> prost_types::Timestamp {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    prost_types::Timestamp {
        seconds: now.as_secs() as i64,
        nanos: now.subsec_nanos() as i32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message as _;
    use std::collections::HashMap;
    use tokio_stream::StreamExt;

    /// Collects a build stream into (combined output, exit code). Folds both the
    /// tagged output and any rendered diagnostics into one string — everything the
    /// user would see — and ignores the structured lifecycle states.
    async fn drain(mut stream: BuildStream) -> (String, Option<i32>) {
        let mut output = String::new();
        let mut code = None;
        while let Some(item) = stream.next().await {
            match item.expect("stream item ok").msg {
                Some(build_message::Msg::Output(out)) => {
                    output.push_str(&String::from_utf8_lossy(&out.stdout));
                    output.push_str(&String::from_utf8_lossy(&out.stderr));
                }
                Some(build_message::Msg::Diagnostic(d)) => {
                    output.push_str(&d.rendered);
                }
                Some(build_message::Msg::Exit(exit)) => code = Some(exit.code),
                Some(
                    build_message::Msg::Started(_)
                    | build_message::Msg::ServiceState(_)
                    | build_message::Msg::Image(_),
                ) => {}
                None => {}
            }
        }
        (output, code)
    }

    /// As [`drain`], with what each unit's state said of it appended to the
    /// output, a line each: why one failed.
    async fn drain_with_reasons(mut stream: BuildStream) -> (String, Option<i32>) {
        let mut output = String::new();
        let mut code = None;
        while let Some(item) = stream.next().await {
            match item.expect("stream item ok").msg {
                Some(build_message::Msg::Output(out)) => {
                    output.push_str(&String::from_utf8_lossy(&out.stdout));
                    output.push_str(&String::from_utf8_lossy(&out.stderr));
                }
                Some(build_message::Msg::ServiceState(state)) => {
                    if let Some(detail) = state.detail {
                        output.push_str(&format!("{detail}\n"));
                    }
                }
                Some(build_message::Msg::Exit(exit)) => code = Some(exit.code),
                _ => {}
            }
        }
        (output, code)
    }

    fn expr(s: &str) -> svcset::Expr {
        svcset::parse(s, &HashMap::new()).unwrap()
    }

    #[test]
    fn buildx_builds_an_image_of_one_service_it_can_build_unless_native() {
        let service = |name: &str, build: encore_parser::ir::BuildConfig| {
            let spec = ServiceBuild {
                hooks: Default::default(),
                build,
                lang: encore_parser::ir::ServiceLang::Go,
                root_dir: PathBuf::from("/app"),
                docker: None,
                ts_entry: None,
                bun: false,
                routes: Vec::new(),
                hosts_gateway: false,
                named: Default::default(),
                workers: Vec::new(),
                main: true,
                python_entry: None,
                args: Vec::new(),
            };
            (name.to_string(), spec)
        };
        let go = || {
            encore_parser::ir::BuildConfig::Go(encore_parser::ir::GoBuild {
                package: ".".into(),
            })
        };
        let step = |native| PackageStep::Oci {
            out_dir: PathBuf::from("/out"),
            tag: None,
            native,
        };

        let one = [service("users", go())];
        assert_eq!(
            buildx_service(&one, &step(false)).map(|(name, _)| name),
            Some("users")
        );
        assert!(buildx_service(&one, &step(true)).is_none());
        let two = [service("users", go()), service("billing", go())];
        assert!(buildx_service(&two, &step(false)).is_none());
        let script = [service(
            "web",
            encore_parser::ir::BuildConfig::Script(Default::default()),
        )];
        assert!(buildx_service(&script, &step(false)).is_none());

        // A prebuild runs on the host before the container build; a
        // postbuild needs the host's release, which buildx makes none of.
        let hook = || {
            Some(encore_parser::ir::BuildHook {
                command: "true".into(),
                env: Default::default(),
            })
        };
        let mut prebuilt = service("users", go());
        prebuilt.1.hooks.prebuild = hook();
        assert!(buildx_service(&[prebuilt], &step(false)).is_some());
        let mut postbuilt = service("users", go());
        postbuilt.1.hooks.postbuild = hook();
        assert!(buildx_service(&[postbuilt], &step(false)).is_none());
    }

    #[test]
    fn tag_template_expands_name_placeholder() {
        assert_eq!(expand_tag("reg/{name}:v1", "users"), "reg/users:v1");
        assert_eq!(expand_tag("reg/app:v1", "users"), "reg/app:v1");
    }

    #[test]
    fn plain_http_only_for_loopback_registries() {
        assert_eq!(
            plain_http_registries("localhost:5001/x:t"),
            vec!["localhost:5001"]
        );
        assert_eq!(
            plain_http_registries("127.0.0.1:5000/x"),
            vec!["127.0.0.1:5000"]
        );
        // A real registry (has a dot) → HTTPS, not plain HTTP.
        assert!(plain_http_registries("gcr.io/foo/bar:t").is_empty());
        assert!(plain_http_registries("registry.example.com/x").is_empty());
        // A bare image name has no registry segment at all.
        assert!(plain_http_registries("myimage:latest").is_empty());
    }

    /// Writes an app with one service whose `build` command writes an artifact to
    /// `$ENCORE_OUTPUT_DIR`, builds it, and asserts the artifact lands in
    /// `dist/release/<svc>/`.
    #[tokio::test]
    async fn builds_a_service_and_collects_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users");
        std::fs::create_dir(&users).unwrap();
        // A source file so the service is discovered as a real service. No
        // `migrations` field, so the database needs no on-disk migrations dir.
        std::fs::write(
            users.join("svc.ts"),
            "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
             export const db = new Database(\"users\", {});\n",
        )
        .unwrap();
        std::fs::write(
            users.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "build": { "cmd": ["sh", "-c", "echo built > \"$ENCORE_OUTPUT_DIR/artifact\""] } }"#,
        )
        .unwrap();

        let stream = start(
            StartParams {
                workspaces: Registry::for_tests(),
                app_root: dir.path().to_path_buf(),
                service_set: expr("all()"),
                target: OutputTarget::Dist { output_dir: None },
                platform: default_platform(),
                build_config: String::new(),
                group_by_base_image: false,
                metadata_out: None,
                frontends: FrontendsParams::default(),
                build_env: None,
                gateway_urls: GatewayUrls::default(),
                integrations: BTreeSet::new(),
                concurrency: 1,
                color: false,
                env: BuildEnv::default(),
            },
            CancellationToken::new(),
        );
        let (output, code) = drain(stream).await;

        assert_eq!(code, Some(0), "output was:\n{output}");
        assert!(
            output.contains("built 1 service(s)"),
            "missing success summary:\n{output}"
        );
        let artifact = dir.path().join("dist/release/users/artifact");
        assert!(artifact.exists(), "artifact not collected:\n{output}");
    }

    #[tokio::test]
    async fn a_package_script_must_populate_the_release() {
        let dir = tempfile::tempdir().unwrap();
        let service = dir.path().join("users");
        std::fs::create_dir(&service).unwrap();
        std::fs::write(service.join("index.ts"), "export const hello = 1;").unwrap();
        std::fs::write(service.join("encore.service.json"),
            r#"{"name":"users","lang":"typescript","build":{"script":"build","install":false},"start":["node","index.js"]}"#).unwrap();
        std::fs::write(service.join("package.json"),
            r#"{"name":"users","scripts":{"build":"node -e \"require('fs').writeFileSync('index.js','1')\""}}"#).unwrap();
        let params = params(
            dir.path(),
            OutputTarget::Dist { output_dir: None },
            FrontendsParams::default(),
        );
        let (output, code) = drain(start(params, CancellationToken::new())).await;
        assert_eq!(code, Some(1), "{output}");
        assert!(
            output.contains("the build command wrote nothing"),
            "{output}"
        );
    }

    fn frontend_only_app() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir(&web).unwrap();
        std::fs::write(
            web.join("encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript",
                "build": { "output": "out",
                           "cmd": ["sh", "-c", "mkdir -p out/assets && echo '<h1>hi</h1>' > out/index.html && echo \"${ENCORE_ROOT:-unset}\" > out/assets/root.txt"] } }"#,
        )
        .unwrap();
        dir
    }

    /// An app with a service and two static frontends, one built by a
    /// custom command writing into `out`.
    fn app_with_frontends() -> tempfile::TempDir {
        let dir = frontend_only_app();
        let users = dir.path().join("users");
        std::fs::create_dir(&users).unwrap();
        std::fs::write(users.join("svc.ts"), "export const hello = 1;\n").unwrap();
        std::fs::write(
            users.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "build": { "cmd": ["sh", "-c", "echo built > \"$ENCORE_OUTPUT_DIR/artifact\""] } }"#,
        )
        .unwrap();
        // Files as they are: nothing to run.
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(docs.join("dist")).unwrap();
        std::fs::write(docs.join("dist/index.html"), "docs").unwrap();
        std::fs::write(
            docs.join("encore.frontend.json"),
            r#"{ "name": "docs", "lang": "typescript", "build": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        dir
    }

    fn params(app_root: &Path, target: OutputTarget, frontends: FrontendsParams) -> StartParams {
        StartParams {
            workspaces: Registry::for_tests(),
            app_root: app_root.to_path_buf(),
            service_set: expr("all()"),
            target,
            platform: default_platform(),
            build_config: String::new(),
            group_by_base_image: false,
            metadata_out: None,
            frontends,
            build_env: None,
            gateway_urls: GatewayUrls::default(),
            integrations: BTreeSet::new(),
            concurrency: 2,
            color: false,
            env: BuildEnv::default(),
        }
    }

    fn oci() -> OutputTarget {
        OutputTarget::Oci {
            output_dir: None,
            tag: None,
            native: true,
        }
    }

    async fn build_error(build: StartParams) -> String {
        let (output, code) = drain(start(build, CancellationToken::new())).await;
        assert_eq!(code, Some(1), "{output}");
        output
            .lines()
            .find(|line| line.starts_with("error: "))
            .unwrap_or_else(|| panic!("missing error line: {output}"))
            .to_string()
    }

    #[tokio::test]
    async fn empty_app_explains_how_to_declare_services_and_static_frontends() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), "{}").unwrap();
        let mut build = params(dir.path(), oci(), FrontendsParams::default());
        build.frontends.out = Some(dir.path().join("fe"));
        let error = build_error(build).await;
        assert!(error.contains("no services or static frontends"), "{error}");
        assert!(error.contains("encore.frontend.json"), "{error}");
        assert!(error.contains("encore.service.json"), "{error}");
        assert!(!error.contains("--frontends-out"), "{error}");
    }

    #[tokio::test]
    async fn frontend_only_app_explains_how_to_enable_output_for_each_target() {
        let dir = frontend_only_app();
        let docker = OutputTarget::Docker {
            infra_config: None,
            tag: "example".into(),
            push: false,
            native: true,
        };
        let dist = OutputTarget::Dist { output_dir: None };
        for (target, hint) in [
            (oci(), "--frontends-out <DIR>"),
            (docker, "encore build dist"),
            (dist, "--no-frontends"),
        ] {
            let mut build = params(dir.path(), target, FrontendsParams::default());
            build.frontends.none = matches!(build.target, OutputTarget::Dist { .. });
            let error = build_error(build).await;
            assert!(error.contains("only static frontends"), "{error}");
            assert!(error.contains(hint), "{error}");
            assert!(!error.contains("encore.service.json"), "{error}");
        }
    }

    #[tokio::test]
    async fn empty_service_selection_counts_a_hosted_frontend_as_a_service() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("encore.service.json"),
            r#"{ "name": "web", "lang": "typescript", "frontend": {} }"#,
        )
        .unwrap();
        let mut build = params(dir.path(), oci(), FrontendsParams::default());
        build.service_set = expr("lang(go)");
        let error = build_error(build).await;
        assert!(error.contains("--services"), "{error}");
        assert!(!error.contains("--frontends-out"), "{error}");
    }

    #[tokio::test]
    async fn oci_builds_a_static_frontend_without_any_images() {
        let dir = frontend_only_app();
        std::fs::write(dir.path().join("encore.app.json"), "{}").unwrap();
        let out = dir.path().join("fe");
        let meta = dir.path().join("meta");
        let mut build = params(dir.path(), oci(), FrontendsParams::default());
        build.frontends.out = Some(out.clone());
        build.metadata_out = Some(meta.clone());
        let (output, code) = drain(start(build, CancellationToken::new())).await;
        assert_eq!(code, Some(0), "{output}");
        let info = encore_lib::buildpb::BuildInfo::decode(
            std::fs::read(meta.join("build_info")).unwrap().as_slice(),
        )
        .unwrap();
        assert!(info.services.is_empty());
        assert!(info.images.is_empty());
        assert_eq!(info.frontends.len(), 1);
        let web = &info.frontends[0];
        assert_eq!(web.name, "web");
        assert_eq!(web.path, out.join("web").to_string_lossy());
        assert!(out.join("web/index.html").is_file());
        assert!(Path::new(&web.serving).is_file());
    }

    /// `dist` builds the static frontends beside its release, each into a
    /// directory of its own with what its build wrote and nothing Encore
    /// set in its environment, and records them for a deployer.
    #[tokio::test]
    async fn dist_builds_the_static_frontends_beside_the_release() {
        let dir = app_with_frontends();
        let stale = dir.path().join("dist/frontends/web/stale.js");
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, "old").unwrap();
        let meta = dir.path().join("meta");
        let mut params = params(
            dir.path(),
            OutputTarget::Dist { output_dir: None },
            FrontendsParams::default(),
        );
        params.metadata_out = Some(meta.clone());
        // As a client's: with what Encore sets for the app's commands.
        params.env = BuildEnv::new(crate::daemon::app_environment(dir.path(), &[]));
        let (output, code) = drain(start(params, CancellationToken::new())).await;
        assert_eq!(code, Some(0), "output was:\n{output}");
        assert!(output.contains("built 2 frontend(s)"), "{output}");

        let web = dir.path().join("dist").join("frontends").join("web");
        assert_eq!(
            std::fs::read_to_string(web.join("index.html")).unwrap(),
            "<h1>hi</h1>\n"
        );
        assert_eq!(
            std::fs::read_to_string(web.join("assets/root.txt")).unwrap(),
            "unset\n"
        );
        assert!(!stale.exists(), "what an earlier build left is removed");
        let docs = dir.path().join("dist/frontends/docs");
        assert_eq!(
            std::fs::read_to_string(docs.join("index.html")).unwrap(),
            "docs"
        );
        assert!(dir.path().join("dist/release/users/artifact").exists());

        let info = encore_lib::buildpb::BuildInfo::decode(
            std::fs::read(meta.join("build_info")).unwrap().as_slice(),
        )
        .unwrap();
        let names: Vec<&str> = info.frontends.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["docs", "web"]);
        assert_eq!(info.frontends[1].path, web.to_string_lossy());
        assert_eq!(
            info.frontends[1].digest,
            frontends::deliver(&dir.path().join("web/out"), &dir.path().join("again"), &[])
                .unwrap()
                .digest
        );
    }

    /// `--frontends` builds the frontends it names, `--no-frontends` none,
    /// and an image output only those it is told where to write.
    #[tokio::test]
    async fn frontends_are_built_as_selected() {
        let dir = app_with_frontends();
        let out = dir.path().join("fe");
        let selected = |names: &[&str]| FrontendsParams {
            out: Some(out.clone()),
            names: names.iter().map(|s| s.to_string()).collect(),
            none: false,
        };
        let dist = || OutputTarget::Dist { output_dir: None };

        let built = params(dir.path(), dist(), selected(&["docs"]));
        let (output, code) = drain(start(built, CancellationToken::new())).await;
        assert_eq!(code, Some(0), "output was:\n{output}");
        assert!(out.join("docs/index.html").exists());
        assert!(!out.join("web").exists());
        assert!(!dir.path().join("dist/frontends").exists());

        let unknown = params(dir.path(), dist(), selected(&["site"]));
        let (output, code) = drain(start(unknown, CancellationToken::new())).await;
        assert_eq!(code, Some(1));
        assert!(
            output.contains("no static frontend \"site\"; its static frontends are: docs, web"),
            "{output}"
        );

        let none = FrontendsParams {
            none: true,
            ..Default::default()
        };
        let (output, code) = drain(start(
            params(dir.path(), dist(), none),
            CancellationToken::new(),
        ))
        .await;
        assert_eq!(code, Some(0), "output was:\n{output}");
        assert!(!dir.path().join("dist/frontends").exists());
    }

    /// A frontend whose build fails fails the build, with what it said.
    #[tokio::test]
    async fn a_failing_frontend_fails_the_build() {
        let dir = app_with_frontends();
        std::fs::write(
            dir.path().join("web/encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript",
                "build": { "cmd": ["sh", "-c", "echo vite exploded >&2; exit 2"] } }"#,
        )
        .unwrap();
        let (output, code) = drain(start(
            params(
                dir.path(),
                OutputTarget::Dist { output_dir: None },
                FrontendsParams::default(),
            ),
            CancellationToken::new(),
        ))
        .await;
        assert_eq!(code, Some(1));
        assert!(output.contains("vite exploded"), "{output}");
        assert!(output.contains("build failed"), "{output}");
    }

    /// What a frontend's build wrote is delivered but for its dotfiles and
    /// what its `build.exclude` leaves out, and its serving rules are written
    /// beside its files and recorded for a deployer. One that leaves nothing,
    /// or leaves out its `not_found` file, fails the build.
    #[tokio::test]
    async fn a_frontend_delivers_what_it_does_not_exclude_with_its_serving_rules() {
        let dir = app_with_frontends();
        let config = |exclude: &str| {
            format!(
                r#"{{ "name": "web", "lang": "typescript", "not_found": "404.html",
                    "trailing_slash": "never",
                    "build": {{ "output": "out", "exclude": [{exclude}],
                               "cmd": ["sh", "-c", "mkdir -p out/assets out/.well-known && echo hi > out/index.html && echo gone > out/404.html && echo map > out/assets/app.js.map && echo keep > out/keep.map && echo secret > out/.env && echo me > out/.well-known/security.txt"] }} }}"#
            )
        };
        let decl = dir.path().join("web/encore.frontend.json");
        std::fs::write(&decl, config(r#""/**/*.map", "!/keep.map""#)).unwrap();
        let meta = dir.path().join("meta");
        let dist = || {
            let mut params = params(
                dir.path(),
                OutputTarget::Dist { output_dir: None },
                FrontendsParams::default(),
            );
            params.metadata_out = Some(meta.clone());
            params
        };
        let (output, code) = drain_with_reasons(start(dist(), CancellationToken::new())).await;
        assert_eq!(code, Some(0), "output was:\n{output}");
        assert!(output.contains("excluded 2 file(s) (1 KB)"), "{output}");
        let frontends = dir.path().join("dist/frontends");
        let web = frontends.join("web");
        for kept in [
            "index.html",
            "404.html",
            "keep.map",
            ".well-known/security.txt",
        ] {
            assert!(web.join(kept).exists(), "{kept}");
        }
        for left in [".env", "assets/app.js.map", "assets"] {
            assert!(!web.join(left).exists(), "{left}");
        }

        let serving = frontends.join("web.serving.json");
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&serving).unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "gateways": [],
                "not_found": { "file": "404.html", "status": 404 },
                "trailing_slash": "never",
            })
        );
        let info = encore_lib::buildpb::BuildInfo::decode(
            std::fs::read(meta.join("build_info")).unwrap().as_slice(),
        )
        .unwrap();
        let recorded = info.frontends.iter().find(|f| f.name == "web").unwrap();
        assert_eq!(recorded.serving, serving.to_string_lossy());
        // A frontend with no serving rules of its own has the defaults.
        let docs = info.frontends.iter().find(|f| f.name == "docs").unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&docs.serving).unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "gateways": [], "trailing_slash": "auto" })
        );

        std::fs::write(&decl, config(r#""/**""#)).unwrap();
        let (output, code) = drain_with_reasons(start(dist(), CancellationToken::new())).await;
        assert_eq!(code, Some(1), "output was:\n{output}");
        assert!(
            output.contains("no files remain to deliver from the 6 file(s) written"),
            "{output}"
        );
        assert!(!serving.exists(), "a failed build leaves no serving rules");

        std::fs::write(&decl, config(r#""/404.html""#)).unwrap();
        // Printed, not only its state's reason, which the plain UI skips.
        let (output, code) = drain(start(dist(), CancellationToken::new())).await;
        assert_eq!(code, Some(1), "output was:\n{output}");
        assert!(
            output.contains(
                "error: \"not_found\" file \"404.html\" was not found in the build output"
            ),
            "{output}"
        );
    }

    /// A deployer's `--build-env` file goes over the `.env` files, its own
    /// values for a service or frontend over its `[all]` ones, under the
    /// client's environment; a frontend gets it but nothing of the `.env`
    /// files, and what names nothing the app has, or what Encore sets
    /// itself, is said and ignored.
    #[tokio::test]
    async fn a_build_env_file_goes_over_the_dotenv_files() {
        let dir = tempfile::tempdir().unwrap();
        let print = |out: &str| {
            format!(
                "for v in ROOT OWN STAR MINE WEB CLIENT PORT; do \
                 eval \"echo $v=\\${{$v-unset}}\"; done > {out}"
            )
        };
        // The app root's `.env` is read beside its `encore.app.json`.
        std::fs::write(dir.path().join("encore.app.json"), "{}").unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "ROOT=root\nOWN=root\nSTAR=root\nMINE=root\n",
        )
        .unwrap();
        let users = dir.path().join("users");
        std::fs::create_dir(&users).unwrap();
        std::fs::write(users.join("svc.ts"), "export const hello = 1;\n").unwrap();
        std::fs::write(users.join(".env"), "OWN=own\nSTAR=own\nMINE=own\n").unwrap();
        std::fs::write(
            users.join("encore.service.json"),
            serde_json::json!({
                "name": "users", "lang": "typescript",
                "build": { "cmd": ["sh", "-c", print("\"$ENCORE_OUTPUT_DIR/env\"")] }
            })
            .to_string(),
        )
        .unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir(&web).unwrap();
        std::fs::write(
            web.join("encore.frontend.json"),
            serde_json::json!({
                "name": "web", "lang": "typescript",
                "build": { "output": "out",
                           "cmd": ["sh", "-c", format!("mkdir -p out && {}", print("out/env"))] }
            })
            .to_string(),
        )
        .unwrap();
        let file = dir.path().join("build-env.toml");
        std::fs::write(
            &file,
            r#"
            [all]
            STAR = "star"
            MINE = "star"
            CLIENT = "star"
            PORT = "1234"

            [users]
            MINE = "mine"

            [web]
            WEB = "web"

            [gone]
            WEB = "web"
            "#,
        )
        .unwrap();

        let dist = || {
            params(
                dir.path(),
                OutputTarget::Dist { output_dir: None },
                FrontendsParams::default(),
            )
        };
        let mut built = dist();
        built.build_env = Some(file.clone());
        // The client's environment, with none of the names but its own.
        let names = ["ROOT", "OWN", "STAR", "MINE", "WEB", "CLIENT", "PORT"];
        let environ: Vec<String> = std::env::vars()
            .filter(|(k, _)| !names.contains(&k.as_str()))
            .map(|(k, v)| format!("{k}={v}"))
            .chain(["CLIENT=client".to_string()])
            .collect();
        built.env = BuildEnv::new(crate::daemon::app_environment(dir.path(), &environ));
        let (output, code) = drain(start(built, CancellationToken::new())).await;
        assert_eq!(code, Some(0), "output was:\n{output}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("dist/release/users/env")).unwrap(),
            "ROOT=root\nOWN=own\nSTAR=star\nMINE=mine\nWEB=unset\nCLIENT=client\nPORT=unset\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("dist/frontends/web/env")).unwrap(),
            "ROOT=unset\nOWN=unset\nSTAR=star\nMINE=star\nWEB=web\nCLIENT=client\nPORT=unset\n"
        );
        assert!(
            output.contains(
                "ignoring `--build-env` variables for unknown service or static frontend: \"gone\""
            ),
            "{output}"
        );
        assert!(
            output.contains(
                "ignoring \"PORT\" from `--build-env` because Encore sets it automatically"
            ),
            "{output}"
        );

        // A bad file fails the build, naming it and never a value.
        std::fs::write(&file, "[all]\nA = \"x\"\nB = sk_live_1\n").unwrap();
        let mut bad = dist();
        bad.build_env = Some(file.clone());
        let (output, code) = drain(start(bad, CancellationToken::new())).await;
        assert_eq!(code, Some(1), "output was:\n{output}");
        assert!(
            output.contains(&format!(
                "error: --build-env {}: line 3, column ",
                file.display()
            )),
            "{output}"
        );
        assert!(!output.contains("sk_live_1"), "{output}");
    }

    /// A static frontend is given the URL of each gateway it calls, from the
    /// template or a gateway's own, as its gateway URL variables, under what
    /// a deployer's `--build-env` file gives it; a template that cannot make
    /// a gateway's URL fails the build.
    #[tokio::test]
    async fn a_frontend_is_given_its_gateways_urls() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), "{}").unwrap();
        for gateway in ["api", "admin", "unused"] {
            let gw = dir.path().join("gateways").join(gateway);
            std::fs::create_dir_all(&gw).unwrap();
            std::fs::write(
                gw.join("encore.gateway.json"),
                serde_json::json!({ "name": gateway }).to_string(),
            )
            .unwrap();
        }
        let vars = [
            "ENCORE_GATEWAY_URL_API",
            "VITE_ENCORE_GATEWAY_URL_API",
            "NEXT_PUBLIC_ENCORE_GATEWAY_URL_ADMIN",
            "ENCORE_GATEWAY_URL_UNUSED",
        ];
        let print = vars
            .iter()
            .map(|v| format!("echo {v}=${{{v}-unset}}"))
            .collect::<Vec<_>>()
            .join(" && ");
        let web = dir.path().join("web");
        std::fs::create_dir(&web).unwrap();
        std::fs::write(
            web.join("encore.frontend.json"),
            serde_json::json!({
                "name": "web", "lang": "typescript", "gateways": ["api", "admin"],
                "build": { "output": "out",
                           "cmd": ["sh", "-c", format!("mkdir -p out && ({print}) > out/env")] }
            })
            .to_string(),
        )
        .unwrap();
        let file = dir.path().join("build-env.toml");
        std::fs::write(
            &file,
            "[web]\nVITE_ENCORE_GATEWAY_URL_API = \"https://from-the-file.example.com\"\n",
        )
        .unwrap();
        let urls = |template: &str| GatewayUrls {
            template: Some(template.to_string()),
            overrides: [("admin".to_string(), "https://admin.example.com".to_string())].into(),
        };
        let built = |urls: GatewayUrls| {
            let mut params = params(
                dir.path(),
                OutputTarget::Dist { output_dir: None },
                FrontendsParams::default(),
            );
            params.gateway_urls = urls;
            params.build_env = Some(file.clone());
            // None of the variables from the test's own environment.
            let environ: Vec<String> = std::env::vars()
                .filter(|(k, _)| !k.contains("ENCORE_GATEWAY_URL_"))
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            params.env = BuildEnv::new(crate::daemon::app_environment(dir.path(), &environ));
            params
        };

        let (output, code) = drain(start(
            built(urls("https://{gateway}-staging.example.com")),
            CancellationToken::new(),
        ))
        .await;
        assert_eq!(code, Some(0), "output was:\n{output}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("dist/frontends/web/env")).unwrap(),
            "ENCORE_GATEWAY_URL_API=https://api-staging.example.com\n\
             VITE_ENCORE_GATEWAY_URL_API=https://from-the-file.example.com\n\
             NEXT_PUBLIC_ENCORE_GATEWAY_URL_ADMIN=https://admin.example.com\n\
             ENCORE_GATEWAY_URL_UNUSED=unset\n"
        );

        let (output, code) = drain(start(
            built(urls("https://staging.example.com")),
            CancellationToken::new(),
        ))
        .await;
        assert_eq!(code, Some(1), "output was:\n{output}");
        assert!(
            output.contains("has no {gateway}, so every gateway would get the same URL"),
            "{output}"
        );
    }

    /// A database declared in a module outside every service, which no
    /// service is found using, is still the app's, so its images run the
    /// infra proxy.
    #[tokio::test]
    async fn a_database_declared_outside_every_service_is_the_apps() {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users");
        std::fs::create_dir(&users).unwrap();
        std::fs::write(users.join("svc.ts"), "export const hello = 1;\n").unwrap();
        std::fs::write(
            users.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "build": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let parsed = parse(&Registry::for_tests(), dir.path().to_path_buf(), false)
            .await
            .unwrap();
        assert!(!parsed.has_sql);

        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(
            shared.join("db.ts"),
            "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
             export const db = new Database(\"users\", {});\n",
        )
        .unwrap();
        let parsed = parse(&Registry::for_tests(), dir.path().to_path_buf(), false)
            .await
            .unwrap();
        assert_eq!(parsed.error_count, 0, "{}", parsed.diagnostics.join("\n"));
        assert!(parsed.has_sql);
    }

    /// The config values a build writes for a deployer are those of the
    /// files its code was parsed with, taken with the parse: as the files
    /// resolve from disk then, and not as an edit while it builds leaves them.
    #[tokio::test]
    async fn the_config_values_are_the_parses() {
        let dir = tempfile::tempdir().unwrap();
        let orders = dir.path().join("orders");
        std::fs::create_dir(&orders).unwrap();
        std::fs::write(
            orders.join("encore.service.json"),
            r#"{ "name": "orders", "lang": "typescript",
                "build": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        std::fs::write(
            orders.join("config.ts"),
            "import { config } from \"@encore.dev/sdk/config\";\n\
             export const checkout = config<{ max_items: number }>(\"checkout\");\n",
        )
        .unwrap();
        let file = orders.join("checkout.config.toml");
        std::fs::write(&file, "max_items = 2\n").unwrap();
        std::fs::write(
            orders.join("checkout.@prod-eu.config.toml"),
            "max_items = 4\n",
        )
        .unwrap();

        let parsed = parse(&Registry::for_tests(), dir.path().to_path_buf(), false)
            .await
            .unwrap();
        assert_eq!(parsed.error_count, 0, "{}", parsed.diagnostics.join("\n"));
        let app = encore_parser::AppProto {
            data: parsed.meta.clone(),
            repo: parsed.repo.clone(),
        };
        let from_disk = crate::daemon::config::deployable(dir.path(), &app);
        assert!(from_disk.is_some());
        assert_eq!(parsed.configs, from_disk);

        // An edit after the parse is no part of the build.
        std::fs::write(&file, "max_items = 3\n").unwrap();
        assert_ne!(
            parsed.configs,
            crate::daemon::config::deployable(dir.path(), &app)
        );
    }

    /// A build of an app named through a symlink writes its config files
    /// relative to the app, as through its real path: not as absolute paths
    /// of this machine.
    #[cfg(unix)]
    #[tokio::test]
    async fn config_sources_are_relative_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let orders = app.join("orders");
        std::fs::create_dir_all(&orders).unwrap();
        std::fs::write(
            orders.join("encore.service.json"),
            r#"{ "name": "orders", "lang": "typescript",
                "build": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        std::fs::write(
            orders.join("config.ts"),
            "import { config } from \"@encore.dev/sdk/config\";\n\
             export const checkout = config<{ max_items: number }>(\"checkout\");\n",
        )
        .unwrap();
        std::fs::write(orders.join("checkout.config.toml"), "max_items = 2\n").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&app, &link).unwrap();

        let parsed = parse(&Registry::for_tests(), link, false).await.unwrap();
        assert_eq!(parsed.error_count, 0, "{}", parsed.diagnostics.join("\n"));
        let configs = parsed.configs.expect("the app declares a config");
        let files: Vec<_> = configs
            .targets
            .iter()
            .flat_map(|t| &t.sources)
            .flat_map(|s| &s.layers)
            .map(|l| l.file.as_str())
            .collect();
        assert!(!files.is_empty());
        for file in files {
            assert_eq!(file, "orders/checkout.config.toml");
        }
    }

    /// A selected service whose `build.cmd` is empty fails the whole build:
    /// an empty command is no command, which the config refuses.
    #[tokio::test]
    async fn fails_when_a_selected_service_has_no_build_command() {
        let dir = tempfile::tempdir().unwrap();
        let frontend = dir.path().join("frontend");
        std::fs::create_dir(&frontend).unwrap();
        std::fs::write(
            frontend.join("svc.ts"),
            "import { Topic } from \"@encore.dev/sdk/pubsub\";\n\
             export const t = new Topic(\"t\", {});\n",
        )
        .unwrap();
        std::fs::write(
            frontend.join("encore.service.json"),
            r#"{ "name": "frontend", "lang": "typescript",
                "build": { "cmd": [] } }"#,
        )
        .unwrap();

        let stream = start(
            StartParams {
                workspaces: Registry::for_tests(),
                app_root: dir.path().to_path_buf(),
                service_set: expr("all()"),
                target: OutputTarget::Dist { output_dir: None },
                platform: default_platform(),
                build_config: String::new(),
                group_by_base_image: false,
                metadata_out: None,
                frontends: FrontendsParams::default(),
                build_env: None,
                gateway_urls: GatewayUrls::default(),
                integrations: BTreeSet::new(),
                concurrency: 0,
                color: false,
                env: BuildEnv::default(),
            },
            CancellationToken::new(),
        );
        let (output, code) = drain(stream).await;

        assert_eq!(code, Some(1));
        assert!(
            output.contains("\"build\".\"cmd\" must be a command"),
            "missing missing-build error:\n{output}"
        );
    }

    /// A build command that exits non-zero surfaces as exit code 1.
    #[tokio::test]
    async fn reports_a_failing_build_command() {
        let dir = tempfile::tempdir().unwrap();
        let svc = dir.path().join("svc");
        std::fs::create_dir(&svc).unwrap();
        std::fs::write(
            svc.join("svc.ts"),
            "import { Topic } from \"@encore.dev/sdk/pubsub\";\n\
             export const t = new Topic(\"t2\", {});\n",
        )
        .unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "svc", "lang": "typescript",
                "build": { "cmd": ["sh", "-c", "exit 3"] } }"#,
        )
        .unwrap();

        let stream = start(
            StartParams {
                workspaces: Registry::for_tests(),
                app_root: dir.path().to_path_buf(),
                service_set: expr("all()"),
                target: OutputTarget::Dist { output_dir: None },
                platform: default_platform(),
                build_config: String::new(),
                group_by_base_image: false,
                metadata_out: None,
                frontends: FrontendsParams::default(),
                build_env: None,
                gateway_urls: GatewayUrls::default(),
                integrations: BTreeSet::new(),
                concurrency: 0,
                color: false,
                env: BuildEnv::default(),
            },
            CancellationToken::new(),
        );
        let (output, code) = drain(stream).await;

        assert_eq!(code, Some(1));
        assert!(
            output.contains("build failed"),
            "missing failure notice:\n{output}"
        );
    }

    /// Writes service `name`'s `encore.service.json` with `build`, and a
    /// source file so it is discovered, into a directory of its own in `app`.
    fn service_with_build(app: &Path, name: &str, build: &str) -> PathBuf {
        let root = app.join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("index.ts"), "export const hello = 1;\n").unwrap();
        std::fs::write(
            root.join("encore.service.json"),
            format!(r#"{{ "name": "{name}", "lang": "typescript", "build": {build} }}"#),
        )
        .unwrap();
        root
    }

    /// A service's `build.before` runs in its root before its strategy, with
    /// its variables and what Encore gives the build, and its `build.after`
    /// after, seeing the release in `ENCORE_OUTPUT_DIR` and adding to it.
    #[tokio::test]
    async fn build_hooks_run_around_the_strategy() {
        let dir = tempfile::tempdir().unwrap();
        // The hooks run in the platform's shell: on Windows cmd.exe, whose
        // `echo` ends its line with `\r\n`, and keeps the space before a
        // `&&` unless the parentheses end it.
        let (prebuild, postbuild, eol) = if cfg!(windows) {
            (
                r#"(echo pre %GREETING% %ENCORE_SERVICE%)>> order.log && cd "%ENCORE_OUTPUT_DIR%""#,
                r#"type "%ENCORE_OUTPUT_DIR%\artifact" >> order.log && echo extra> "%ENCORE_OUTPUT_DIR%\extra""#,
                "\r\n",
            )
        } else {
            (
                r#"echo "pre $GREETING $ENCORE_SERVICE" >> order.log && test -d "$ENCORE_OUTPUT_DIR""#,
                r#"cat "$ENCORE_OUTPUT_DIR/artifact" >> order.log && echo extra > "$ENCORE_OUTPUT_DIR/extra""#,
                "\n",
            )
        };
        let build = serde_json::json!({
            "cmd": ["sh", "-c", r#"echo build >> order.log && echo built > "$ENCORE_OUTPUT_DIR/artifact""#],
            "before": { "command": prebuild, "env": { "GREETING": "hi" } },
            "after": postbuild,
        });
        let users = service_with_build(dir.path(), "users", &build.to_string());
        let (output, code) = drain(start(
            params(
                dir.path(),
                OutputTarget::Dist { output_dir: None },
                FrontendsParams::default(),
            ),
            CancellationToken::new(),
        ))
        .await;
        assert_eq!(code, Some(0), "output was:\n{output}");
        assert_eq!(
            std::fs::read_to_string(users.join("order.log")).unwrap(),
            format!("pre hi users{eol}build\nbuilt\n")
        );
        let release = dir.path().join("dist/release/users");
        assert!(release.join("artifact").exists());
        assert_eq!(
            std::fs::read_to_string(release.join("extra")).unwrap(),
            format!("extra{eol}"),
            "what the build.after writes is released"
        );
        assert!(
            output.contains(&format!("running build.before hook: {prebuild}")),
            "{output}"
        );
        assert!(
            output.contains(&format!("running build.after hook: {postbuild}")),
            "{output}"
        );
    }

    /// A `build.before` runs once the service's packages are installed, and
    /// one that fails fails the build, saying which hook of which service,
    /// before the strategy runs.
    #[tokio::test]
    async fn a_failing_prebuild_fails_the_build_after_the_install() {
        let dir = tempfile::tempdir().unwrap();
        let users = service_with_build(
            dir.path(),
            "users",
            r#"{ "install": ["sh", "-c", "echo deps > installed.txt"],
                 "before": "cp installed.txt seen.txt && echo prebuild broke >&2 && exit 7" }"#,
        );
        let (output, code) = drain(start(
            params(
                dir.path(),
                OutputTarget::Dist { output_dir: None },
                FrontendsParams::default(),
            ),
            CancellationToken::new(),
        ))
        .await;
        assert_eq!(code, Some(1), "output was:\n{output}");
        assert_eq!(
            std::fs::read_to_string(users.join("seen.txt")).unwrap(),
            "deps\n",
            "the packages were installed first"
        );
        assert!(output.contains("prebuild broke"), "{output}");
        assert!(
            output.contains(
                "error: build failed: the build.before hook of service \"users\" failed: \
                 `cp installed.txt seen.txt && echo prebuild broke >&2 && exit 7` exited with code 7"
            ),
            "{output}"
        );
        assert!(!output.contains("bundling"), "the strategy ran:\n{output}");
    }

    /// A service whose dependency on the SDK the build makes this Encore's has
    /// its packages installed again once, with the others'.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_service_made_to_depend_on_this_sdk_is_installed_once() {
        let dir = tempfile::tempdir().unwrap();
        let users = service_with_build(
            dir.path(),
            "users",
            r#"{ "install": ["sh", "-c", "echo install >> installs.log"],
                 "before": "exit 3" }"#,
        );
        let manifest = r#"{ "dependencies": { "@encore.dev/sdk": "0.0.1" } }"#;
        std::fs::write(users.join("package.json"), manifest).unwrap();
        let (output, code) = drain(start(
            params(
                dir.path(),
                OutputTarget::Dist { output_dir: None },
                FrontendsParams::default(),
            ),
            CancellationToken::new(),
        ))
        .await;
        assert_eq!(code, Some(1), "output was:\n{output}");
        if crate::sdk_deps::SdkTarget::current().is_some() {
            assert_ne!(
                std::fs::read_to_string(users.join("package.json")).unwrap(),
                manifest,
                "the SDK dependency was made this Encore's"
            );
        }
        assert_eq!(
            std::fs::read_to_string(users.join("installs.log")).unwrap(),
            "install\n",
            "output was:\n{output}"
        );
    }

    /// A failing `build.after` fails the build too.
    #[tokio::test]
    async fn a_failing_postbuild_fails_the_build() {
        let dir = tempfile::tempdir().unwrap();
        service_with_build(
            dir.path(),
            "users",
            r#"{ "cmd": ["sh", "-c", "echo built > \"$ENCORE_OUTPUT_DIR/artifact\""],
                 "after": "exit 4" }"#,
        );
        let (output, code) = drain(start(
            params(
                dir.path(),
                OutputTarget::Dist { output_dir: None },
                FrontendsParams::default(),
            ),
            CancellationToken::new(),
        ))
        .await;
        assert_eq!(code, Some(1), "output was:\n{output}");
        assert!(
            output.contains(
                "the build.after hook of service \"users\" failed: `exit 4` exited with code 4"
            ),
            "{output}"
        );
    }

    /// A static frontend's hooks run around its build, its `build.after`
    /// before its files are delivered; a failing one fails the build.
    #[tokio::test]
    async fn a_static_frontends_hooks_run_around_its_build() {
        let dir = app_with_frontends();
        // The hooks run in the platform's shell: on Windows cmd.exe, whose
        // `echo` ends its line with `\r\n`.
        let (prebuild, postbuild, eol) = if cfg!(windows) {
            (
                r"mkdir out && echo pre> out\pre.txt",
                r"type out\index.html > nul && echo %STAGE%> out\post.txt",
                "\r\n",
            )
        } else {
            (
                "mkdir -p out && echo pre > out/pre.txt",
                r#"test -f out/index.html && echo "$STAGE" > out/post.txt"#,
                "\n",
            )
        };
        let decl = serde_json::json!({
            "name": "web",
            "lang": "typescript",
            "build": {
                "output": "out",
                "cmd": ["sh", "-c", "test -f out/pre.txt && echo '<h1>hi</h1>' > out/index.html"],
                "before": prebuild,
                "after": { "command": postbuild, "env": { "STAGE": "post" } },
            },
        });
        std::fs::write(
            dir.path().join("web/encore.frontend.json"),
            decl.to_string(),
        )
        .unwrap();
        let fe = || {
            params(
                dir.path(),
                OutputTarget::Dist { output_dir: None },
                FrontendsParams::default(),
            )
        };
        let (output, code) = drain(start(fe(), CancellationToken::new())).await;
        assert_eq!(code, Some(0), "output was:\n{output}");
        let web = dir.path().join("dist/frontends/web");
        assert!(web.join("index.html").exists(), "{output}");
        assert_eq!(
            std::fs::read_to_string(web.join("pre.txt")).unwrap(),
            format!("pre{eol}")
        );
        assert_eq!(
            std::fs::read_to_string(web.join("post.txt")).unwrap(),
            format!("post{eol}")
        );

        std::fs::write(
            dir.path().join("web/encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript", "build": { "cmd": ["true"], "before": "exit 5" } }"#,
        )
        .unwrap();
        // A frontend's failure is its state's reason.
        let mut stream = start(fe(), CancellationToken::new());
        let mut reasons = Vec::new();
        let mut code = None;
        while let Some(item) = stream.next().await {
            match item.unwrap().msg {
                Some(build_message::Msg::ServiceState(state)) => reasons.extend(state.detail),
                Some(build_message::Msg::Exit(exit)) => code = Some(exit.code),
                _ => {}
            }
        }
        assert_eq!(code, Some(1));
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("the build.before hook of frontend \"web\" failed: `exit 5`")),
            "{reasons:?}"
        );
    }

    /// A service whose build gives its image nothing to start fails packaging
    /// with a line that starts with `error: `, as the CLI's other errors do: a
    /// deployer such as Encore Cloud takes the first line naming an error or a
    /// failure as the build's cause. The service's state gives the bare
    /// reason.
    #[tokio::test]
    async fn an_image_with_no_start_command_fails_with_an_error_line() {
        let dir = tempfile::tempdir().unwrap();
        let spec = ServiceBuild {
            hooks: Default::default(),
            build: encore_parser::ir::BuildConfig::Custom(encore_parser::ir::CustomCmd {
                cmd: ["sh", "-c", r#"echo built > "$ENCORE_OUTPUT_DIR/server""#]
                    .map(String::from)
                    .into(),
                ..Default::default()
            }),
            lang: encore_parser::ir::ServiceLang::Go,
            root_dir: dir.path().to_path_buf(),
            docker: None,
            ts_entry: None,
            bun: false,
            routes: Vec::new(),
            hosts_gateway: false,
            named: Default::default(),
            workers: Vec::new(),
            main: true,
            python_entry: None,
            args: Vec::new(),
        };
        let cx = TaskCx {
            sem: Arc::new(Semaphore::new(1)),
            platform: Arc::new("linux/amd64".to_string()),
            integrations: Default::default(),
            app_root: dir.path().to_path_buf(),
            release: dir.path().join("dist/release"),
            env: BuildEnv::default(),
            dotenv: Default::default(),
            app_has_sql: false,
            metrics: Default::default(),
            reqctx_fields: Default::default(),
            app_configs: Default::default(),
            gateways_with_code: Default::default(),
            gateway_cors: Default::default(),
            gateway_paths: Default::default(),
            gateway_csrf: Default::default(),
            worker_subscriptions: Default::default(),
            topics: Default::default(),
            cargo_groups: Default::default(),
            cancel: CancellationToken::new(),
        };
        let job = ImageJob {
            config: None,
            image: images::Image {
                name: "web".into(),
                members: vec!["web".into()],
            },
            members: vec![("web".into(), spec)],
            step: PackageStep::Oci {
                out_dir: dir.path().join("dist/images/web"),
                tag: None,
                native: true,
            },
            labels: Default::default(),
            // Packaging fails before it reads the binaries.
            bins: Arc::new(packaging::EncoreBins {
                supervisor: dir.path().join("supervisor"),
                infra_proxy: None,
            }),
        };
        // Roomy enough that the build never waits on a reader.
        let (tx, mut rx) = mpsc::channel(1024);
        let outcome = build_image(job, &cx, &BuildTx::root(tx)).await;
        assert!(matches!(outcome, Outcome::Failed));

        let (mut stderr, mut reasons) = (String::new(), Vec::new());
        while let Some(item) = rx.recv().await {
            match item.unwrap().msg {
                Some(build_message::Msg::Output(out)) => {
                    stderr.push_str(&String::from_utf8_lossy(&out.stderr))
                }
                Some(build_message::Msg::ServiceState(state)) => reasons.extend(state.detail),
                _ => {}
            }
        }
        let why = "service \"web\": this build has no default start command; \
                   set \"start\": [\"...\"] in encore.service.json";
        assert_eq!(stderr, format!("error: {why}\n"));
        assert_eq!(reasons, [why]);
    }
}
