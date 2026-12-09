//! Service definitions discovered from `encore.service.json` files.
//!
//! Unlike the infrastructure resources in [`super::resources`], a service is
//! declared by a dedicated config file rather than an SDK call: there is no
//! constructor expression, so it carries none of the span-free / [`NodeId`]
//! machinery — the whole file *is* the service. The frontend that produces this
//! from raw file text lives in [`crate::service`].
//!
//! A service's `build`, `run`, and `test` are each a **strategy config**: a
//! tagged object whose `type` defaults from the service's [`ServiceLang`]. The
//! parser only models the config *data* (this module); the daemon maps each
//! variant onto a behavior (`encore_cli`'s build/run/test strategy traits).
//!
//! [`NodeId`]: super::NodeId

use serde::{Deserialize, Serialize};

/// The implementation language of a service, as declared by the `lang` field of
/// its `encore.service.json`. `Deserialize` reads the wire form (`"typescript"`
/// / `"go"` / `"rust"` / `"python"`); `Serialize` reproduces it in the parser's
/// metadata output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(rename_all = "lowercase")]
pub enum ServiceLang {
    TypeScript,
    Go,
    Rust,
    Python,
}

/// A service discovered from an `encore.service.json` file.
///
/// Span-free, like the resource summaries: a service's identity is its `name`,
/// never a byte offset, so editing lines around the config file doesn't change
/// it. The defining file's range is recovered separately for diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct Service {
    pub name: String,
    pub lang: ServiceLang,
    /// What the service is for, in a sentence or two: the config's
    /// `description`, when it gives one. It is the service's doc in the
    /// `meta.v2` proto.
    pub doc: Option<String>,
    /// How the service is built for release. Consumed by `encore build`, read
    /// directly from this native metadata — it deliberately never enters the
    /// `meta.v2` proto, since only the CLI/daemon needs it.
    pub build: BuildConfig,
    /// The commands `encore build` runs before and after `build`: its
    /// `prebuild` and `postbuild` keys, which any strategy takes (build ADR
    /// 0011). CLI/daemon-only, like `build`.
    #[serde(skip_serializing_if = "BuildHooks::is_empty")]
    pub build_hooks: BuildHooks,
    /// How the service is launched by `encore run`: its `dev`, else derived
    /// from its language's target. Like `build`, this is CLI/daemon-only
    /// native metadata and never enters the proto.
    pub run: RunConfig,
    /// The commands `encore run` runs around the main process: its `dev`'s
    /// `before` and `after`.
    #[serde(skip_serializing_if = "Hooks::is_empty")]
    pub dev_hooks: Hooks,
    /// How the service's tests are run by `encore test`. CLI/daemon-only.
    pub test: TestConfig,
    /// The commands `encore test` runs around its tests: its `test`'s
    /// `before` and `after`.
    #[serde(skip_serializing_if = "Hooks::is_empty")]
    pub test_hooks: Hooks,
    /// Arguments appended to the main process's command wherever Encore
    /// derives it from the service's target (`package`, `bin`, `module`,
    /// `entry`): under `encore run`, and in a release. Not to a `dev.cmd`,
    /// nor to a `start`, which give the whole command.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// The APIs the service serves (its `api.specs`), in config order, then
    /// [`ApiEntry::Encore`] for a service of `"type": "encore-api"`. The
    /// position is the declaration's identity: diagnostics, the meta proto's
    /// `ApiSpec` list, and endpoint provenance all key off it.
    pub api: Vec<ApiEntry>,
    /// Its routes on gateways (its `api.expose`, parser ADR 0020), each
    /// naming its gateway. Merged with the gateways' own `expose`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub expose: Vec<super::ServiceExpose>,
    /// The service's `frontend` section, when it declares that it hosts a
    /// frontend (see [`super::ServiceFrontend`]). A service-hosted frontend
    /// takes the service's name, root dir, and language; it appears in the
    /// proto's `Resources.frontends` with a `service` host.
    pub frontend: Option<super::ServiceFrontend>,
    /// The service's `gateway` section, when it declares that it hosts a
    /// gateway (ADR 0008). A service-hosted gateway takes the service's name
    /// and root dir; see [`Service::hosted_gateway`].
    pub gateway: Option<super::ServiceGateway>,
    /// The service's Workers (ADR 0014): its long-running processes that
    /// serve no requests, by name.
    pub workers: Vec<Worker>,
    /// How the service is packaged as a container image by `encore build
    /// docker`/`oci` (base image, entrypoint). CLI/daemon-only native metadata
    /// like the strategies; never enters the proto. Disk builds ignore it.
    pub docker: Option<DockerConfig>,
    /// Its `tags`: the key/value classification policies read.
    #[serde(skip_serializing_if = "super::Tags::is_empty")]
    pub tags: super::Tags,
    /// The id of the innermost domain whose directory holds the service's
    /// root (see [`super::Domain`]). Computed during metadata assembly, which
    /// knows the app's domains: `None` until then, and for a service in no
    /// domain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Per-client GraphQL query file patterns declared in `clients` entries,
    /// keyed by target service name.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub client_graphql: std::collections::BTreeMap<String, super::ClientGraphQl>,
    /// The service's root directory — the directory containing its
    /// `encore.service.json`. Strategy commands run relative to it, so it is the
    /// working directory the service is built / launched / tested in. Derived
    /// from the config file's path (which [`crate::service::parse_config`] takes
    /// alongside the JSON contents); empty when the path has no parent.
    pub root_dir: String,
}

impl Service {
    /// Whether the service has a main process: the one its `run` and `build`
    /// strategies start, which serves its API, frontend or gateway and takes
    /// its cron calls. Not when its `api` is `false`, and it runs only its
    /// Workers.
    pub fn has_main_process(&self) -> bool {
        !matches!(self.run, RunConfig::None)
    }

    /// The Worker named `name`, if the service declares one.
    pub fn worker(&self, name: &str) -> Option<&Worker> {
        self.workers.iter().find(|w| w.name == name)
    }

    /// The gateway this service hosts, as the app's gateways list it: named
    /// after the service, rooted at its root. `None` when it hosts none.
    pub fn hosted_gateway(&self) -> Option<super::Gateway> {
        let section = self.gateway.as_ref()?;
        Some(super::Gateway {
            name: self.name.clone(),
            cors: section.cors.clone(),
            paths: section.paths,
            csrf: section.csrf.clone(),
            root_dir: self.root_dir.clone(),
            host: super::GatewayHost::Service(self.name.clone()),
            expose: section.expose.clone(),
            frontends: Vec::new(),
            tags: self.tags.clone(),
            domain: self.domain.clone(),
        })
    }
}

/// A Worker (ADR 0014): a long-running process of a service that serves no
/// requests, declared under the `workers` key of its `encore.service.json`.
/// It runs the service's code from an entrypoint of its own, as the service:
/// with its identity, secrets, configs and infrastructure. Within the app it
/// is `<service>.<worker>` ([`Worker::id`]).
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct Worker {
    /// Its name, unique within its service, valid as a service name is.
    pub name: String,
    /// What it is for: its `description`, when it gives one.
    pub doc: Option<String>,
    /// Its entrypoint in the service's code, read by the service's language:
    /// a main package (Go), a `[[bin]]` (Rust), a file or `-m module`
    /// (Python), a file (TypeScript). `None` when the Worker gives its
    /// `run` (and `docker.entrypoint`) instead. The build reads it; `run`
    /// already holds what `encore run` launches.
    pub entry: Option<String>,
    /// How `encore run` launches it: its `dev.cmd` (or TypeScript's
    /// `dev.script`), else derived from its target. Never
    /// [`RunConfig::None`]. CLI/daemon-only, as the service's is.
    pub run: RunConfig,
    /// The commands `encore run` runs around it: its `dev`'s `before` and
    /// `after`.
    #[serde(skip_serializing_if = "Hooks::is_empty")]
    pub dev_hooks: Hooks,
    /// Arguments appended to its command wherever Encore derives it from its
    /// target, as the service's [`args`](Service::args).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// How a release starts it (program + args): its `start`, when it gives
    /// one: required where the service's build is a `cmd` or `script`,
    /// whose output's shape isn't known to us.
    pub docker_entrypoint: Option<Vec<String>>,
    /// How many of it may run at once.
    pub instances: WorkerInstances,
    /// How long it may take to stop once told to, in milliseconds. `None`:
    /// the deployment's graceful shutdown.
    pub shutdown_timeout_ms: Option<u64>,
}

impl Worker {
    /// The Worker's id within the app: `<service>.<worker>`. Service and
    /// Worker names have no `.`, so it is unambiguous, and never a service's
    /// name.
    pub fn id(service: &str, worker: &str) -> String {
        format!("{service}.{worker}")
    }
}

/// How many of a Worker may run at once: its `instances`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update,
)]
#[serde(rename_all = "lowercase")]
pub enum WorkerInstances {
    /// Any number: a deployer runs as many as it likes.
    #[default]
    Any,
    /// At most one: its code must not run twice at once. A deployer runs it
    /// as a single replica of its own and stops the old one before starting
    /// the new one.
    One,
}

/// A service's `docker` section: how the service is packaged as a container
/// image by `encore build docker` / `encore build oci`. A sibling of the
/// `build`/`run`/`test` strategies, not part of them — packaging is a phase
/// distinct from the build strategy (see the build ADRs). Like the strategies
/// it is CLI/daemon-only native metadata and never enters the `meta.v2` proto;
/// disk builds ignore it entirely.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct DockerConfig {
    /// The base image to build on top of (the `FROM` image). Omitted means a
    /// per-language default: distroless for Go/Rust, a slim runtime image at the
    /// detected version for TypeScript/Python.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_image: Option<String>,
    /// The container entrypoint (program + args). Auto-derived per language for
    /// the built-in strategies; **required** for `custom`/`script` builds, whose
    /// produced shape isn't known to us.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
}

/// How a service is built for release.
///
/// The `type` in `encore.service.json` selects the variant; it defaults to the
/// service's `lang`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum BuildConfig {
    Go(GoBuild),
    #[serde(rename = "typescript")]
    TypeScript(TsBuild),
    Rust(RustBuild),
    Python(PythonBuild),
    Script(ScriptBuild),
    Custom(CustomCmd),
}

/// A service's or frontend's build hooks: the `prebuild` and `postbuild` keys
/// of its `build`, beside the strategy's `type` and options, whatever the
/// strategy (build ADR 0011). `encore build` runs them in the unit's root,
/// around the strategy: `prebuild` once its packages are installed and before
/// the strategy builds, `postbuild` once it has. `encore run` and `encore test`
/// run neither.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct BuildHooks {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prebuild: Option<BuildHook>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postbuild: Option<BuildHook>,
}

impl BuildHooks {
    /// Whether neither hook is set.
    pub fn is_empty(&self) -> bool {
        self.prebuild.is_none() && self.postbuild.is_none()
    }
}

/// A unit's hooks around one of its actions, `encore run`'s process or
/// `encore test`'s tests: the action's `before` and `after`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct Hooks {
    /// Run to completion before the action, each time; its failure fails it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Hook>,
    /// For tests: run once they have passed; its failure fails the run. For
    /// a dev process: run once it has exited for any reason, given
    /// `ENCORE_EXIT_CODE` (empty when Encore stopped it), and killed after
    /// [`DEV_AFTER_TIMEOUT`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Hook>,
}

impl Hooks {
    /// Whether neither hook is set.
    pub fn is_empty(&self) -> bool {
        self.before.is_none() && self.after.is_none()
    }
}

/// How long a dev process's `after` hook may run before it is killed, so that
/// stopping a run never hangs on it.
pub const DEV_AFTER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A hook, of a build, a dev process or a test run: a shell command line with
/// variables of its own ([`BuildHook`]).
pub type Hook = BuildHook;

/// One build hook: a shell command line, written as a string, or as an object
/// that also gives it variables (`{ "command": "...", "env": { ... } }`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct BuildHook {
    /// The command line, run by the platform's shell: `sh -c` on Unix,
    /// `cmd.exe /d /s /c` on Windows. Never empty.
    pub command: String,
    /// Environment variables set for it over the build's. None of Encore's
    /// own (`ENCORE_*`, `PORT`).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
}

/// How a service is launched by `encore run`.
///
/// Go and Rust have conventional launch commands; Python launches its detected
/// entrypoint through the detected package manager. TypeScript has no single
/// convention, so it uses `custom` (an empty custom command falls back to the
/// built-in serve-stub, matching the historical "no run command" case).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum RunConfig {
    Go(GoRun),
    Rust(RustRun),
    Python(PythonRun),
    Script(ScriptRun),
    Custom(CustomCmd),
    /// No main process: `"run": "none"`, for a service that runs only its
    /// Workers (ADR 0014). Never a Worker's.
    None,
}

/// How a service's tests are run by `encore test`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TestConfig {
    Go(GoTest),
    Rust(RustTest),
    Python(PythonTest),
    #[serde(rename = "typescript")]
    TypeScript(TsTest),
    Script(ScriptTest),
    Custom(CustomCmd),
}

/// `go build` options. Produces a binary from the package at `package`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct GoBuild {
    /// The main package to build, relative to the service root. Defaults to `.`.
    #[serde(default = "dot")]
    pub package: String,
}

/// `go run` options.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct GoRun {
    /// The main package to run, relative to the service root. Defaults to `.`.
    #[serde(default = "dot")]
    pub package: String,
}

/// `go test` options.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct GoTest {
    /// The package patterns to test, relative to the service root: its
    /// `test.packages`. Defaults to `["./..."]`. Never empty.
    #[serde(default = "dot_dot_dot")]
    pub packages: Vec<String>,
}

/// `cargo build` options (`cargo build --release`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct RustBuild {
    /// The `[[bin]]` target that is the service's own binary: its `bin`, as
    /// [`RustRun::bin`] runs. `None` takes the one binary left once the
    /// Workers' are set apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
}

/// `cargo run` options.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct RustRun {
    /// The `[[bin]]` target to run (`cargo run --bin`). `None` runs the
    /// package's default binary. A Worker's `entry` sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
}

/// `cargo test` options (currently none).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct RustTest {}

/// Python build options (currently none). The release artifact is the service's
/// source tree plus its dependency manifests/lockfile, copied as-is; the deploy
/// target recreates the environment with the same package manager.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct PythonBuild {}

/// Python run options. The entrypoint is launched through the package manager
/// detected from the service's lockfile (uv, poetry, pipenv, pdm, or plain
/// python).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct PythonRun {
    /// The entrypoint: a file relative to the service root (`worker.py`), or
    /// `-m module` to run a module. `None` detects `main.py`, then `app.py`.
    /// A Worker's `entry` sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
}

/// Python test options (currently none): `pytest` through the detected package
/// manager.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct PythonTest {}

/// TypeScript test options (currently none). Runs the `package.json` `test`
/// script through the package manager detected from the service's lockfile
/// (bun, pnpm, yarn, or npm); no script means "no test command".
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct TsTest {}

/// TypeScript build options: bundle the entrypoints (with the `rolldown`
/// bundler) and assemble a flat, self-contained `node_modules` of the external
/// runtime dependency closure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct TsBuild {
    /// Entrypoint files to bundle, relative to the service root. Empty means the
    /// build strategy detects one (e.g. `package.json` "main" / "index.ts").
    #[serde(default)]
    pub entrypoints: Vec<String>,
    /// Packages to force-include at the top level of the assembled
    /// `node_modules`, even if not reachable from the external packages'
    /// dependencies (dynamic imports, plugins, optional/native platform deps).
    #[serde(default)]
    pub hoist: Vec<String>,
    /// Packages to keep out of the bundle (kept as runtime `node_modules`
    /// imports) in addition to the ones the build keeps out itself.
    #[serde(default)]
    pub external: Vec<String>,
    /// Packages to bundle that the build would otherwise keep out of it
    /// because they look unbundleable (Prisma's client, native addons). It
    /// can't name what `external` does, nor what [`TS_ALWAYS_EXTERNAL`] does.
    #[serde(default)]
    pub inline: Vec<String>,
    /// What runs the bundle in the service's image. Only this decides it:
    /// `encore run` runs the service's `run` command, whichever program that
    /// starts.
    #[serde(default)]
    pub runtime: JsRuntime,
    /// How to install the service's packages before it is built. See
    /// [`JsInstall`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: JsInstall,
}

/// The command `encore build` installs a JavaScript service's packages with,
/// run in the service's directory before it builds. `None` lets the build
/// choose it: the package manager `package.json` names in `packageManager`,
/// else the one whose lockfile is there, installing from the lockfile, and
/// only the service's own package when it is a workspace's. An empty command
/// installs nothing, for a checkout whose packages are already installed.
pub type JsInstall = Option<Vec<String>>;

/// The JavaScript runtime a TypeScript service's image runs it on.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update,
)]
#[serde(rename_all = "lowercase")]
pub enum JsRuntime {
    #[default]
    Node,
    /// Bun, which the image gets the binary of unless its base image is set.
    Bun,
}

/// The packages a TypeScript build always keeps out of the bundle, which
/// `inline` can't name: the SDK and the API framework wrap native modules
/// of Encore's, and Bun's modules come with Bun.
pub const TS_ALWAYS_EXTERNAL: [&str; 3] = ["@encore.dev/sdk", "@encore.dev/framework", "bun"];

/// One entry in a service's `api` list: a declared API the service exposes,
/// described by a spec in a standard format. Like the strategy configs this is
/// a tagged object, but `type` is required — no variant is implied by the
/// service's `lang`.
///
/// Spec paths are relative to the service root and may not escape it; sharing
/// happens via the app-level proto include roots, never `..`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ApiEntry {
    #[serde(rename = "openapi")]
    OpenApi(OpenApiEntry),
    #[serde(rename = "graphql")]
    GraphQl(GraphQlEntry),
    Grpc(GrpcEntry),
    Http(HttpEntry),
    /// Endpoints declared in code with Encore's API framework (ADRs 0010, 0023).
    /// Not written in the `api` list: a service with the top-level `"type":
    /// "encore-api"` gets it, after the entries the list declares.
    Encore(EncoreEntry),
}

/// That a service's endpoints are written in code, with Encore's API
/// framework for its language (`//encore:api` methods in Go, `api(...)` in
/// TypeScript), which its top-level `"type": "encore-api"` says. It
/// references no document and takes no options; the endpoints come from the
/// code in the service's subtree.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct EncoreEntry {}

impl ServiceLang {
    /// The language's spelling in `encore.service.json`'s `lang`, for
    /// diagnostics that name it — `Debug` would print the variant instead.
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceLang::TypeScript => "typescript",
            ServiceLang::Go => "go",
            ServiceLang::Rust => "rust",
            ServiceLang::Python => "python",
        }
    }
}

impl ApiEntry {
    /// The entry's name: what its client is named after, and for GraphQL and
    /// passthrough entries, which are one endpoint each, that endpoint too.
    /// Unique within a service. `None` for [`ApiEntry::Encore`], which is
    /// not written in the `api` list.
    pub fn name(&self) -> Option<&str> {
        match self {
            ApiEntry::OpenApi(e) => Some(&e.name),
            ApiEntry::GraphQl(e) => Some(&e.name),
            ApiEntry::Grpc(e) => Some(&e.name),
            ApiEntry::Http(e) => Some(&e.name),
            ApiEntry::Encore(_) => None,
        }
    }

    /// The entry's `type`, as `encore.service.json` spells it.
    pub fn kind(&self) -> &'static str {
        match self {
            ApiEntry::OpenApi(_) => "openapi",
            ApiEntry::GraphQl(_) => "graphql",
            ApiEntry::Grpc(_) => "grpc",
            ApiEntry::Http(_) => "http",
            ApiEntry::Encore(_) => "encore-api",
        }
    }
}

/// An OpenAPI 3.x document exposed by the service.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct OpenApiEntry {
    /// Path to the spec document (YAML or JSON), relative to the service root.
    pub spec: String,
    /// The entry's name (a valid identifier), which its client is named
    /// after. Defaults to `openapi`; a second OpenAPI entry must set it.
    #[serde(default = "default_openapi_name")]
    pub name: String,
}

/// A GraphQL schema (SDL) exposed by the service at a mount path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct GraphQlEntry {
    /// Path to the SDL schema file, relative to the service root.
    pub schema: String,
    /// The mount path of the GraphQL endpoint. Defaults to `/graphql`.
    #[serde(default = "default_graphql_path")]
    pub path: String,
    /// The entry's name (a valid identifier): its endpoint's, and the one its
    /// client is named after. Defaults to `graphql`; a second GraphQL entry
    /// must set it.
    #[serde(default = "default_graphql_name")]
    pub name: String,
    /// Whether the endpoint is a Sensitive Endpoint: a property of the
    /// entry, as its mount path is.
    #[serde(default)]
    pub sensitive: bool,
}

/// A passthrough HTTP subtree the service serves itself.
///
/// The same shape as [`GraphQlEntry`] because it is the same kind of entry: a
/// subtree mounted at a path, with no document to describe it. The difference is that a GraphQL mount owns exactly one
/// path while this owns everything at or below `prefix` — and that there is no
/// document at all. Encore does not know, and does not need to know, what the
/// service serves under the prefix; it only knows to forward it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct HttpEntry {
    /// The mount prefix, e.g. `/llm`. Must start with `/`.
    pub prefix: String,
    /// The endpoint name (a valid identifier). Defaults to the prefix's last
    /// segment; a second entry whose prefix yields the same name must set it,
    /// exactly as a second GraphQL entry must.
    #[serde(default)]
    pub name: String,
    /// The HTTP methods forwarded, uppercase and sorted. Empty in the config
    /// means all of them — a passthrough has no reason to narrow the set, so
    /// the parser fills it in rather than making callers re-derive it.
    #[serde(default)]
    pub methods: Vec<String>,
    /// Whether the passthrough is a Sensitive Endpoint. With no document,
    /// nothing finer can be marked.
    #[serde(default)]
    pub sensitive: bool,
}

/// A set of gRPC services exposed by the service, defined by protobuf files.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct GrpcEntry {
    /// Directory containing the `.proto` files, relative to the service root.
    /// It is the import root for compilation; imports additionally resolve
    /// against the app-level include roots (`encore.app.json`'s `api.protos`).
    pub protos: String,
    /// Fully-qualified names of the gRPC services to expose. Omitted means all
    /// gRPC services *defined* under `protos` (never ones that arrive via
    /// imports from include roots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub services: Option<Vec<String>>,
    /// The entry's name (a valid identifier), which its client is named
    /// after. Defaults to `grpc`; a second gRPC entry must set it.
    #[serde(default = "default_grpc_name")]
    pub name: String,
}

fn default_graphql_path() -> String {
    "/graphql".to_string()
}

fn default_openapi_name() -> String {
    "openapi".to_string()
}

fn default_graphql_name() -> String {
    "graphql".to_string()
}

fn default_grpc_name() -> String {
    "grpc".to_string()
}

/// Runs the named `package.json` script through the package manager its
/// `packageManager` names, else the one detected from the lockfile (bun, pnpm,
/// yarn, or npm). The default strategy for
/// frontends, whose tooling is framework-driven but near-universally exposed
/// through package scripts.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct ScriptBuild {
    /// The script to run. Defaults to `build`.
    #[serde(default = "build_script")]
    pub script: String,
    /// How to install the packages before the script runs. See
    /// [`JsInstall`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: JsInstall,
}

/// Runs the named `package.json` script through the detected package manager.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct ScriptRun {
    /// The script to run. Defaults to `dev` (the frontend dev-server
    /// convention).
    #[serde(default = "dev_script")]
    pub script: String,
    /// A `package.json` script run to completion before `script` each time the
    /// unit starts — its build step under `encore run`. Omitted means there is
    /// none, and the unit goes straight to starting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
}

/// Runs the named `package.json` script through the detected package manager.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct ScriptTest {
    /// The script to run. Defaults to `test`.
    #[serde(default = "test_script")]
    pub script: String,
}

impl Default for ScriptBuild {
    fn default() -> Self {
        Self {
            script: build_script(),
            install: None,
        }
    }
}

impl Default for ScriptRun {
    fn default() -> Self {
        Self {
            script: dev_script(),
            build: None,
        }
    }
}

impl Default for ScriptTest {
    fn default() -> Self {
        Self {
            script: test_script(),
        }
    }
}

fn build_script() -> String {
    "build".to_string()
}

fn dev_script() -> String {
    "dev".to_string()
}

fn test_script() -> String {
    "test".to_string()
}

/// A fully user-specified command — the escape hatch for any phase/language.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
#[serde(deny_unknown_fields)]
pub struct CustomCmd {
    /// The command to run (program + args), e.g. `["npm", "run", "build"]`.
    #[serde(default)]
    pub cmd: Vec<String>,
    /// For a build: the produced artifact/entrypoint path (relative to the
    /// output directory, `ENCORE_OUTPUT_DIR`, which the command writes the
    /// service's release to), declared so downstream tooling can locate it:
    /// an image runs it, a script with the service's JavaScript runtime.
    /// Ignored for run/test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// For a run: a command (program + args) run to completion before `cmd`
    /// each time the service starts, e.g. `["tsc", "-p", "."]` — its build step
    /// under `encore run`. Empty means there is none, and the service goes
    /// straight to starting. Ignored for build/test.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build: Vec<String>,
}

fn dot() -> String {
    ".".to_string()
}

fn dot_dot_dot() -> Vec<String> {
    vec!["./...".to_string()]
}

impl BuildConfig {
    /// The default build config for a service whose config omits `build`.
    pub fn default_for(lang: ServiceLang) -> Self {
        match lang {
            ServiceLang::Go => BuildConfig::Go(GoBuild { package: dot() }),
            ServiceLang::TypeScript => BuildConfig::TypeScript(TsBuild::default()),
            ServiceLang::Rust => BuildConfig::Rust(RustBuild::default()),
            ServiceLang::Python => BuildConfig::Python(PythonBuild::default()),
        }
    }
}

impl RunConfig {
    /// The default run config for a service whose config omits `run`.
    pub fn default_for(lang: ServiceLang) -> Self {
        match lang {
            ServiceLang::Go => RunConfig::Go(GoRun { package: dot() }),
            ServiceLang::Rust => RunConfig::Rust(RustRun::default()),
            ServiceLang::Python => RunConfig::Python(PythonRun::default()),
            // TypeScript has no launch convention; an empty custom command
            // falls back to the serve-stub.
            ServiceLang::TypeScript => RunConfig::Custom(CustomCmd::default()),
        }
    }
}

impl TestConfig {
    /// The default test config for a service whose config omits `test`.
    pub fn default_for(lang: ServiceLang) -> Self {
        match lang {
            ServiceLang::Go => TestConfig::Go(GoTest {
                packages: dot_dot_dot(),
            }),
            ServiceLang::Rust => TestConfig::Rust(RustTest::default()),
            ServiceLang::Python => TestConfig::Python(PythonTest::default()),
            ServiceLang::TypeScript => TestConfig::TypeScript(TsTest::default()),
        }
    }
}
