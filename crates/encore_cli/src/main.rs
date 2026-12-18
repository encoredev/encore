//! `encore` is the Rust Encore CLI. It talks to the [`daemon`] gRPC server over
//! a unix socket, starting it in the background on demand.
//
// Every error here is a wide enum — tonic's `Status` in the daemon, and
// `PlatformError` in the platform commands — so `result_large_err` fires all over
// the crate. Boxing them to satisfy it would add an allocation to every failure
// on calls that are round trips anyway.
#![allow(clippy::result_large_err)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use std::io::{IsTerminal, Write};

use anyhow::{Context, anyhow};
use clap::{Parser, Subcommand, ValueEnum};
use encore_parser::Lang;
use encore_parser::ir::ErrorCode;

use crate::daemon::pb::run_message;
use crate::term::status::ProgramStatus;

use crate::daemon::api;
use encore_daemon_api as v3;
use v3::__buffa::oneof::command_event::Msg as CommandMsg;
use v3::__buffa::oneof::stop_session_request::Target;
use v3::migrate_postgres_database_request::Operation;
use v3::{DistOutput, DockerOutput, OciOutput};

mod agent_hint;
mod app;
mod auth;
mod browser;
mod build_ui;
mod cargo_build;
mod check;
mod clickhouse;
mod components;
mod config;
mod cron;
mod daemon;
mod daemon_connect;
mod dashboard;
mod deploy;
mod desktop;
mod docs;
mod envs;
mod git;
mod infra;
mod located;
mod mcp_stdio;
mod metrics_view;
mod migrate;
mod namespace;
mod platform;
mod policy;
mod pubsub;
mod python_runtime_env;
mod report;
mod run_client;
mod run_log;
mod run_status;
mod run_ui;
mod sdk_deps;
mod secret;
mod service;
mod session;
mod settings;
mod telemetry;
mod term;
mod test_hooks;
mod test_report;
mod trace_view;
mod ts_entry;
mod ts_runtime_env;
mod upgrade;
mod v1;
mod version;

#[derive(Parser)]
#[command(name = "encore", version = version::VERSION.as_str(), about = "The Encore CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

/// The top-level commands as `encore --help` lists them: under these headings,
/// in this order. Clap lists subcommands under a single heading, so
/// [`cli_command`] writes these sections into the help template itself. A
/// command left out here is not listed at all, which a test guards against.
const COMMAND_GROUPS: &[(&str, &[&str])] = &[
    (
        "Develop",
        &[
            "run", "test", "exec", "check", "build", "service", "config", "secret", "policy",
            "gen", "migrate",
        ],
    ),
    (
        "Infrastructure",
        &[
            "postgres",
            "clickhouse",
            "object",
            "pubsub",
            "cron",
            "namespace",
        ],
    ),
    (
        "Inspect",
        &[
            "status",
            "logs",
            "trace",
            "metrics",
            "dashboard",
            "worktree",
        ],
    ),
    ("Platform", &["auth", "deploy", "env", "platform"]),
    (
        "Encore",
        &[
            "app",
            "llm-rules",
            "version",
            "v1",
            "component",
            "settings",
            "telemetry",
            "daemon",
            "mcp",
            "docs",
            "explain",
            "completion",
            "help",
        ],
    ),
];

/// The CLI's command, its help listing the commands by [`COMMAND_GROUPS`].
fn cli_command() -> clap::Command {
    use clap::CommandFactory;
    use std::fmt::Write as _;

    let mut cmd = Cli::command();
    // Adds the `help` subcommand, which the groups list too.
    cmd.build();

    let styles = cmd.get_styles();
    let (header, literal, context) = (
        styles.get_header(),
        styles.get_literal(),
        styles.get_context(),
    );
    let width = COMMAND_GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|name| name.len())
        .max()
        .unwrap_or(0);

    let mut groups = String::new();
    for (heading, names) in COMMAND_GROUPS {
        let _ = writeln!(groups, "{header}{heading}:{header:#}");
        for name in *names {
            let Some(sub) = cmd.find_subcommand(name) else {
                continue;
            };
            let about = sub.get_about().map(|a| a.to_string()).unwrap_or_default();
            let _ = write!(groups, "  {literal}{name:width$}{literal:#}  {about}");
            let aliases = sub.get_visible_aliases().collect::<Vec<_>>();
            if !aliases.is_empty() {
                let aliases = aliases.join(", ");
                let _ = write!(groups, " {context}[aliases: {aliases}]{context:#}");
            }
            groups.push('\n');
        }
        groups.push('\n');
    }

    let template = format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{groups}\
         {header}Options:{header:#}\n{{options}}{{after-help}}"
    );
    cmd.help_template(template)
}

#[derive(Subcommand)]
enum Commands {
    /// Start the Encore daemon
    Daemon {
        /// Run the daemon in the foreground instead of daemonizing.
        #[arg(short, long)]
        foreground: bool,
    },
    /// Run your application
    ///
    /// Start the app or join it if it is already running. On a terminal,
    /// Ctrl+C stops an app you started unless another client needs it.
    /// Press q to keep it running in the background, or ? for shortcuts.
    /// When joining an existing app, both keys just leave the view.
    ///
    /// Run `encore run -d` to start in the background, `encore run` to
    /// return, and `encore run stop` to stop the whole app. With --json
    /// or piped output, interrupting the stream leaves the app available.
    Run(RunCommand),
    /// Open the development dashboard
    ///
    /// Opens the local development dashboard for the app in this directory (or
    /// a parent directory) without starting the app.
    #[command(visible_alias = "dash")]
    Dashboard,
    /// Show application logs
    ///
    /// Prints logs from a local session, filtered by entry, service, error
    /// status, or time window. Reads from the local telemetry store, so the app
    /// does not need to be running.
    ///
    /// With `--env`, streams live logs from a deployed environment
    /// until interrupted.
    Logs {
        /// Show only a specific entry by its printed ID (e.g. `req/4f2a91c0`),
        /// an ID prefix, or a trace ID prefix.
        entry: Option<String>,
        /// Show only entries with errors.
        #[arg(long)]
        errors: bool,
        /// Show only entries involving this service.
        #[arg(long, value_name = "SERVICE")]
        svc: Option<String>,
        /// Show only entries from the given duration ago (e.g. `30s`, `5m`,
        /// `2h`, `1d`).
        #[arg(long, value_name = "DURATION", value_parser = run_log::parse_since)]
        since: Option<Duration>,
        /// Session offset to inspect: 0 is the latest, 1 is the previous one.
        #[arg(long, alias = "run", default_value_t = 0, value_name = "N")]
        session: usize,
        /// Output raw NDJSON records (or raw platform log lines with
        /// `--env`) instead of formatted text.
        #[arg(long)]
        json: bool,
        /// Include Encore runtime logs from the local session.
        #[arg(long, conflicts_with = "env")]
        include_internal: bool,
        /// Include routine service startup output and session lifecycle events
        /// omitted by default.
        #[arg(long)]
        all: bool,
        /// Stream logs from a deployed environment by name or ID
        /// (defaults to the app's primary environment if omitted).
        #[arg(
            short,
            long,
            value_name = "ENV",
            num_args = 0..=1,
            default_missing_value = encore_platform::logs::PRIMARY_ENV,
            conflicts_with_all = ["entry", "errors", "svc", "since", "session", "all"],
        )]
        env: Option<String>,
        /// With `--env`, suppress the connection status notice.
        #[arg(short, long, requires = "env")]
        quiet: bool,
    },
    /// Show application status
    ///
    /// Displays the app's current state: which services are running, cold, or
    /// stale, where the app is listening, any active errors, and attached
    /// clients.
    ///
    /// The daemon keeps an app session open between commands — starting
    /// services on demand and winding them down when idle — so status is
    /// available even when `encore run` is not attached.
    Status {
        /// Print status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run HTTP checks against a fresh app instance
    ///
    /// Boots the application on OS-assigned ports (so it never collides with a
    /// running `encore run`), waits for it to become ready, runs each command
    /// from the spec against it, and writes the results to stdout. Shuts the
    /// instance down afterwards.
    ///
    /// The spec is taken from the positional argument (if given), or from
    /// stdin (if piped/redirected), or is empty otherwise — an empty spec just
    /// verifies that the app starts up. One command per line; multiple
    /// commands on a line are separated by ';'. Blank lines and lines starting
    /// with '#' are ignored.
    ///
    ///   curl <target> [args...]  # target is gateway://<name>/<path> or
    ///                            # service://<name>/<path>, or /<path> when
    ///                            # --gateway or --service is given; remaining
    ///                            # tokens are passed to curl verbatim.
    ///
    /// Use `gateway://<name>/...` to test exposed routes through a gateway
    /// (including auth, CORS, and gateway middleware), or
    /// `service://<name>/...` to call a service directly, bypassing any
    /// gateway.
    ///
    /// A response with a status of 400 or above fails its command (curl
    /// --fail-with-body: exit 22, the body still shown). Pass --no-fail where
    /// an error status is what you expect; -f, --fail and --fail-with-body
    /// are honored as given.
    ///
    /// Examples:
    ///   encore check
    ///   encore check 'curl gateway://api/ping'
    ///   encore check 'curl gateway://api/ping; curl service://users/health -i'
    ///   encore check --gateway api 'curl /ping; curl /hello/world -i'
    ///   encore check --service users 'curl /nope --no-fail -w "%{http_code}\n"'
    ///   encore check < spec.txt
    ///
    /// Each result is framed by '=== [i/N] ... ===' lines on stdout; daemon
    /// and app log output goes to stderr. The exit code is 0 when every
    /// command exited 0, and 1 when the app failed to start or any command
    /// failed.
    #[command(verbatim_doc_comment)]
    Check {
        /// The spec to run, e.g. 'curl gateway://api/ping; curl service://users/health -i'.
        /// Omitted: read from stdin when piped, else just verify the app boots.
        spec: Option<String>,
        /// How long to wait (in seconds) for the app to become ready before
        /// giving up.
        #[arg(long, default_value_t = 60)]
        timeout: u32,
        /// Route bare `/path` commands in the spec through this gateway.
        #[arg(long, conflicts_with = "service")]
        gateway: Option<String>,
        /// Route bare `/path` commands in the spec directly to this service.
        #[arg(long, conflicts_with = "gateway")]
        service: Option<String>,
    },
    /// Migrate a backend to Encore with a coding agent
    ///
    /// Opens the migration workflow in the development dashboard, where you
    /// choose an ACP-compatible coding agent (such as Claude Code, Codex, or
    /// Gemini CLI) and follow progress. The agent analyzes your services and
    /// infrastructure, proposes migration phases, migrates each service in an
    /// isolated git worktree, verifies it under `encore run`, and merges each
    /// phase back into your checkout for combined verification.
    ///
    /// Agents run inside the Encore daemon using this shell's environment and
    /// continue even if you close the dashboard. Progress is saved in
    /// `.encore/migration/`. Run `encore app init` first if this directory is
    /// not yet an Encore app.
    Migrate(migrate::MigrateArgs),
    /// Serve local and Encore Platform tools over stdio, or manage MCP clients
    Mcp {
        #[command(subcommand)]
        command: Option<McpCommands>,
    },
    /// Build your application for deployment
    ///
    /// Builds selected services into release folders (`dist`), OCI image
    /// layouts (`oci`), or Docker images (`docker`). Use `infracfg` to generate
    /// infrastructure configs for running images in self-hosted environments.
    #[command(subcommand)]
    Build(BuildCommands),
    /// Print Encore version or upgrade the CLI
    Version {
        #[command(subcommand)]
        command: Option<VersionCommands>,
    },
    /// Internal: runs a stand-in service process. Spawned by the daemon for
    /// on-demand service startup; not intended to be invoked directly.
    #[command(name = "serve-stub", hide = true)]
    ServeStub,
    /// Internal: runs `go test -json` and writes its JUnit report, and its
    /// coverage as lcov. `encore test --report-dir` runs a Go service's tests
    /// through it; not intended to be invoked directly.
    #[command(name = "go-test-report", hide = true)]
    GoTestReport {
        /// The service, which names the report.
        #[arg(long)]
        service: String,
        /// Where the JUnit report goes.
        #[arg(long)]
        junit: PathBuf,
        /// The cover profile the go test command writes.
        #[arg(long, requires = "lcov")]
        coverprofile: Option<PathBuf>,
        /// Where the profile's lcov goes.
        #[arg(long, requires = "coverprofile")]
        lcov: Option<PathBuf>,
        /// The go test command, `-json` included.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Internal: runs `cargo build` and copies the binary it builds to
    /// `--out`. `encore run` builds a Rust service through it; not intended
    /// to be invoked directly.
    #[command(name = "cargo-build", hide = true)]
    CargoBuild {
        /// Where the binary is copied to.
        #[arg(long)]
        out: PathBuf,
        /// The `[[bin]]` to build; without one, the binary `cargo run` runs.
        #[arg(long)]
        bin: Option<String>,
        /// The rest of the arguments to `cargo build`.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Internal: stops the processes the daemon started, once the daemon has
    /// exited. Started by the daemon; not intended to be invoked directly.
    #[command(name = "daemon-guard", hide = true)]
    DaemonGuard {
        /// Where the daemon records the processes it starts.
        dir: PathBuf,
    },
    /// Internal: sends Ctrl-Break to the process group a process leads, on
    /// its console, which is how the daemon asks a process to stop on
    /// Windows. Started by the daemon; not intended to be invoked directly.
    #[command(name = "ctrl-break", hide = true)]
    CtrlBreak {
        /// The ID of the process that leads the group.
        pid: u32,
        /// The IDs of processes that may be on the group's console, to
        /// attach to the first that is, when the leader has exited: by
        /// default the leader.
        #[arg(long)]
        console: Vec<u32>,
    },
    /// Internal: sends the telemetry events a client command handed it, so
    /// that the command need not wait for them. Started by the CLI; not
    /// intended to be invoked directly.
    #[command(name = "telemetry-courier", hide = true)]
    TelemetryCourier {
        /// The events, as JSON.
        events: String,
    },
    /// Search and read the published Encore v2 documentation
    #[command(subcommand)]
    Docs(docs::Commands),
    /// Explain an Encore error code
    ///
    /// Prints a detailed offline explanation for an Encore error code (e.g.
    /// ENC0005), similar to `rustc --explain`.
    Explain {
        /// The error code to explain, e.g. ENC0005.
        code: String,
        /// Show the explanation tailored to this language.
        #[arg(long, value_enum, default_value_t = ExplainLang::TypeScript)]
        lang: ExplainLang,
    },
    /// Create and initialize Encore apps
    #[command(subcommand)]
    App(app::AppCommands),
    /// Install LLM instruction files for an existing app
    #[command(subcommand)]
    LlmRules(app::llm_rules::Commands),
    /// Authenticate with the Encore Platform
    #[command(subcommand)]
    Auth(auth::AuthCommands),
    /// Generate shell tab completions
    #[command(subcommand)]
    Completion(CompletionCommands),
    /// Deploy to the Encore Platform and inspect rollouts
    ///
    /// Trigger deployments, list deployment history, stream rollout logs, and
    /// wait for deployments to finish.
    #[command(subcommand, alias = "deploys")]
    Deploy(deploy::DeployCommands),
    /// List environments on the Encore Platform
    ///
    /// Inspect the app's environments on the Encore Platform (the names passed to
    /// `--env` in `encore logs`, `encore deploy`, and `encore postgres`).
    #[command(subcommand)]
    Env(envs::EnvCommands),
    /// Connect this app to the Encore Platform
    ///
    /// Link this app to the Encore Platform and connect to its environments'
    /// Kubernetes clusters. Use `encore deploy` for deployments and
    /// `encore logs --env` for deployed environment logs.
    #[command(subcommand, name = "platform", visible_alias = "cloud")]
    Cloud(platform::PlatformCommands),
    /// `encore platform kubernetes`, by Encore v1's name for it: the kubeconfigs
    /// Encore v1's `encore kubernetes configure` wrote run `encore kubernetes
    /// exec-credentials`.
    #[command(subcommand, alias = "k8s", hide = true)]
    Kubernetes(platform::kubernetes::KubernetesCommands),
    /// Manage secrets
    #[command(subcommand, alias = "secrets")]
    Secret(secret::SecretCommands),
    /// Manage config values
    ///
    /// Inspect resolved application config values for an environment, view
    /// config schemas, and validate config files.
    #[command(subcommand, alias = "configs")]
    Config(config::ConfigCommands),
    /// Check the app against its policies
    ///
    /// Validate the app against policies configured in `encore.app.json` and
    /// domain `encore.domain.json` files, list active policies, or evaluate an
    /// expression.
    #[command(subcommand, alias = "policies")]
    Policy(policy::PolicyCommands),
    /// Manage services
    ///
    /// List services in the app, search and inspect templates, or add a new service.
    #[command(subcommand, alias = "services")]
    Service(service::ServiceCommands),
    /// Manage Encore's optional components
    ///
    /// List, install, and remove optional components managed separately from
    /// the CLI (such as local Postgres and extensions, language runtimes,
    /// container build binaries, and browser tooling).
    #[command(subcommand, alias = "components")]
    Component(components::cli::ComponentCommands),
    /// Manage Encore settings
    #[command(subcommand)]
    Settings(settings::SettingsCommands),
    /// Run a command on Encore v1, installing it if needed
    ///
    /// Runs `encore <args>` with Encore v1's CLI, for what this CLI doesn't
    /// hand to Encore v1 on its own: its commands outside an Encore v1 app
    /// (`encore v1 app clone`, `encore v1 daemon`, …). `encore v1 --help`
    /// lists them.
    #[command(
        name = "v1",
        disable_help_flag = true,
        override_usage = "encore v1 [ARGS]..."
    )]
    V1 {
        /// Encore v1's command line
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Show telemetry status
    Telemetry(telemetry::TelemetryArgs),
    /// Manage Postgres databases
    #[command(subcommand, alias = "db")]
    Postgres(PostgresCommands),
    /// Manage ClickHouse databases
    ///
    /// Open a shell, print connection strings, or reset the app's local
    /// ClickHouse databases.
    #[command(subcommand, alias = "ch")]
    Clickhouse(clickhouse::ClickHouseCommands),
    /// Inspect traces
    #[command(subcommand)]
    Trace(TraceCommands),
    /// Inspect metrics
    ///
    /// Inspect metrics reported by the app's services over the last hour.
    #[command(subcommand)]
    Metrics(MetricsCommands),
    /// Manage object storage
    #[command(subcommand)]
    Object(ObjectCommands),
    /// Manage Pub/Sub
    ///
    /// Inspect and manage local Pub/Sub topics and subscriptions: view pending
    /// messages and history, pause or resume delivery, discard messages, and
    /// retry dead-letter messages.
    #[command(subcommand, name = "pubsub")]
    PubSub(pubsub::PubSubCommands),
    /// Trigger cron jobs
    ///
    /// Trigger one of the application's cron jobs immediately. Locally, cron
    /// jobs run on schedule only while a session is open and when configured
    /// with `run_in.local`.
    #[command(subcommand)]
    Cron(cron::CronCommands),
    /// Inspect worktrees
    ///
    /// Inspect the app's tracked git worktrees and Jujutsu workspaces.
    #[command(subcommand)]
    Worktree(WorktreeCommands),
    /// Manage infrastructure namespaces
    ///
    /// Manage the app's local infrastructure namespaces, which isolate local
    /// data per workspace. New namespaces start as a copy of the `default`
    /// namespace.
    #[command(subcommand, visible_alias = "ns")]
    Namespace(namespace::NamespaceCommands),
    /// Run your application's tests
    ///
    /// Runs tests with isolated, on-demand infrastructure provisioned per test
    /// run and cleaned up on exit.
    ///
    /// Sets `ENCORE_TEST` and executes the given test command (e.g.
    /// `go test ./...`). If no command is given, Encore runs each service's,
    /// frontend's, and system test suite's configured `test` strategy from
    /// `encore.service.json`, `encore.frontend.json`, and `encore.systest.json`.
    Test {
        /// Service-set expression selecting which services, system test suites,
        /// and frontends to test (e.g. `users | billing`, `lang(go)`,
        /// `kind(suite)`, `kind(frontend)`). Defaults to all.
        #[arg(short, long)]
        services: Option<String>,
        /// Maximum number of services to test in parallel. Defaults to the
        /// `test.concurrency` setting, or the number of available CPUs.
        #[arg(short, long)]
        concurrency: Option<usize>,
        /// Redact sensitive values in local traces, matching deployed
        /// environments.
        #[arg(long)]
        redact: bool,
        /// Write per-service JUnit XML reports and a `manifest.json` summary
        /// under DIR. Cannot be combined with an explicit test command.
        #[arg(long, value_name = "DIR", conflicts_with = "args")]
        report_dir: Option<PathBuf>,
        /// Collect line coverage and merge all services into `coverage.lcov`
        /// inside the report directory.
        #[arg(long, requires = "report_dir")]
        coverage: bool,
        /// Pass, rather than fail, when none of the selected services,
        /// frontends, and system test suites has a test command (a
        /// TypeScript service without a `test` script in its
        /// `package.json`). A selection that matches nothing still fails.
        #[arg(long)]
        pass_with_no_tests: bool,
        /// Test command and arguments to run (e.g. `go test ./...`). Omit to
        /// use each service's configured `test` strategy.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a command against your local app
    ///
    /// Sets `ENCORE_EXEC` and replaces this process with the given command,
    /// preserving the TTY and exit code. The Encore runtime connects to the
    /// daemon, opening the app's local run if `encore run` is not already
    /// running. The command can call any of the app's services (which start on
    /// demand) and shares the run's databases, object storage, Pub/Sub, and
    /// Redis, so services see what it writes and handle what it publishes.
    /// Useful for one-off scripts, database seeds, and REPLs (e.g.
    /// `encore exec node scripts/seed.ts`).
    Exec {
        /// Redact sensitive values in local traces, matching deployed
        /// environments.
        #[arg(long)]
        redact: bool,
        /// The command to run and its arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Generate code for your application
    #[command(subcommand)]
    Gen(GenCommands),
    /// A collection of debug commands.
    #[command(subcommand, hide = true)]
    Debug(DebugCommands),
}

#[derive(Subcommand)]
enum CompletionCommands {
    /// Print a Bash completion script to stdout
    Bash,
    /// Print a Fish completion script to stdout
    Fish,
    /// Print a PowerShell completion script to stdout
    #[command(name = "powershell")]
    PowerShell,
    /// Print a Zsh completion script to stdout
    Zsh,
}

/// Use the name the user invoked, not the target of a channel symlink.
fn cli_name(executable: &std::ffi::OsStr) -> &'static str {
    match Path::new(executable)
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some("encore-alpha") => "encore-alpha",
        Some("encore-beta") => "encore-beta",
        Some("encore-nightly") => "encore-nightly",
        _ => "encore",
    }
}

impl CompletionCommands {
    fn script(self, executable: &std::ffi::OsStr) -> Vec<u8> {
        use clap::CommandFactory;
        use clap_complete::Shell;

        let shell = match self {
            Self::Bash => Shell::Bash,
            Self::Fish => Shell::Fish,
            Self::PowerShell => Shell::PowerShell,
            Self::Zsh => Shell::Zsh,
        };
        let name = cli_name(executable);

        // Clap's Bash generator computes mismatched subcommand paths when
        // the binary name contains a hyphen. Rename only the registration.
        let bash_alias = shell == Shell::Bash && name != "encore";
        let generator_name = if bash_alias { "encore" } else { name };
        let mut cmd = completion_command(&Cli::command()).name(generator_name);
        let mut script = Vec::new();
        clap_complete::generate(shell, &mut cmd, generator_name, &mut script);
        if bash_alias {
            let script = String::from_utf8(script).expect("clap generates UTF-8");
            script
                .replace("_encore() {", &format!("_{name}() {{"))
                .replace("complete -F _encore ", &format!("complete -F _{name} "))
                .replace("-o default encore\n", &format!("-o default {name}\n"))
                .into_bytes()
        } else {
            script
        }
    }
}

// The static generators include hidden items unless given a public-only tree.
fn completion_command(command: &clap::Command) -> clap::Command {
    let args = || command.get_arguments().filter(|arg| !arg.is_hide_set());
    let groups = command.get_groups().map(|group| {
        clap::ArgGroup::new(group.get_id().clone())
            .args(
                group
                    .get_args()
                    .filter(|id| args().any(|arg| arg.get_id() == *id))
                    .cloned(),
            )
            .multiple(group.clone().is_multiple())
    });
    let mut public = clap::Command::new(command.get_name().to_owned())
        .visible_aliases(command.get_visible_aliases().map(str::to_owned))
        .args(args().cloned())
        .groups(groups)
        .disable_help_flag(command.is_disable_help_flag_set())
        .disable_help_subcommand(command.is_disable_help_subcommand_set())
        .disable_version_flag(command.is_disable_version_flag_set())
        .subcommands(
            command
                .get_subcommands()
                .filter(|sub| !sub.is_hide_set())
                .map(completion_command),
        );
    if let Some(about) = command.get_about() {
        public = public.about(about.clone());
    }
    if let Some(version) = command.get_version() {
        public = public.version(version.to_owned());
    }
    public
}

/// Where the gateways a build's static frontends call are reached, in the
/// environment the build is for: each frontend is given the URL of each
/// gateway in its `gateways` as `ENCORE_GATEWAY_URL_<NAME>`, and under the
/// bundlers' prefixes (`VITE_`, `NEXT_PUBLIC_`, ...), under what the `.env`
/// files and `--build-env` give it.
#[derive(clap::Args, Clone, Debug, Default)]
struct GatewayUrlArgs {
    /// Every gateway's URL, with `{gateway}` for its name:
    /// `https://{gateway}.staging.example.com`. For a deployer.
    #[arg(
        long,
        value_name = "URL",
        env = "ENCORE_BUILD_GATEWAY_URL_TEMPLATE",
        hide_env_values = true
    )]
    gateway_url_template: Option<String>,
    /// One gateway's URL, over the template's, as `<gateway>=<url>`:
    /// a gateway reached at a URL of its own, such as a custom domain.
    /// Repeated, or comma-separated.
    #[arg(
        long = "gateway-url",
        value_name = "GATEWAY=URL",
        env = "ENCORE_BUILD_GATEWAY_URLS",
        hide_env_values = true,
        value_delimiter = ',',
        value_parser = parse_gateway_url
    )]
    gateway_urls: Vec<(String, String)>,
}

/// A `--gateway-url` value: `<gateway>=<url>`.
fn parse_gateway_url(value: &str) -> Result<(String, String), String> {
    match value.split_once('=') {
        Some((gateway, url)) if !gateway.is_empty() && !url.is_empty() => {
            Ok((gateway.to_string(), url.to_string()))
        }
        _ => Err(format!("{value:?} is not <gateway>=<url>")),
    }
}

/// The `encore build` output kinds. Each stages the selected services' release
/// layouts, then delivers them in a different form.
#[derive(Subcommand)]
enum BuildCommands {
    /// Build release folders per service
    ///
    /// Builds per-service release folders under `<output>/release/<service>/`
    /// and static frontends under `<output>/frontends/<name>/`.
    Dist {
        /// Service-set expression selecting which services to build (e.g.
        /// `users | billing`, `lang(ts)`, or `all()`). Defaults to all services.
        #[arg(short, long)]
        services: Option<String>,
        /// Output directory for build artifacts. Defaults to `dist` next to
        /// `encore.app.json`.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Maximum number of services to build in parallel. Defaults to the
        /// number of available CPUs.
        #[arg(short, long)]
        concurrency: Option<usize>,
        /// Target platform (e.g. `linux/amd64`). Defaults to `linux/<host-arch>`.
        #[arg(long)]
        platform: Option<String>,
        /// Write build metadata for deployers (`meta`, `repo_info`,
        /// `build_info`, and `migrations/<database>/`) into DIR.
        #[arg(long, value_name = "DIR")]
        metadata_out: Option<PathBuf>,
        /// Output directory for static frontends (`<DIR>/<name>/`). Defaults to
        /// `<output>/frontends`.
        #[arg(long, value_name = "DIR")]
        frontends_out: Option<PathBuf>,
        /// Static frontends to build by name (comma-separated or repeated).
        /// Defaults to all frontends.
        #[arg(long, value_delimiter = ',', value_name = "NAMES")]
        frontends: Vec<String>,
        /// Skip building frontends.
        #[arg(long, conflicts_with_all = ["frontends", "frontends_out"])]
        no_frontends: bool,
        /// TOML file of extra build-time environment variables for services and
        /// static frontends, overriding `.env` files. Use `[all]` for shared
        /// variables and `[<name>]` for per-target overrides. Values are not
        /// persisted to images, build caches, or metadata.
        #[arg(long, value_name = "FILE")]
        build_env: Option<PathBuf>,
        #[command(flatten)]
        gateway_urls: GatewayUrlArgs,
        /// Optional runtime integrations to compile in: `all`, `none`, or a
        /// comma-separated list of `category:name` (e.g. `cloud:aws,cloud:gcp`).
        /// Omitting unused integrations speeds up builds. Defaults to
        /// `build.include` (or `all`).
        #[arg(long = "include", value_delimiter = ',', value_name = "INTEGRATIONS")]
        integrations: Vec<String>,
        /// Progress output mode: `auto` (TUI on a terminal, else plain), `tui`,
        /// or `plain`.
        #[arg(long, value_enum, default_value_t = UiMode::Auto)]
        ui: UiMode,
    },
    /// Build OCI image layouts per service
    ///
    /// Builds an OCI image layout for each service and writes it to disk.
    Oci {
        /// Service-set expression selecting which services to build.
        #[arg(short, long)]
        services: Option<String>,
        /// Directory to write image layouts into (`<output>/<name>/`). Defaults
        /// to `<dist>/images`.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Image reference to record for each layout; may include the `{name}`
        /// placeholder.
        #[arg(long)]
        tag: Option<String>,
        /// Maximum number of images to build in parallel.
        #[arg(short, long)]
        concurrency: Option<usize>,
        /// Target platform (e.g. `linux/amd64`). Defaults to `linux/<host-arch>`.
        #[arg(long)]
        platform: Option<String>,
        /// Path to the image-groups config file. Defaults to `encore.build.toml`
        /// if present.
        #[arg(long)]
        build_config: Option<PathBuf>,
        /// Ignore `encore.build.toml` and group selected services that share a
        /// base image into a single image named after the base.
        #[arg(long, conflicts_with = "build_config")]
        group_by_base_image: bool,
        /// Write build metadata for deployers (`meta`, `repo_info`,
        /// `build_info`, and `migrations/<database>/`) into DIR. Image layers
        /// are recorded only with `--native`.
        #[arg(long, value_name = "DIR")]
        metadata_out: Option<PathBuf>,
        /// Also build static frontends into `<DIR>/<name>/`. Omitted by default.
        #[arg(long, value_name = "DIR")]
        frontends_out: Option<PathBuf>,
        /// Static frontends to build by name (comma-separated or repeated).
        /// Defaults to all frontends.
        #[arg(
            long,
            value_delimiter = ',',
            value_name = "NAMES",
            requires = "frontends_out"
        )]
        frontends: Vec<String>,
        /// Assemble images natively without `docker buildx`.
        #[arg(long)]
        native: bool,
        /// TOML file of extra build-time environment variables for services and
        /// static frontends, overriding `.env` files. Use `[all]` for shared
        /// variables and `[<name>]` for per-target overrides. Values are not
        /// persisted to images, build caches, or metadata.
        #[arg(long, value_name = "FILE")]
        build_env: Option<PathBuf>,
        #[command(flatten)]
        gateway_urls: GatewayUrlArgs,
        /// Optional runtime integrations to compile in: `all`, `none`, or a
        /// comma-separated list of `category:name` (e.g. `cloud:aws,cloud:gcp`).
        /// Omitting unused integrations speeds up builds. Defaults to
        /// `build.include` (or `all`).
        #[arg(long = "include", value_delimiter = ',', value_name = "INTEGRATIONS")]
        integrations: Vec<String>,
        /// Progress output mode: `auto` (TUI on a terminal, else plain), `tui`,
        /// or `plain`.
        #[arg(long, value_enum, default_value_t = UiMode::Auto)]
        ui: UiMode,
    },
    /// Build Docker images per service
    ///
    /// Builds a Docker image for each service and loads it into the local
    /// Docker daemon (or pushes it to a registry with `--push`).
    Docker {
        /// Service-set expression selecting which services to build.
        #[arg(short, long)]
        services: Option<String>,
        /// Image reference; may include the `{name}` placeholder. Required —
        /// expanded tags must be unique when building multiple images.
        #[arg(long)]
        tag: String,
        /// Validate and embed a self-hosted infra config. Use {image} for
        /// multiple images. Environment references resolve at startup.
        /// Literal values, including secrets, will be visible in the image.
        #[arg(long = "config", value_name = "FILE")]
        infra_config: Option<PathBuf>,
        /// Push images to the registry named by `--tag` instead of loading into
        /// the local Docker daemon.
        #[arg(long)]
        push: bool,
        /// Maximum number of images to build in parallel.
        #[arg(short, long)]
        concurrency: Option<usize>,
        /// Target platform (e.g. `linux/amd64`). Defaults to `linux/<host-arch>`.
        #[arg(long)]
        platform: Option<String>,
        /// Path to the image-groups config file. Defaults to `encore.build.toml`
        /// if present.
        #[arg(long)]
        build_config: Option<PathBuf>,
        /// Ignore `encore.build.toml` and group selected services that share a
        /// base image into a single image named after the base.
        #[arg(long, conflicts_with = "build_config")]
        group_by_base_image: bool,
        /// Write build metadata for deployers (`meta`, `repo_info`,
        /// `build_info`, and `migrations/<database>/`) into DIR. Image layers
        /// are recorded only with `--native`.
        #[arg(long, value_name = "DIR")]
        metadata_out: Option<PathBuf>,
        /// Assemble images natively without `docker buildx`.
        #[arg(long)]
        native: bool,
        /// TOML file of extra build-time environment variables for services and
        /// static frontends, overriding `.env` files. Use `[all]` for shared
        /// variables and `[<name>]` for per-target overrides. Values are not
        /// persisted to images, build caches, or metadata.
        #[arg(long, value_name = "FILE")]
        build_env: Option<PathBuf>,
        #[command(flatten)]
        gateway_urls: GatewayUrlArgs,
        /// Optional runtime integrations to compile in: `all`, `none`, or a
        /// comma-separated list of `category:name` (e.g. `cloud:aws,cloud:gcp`).
        /// Omitting unused integrations speeds up builds. Defaults to
        /// `build.include` (or `all`).
        #[arg(long = "include", value_delimiter = ',', value_name = "INTEGRATIONS")]
        integrations: Vec<String>,
        /// Progress output mode: `auto` (TUI on a terminal, else plain), `tui`,
        /// or `plain`.
        #[arg(long, value_enum, default_value_t = UiMode::Auto)]
        ui: UiMode,
    },
    /// Check build readiness without compiling or running tests
    ///
    /// Validates app parsing, policies, config files, packaging and image
    /// grouping, entrypoints, dependency manifests, migrations, and git hygiene
    /// locally without compiling services or running tests.
    Check(crate::daemon::build::check::CheckArgs),
    /// Generate infra configs for self-hosted environments
    ///
    /// Generates a self-hosted infrastructure config for each image described
    /// by `encore build --metadata-out`.
    ///
    /// Each image's config lists the services its containers run and routes
    /// calls for other services via `--service-url`. Inter-container calls are
    /// signed with a shared secret read from `--auth-key-env` (set it to the
    /// same value in every container). Environment settings are generated as a
    /// skeleton; databases, caches, and topics are left for you to configure,
    /// and trace/log export remains disabled until `tracing.destination` and
    /// `logs.destination` point to OTLP receivers.
    ///
    /// Declared app configs are resolved for `--env-type` and `--env` (omitting
    /// fields that read secrets, which services load at runtime), and `.env`
    /// variables recorded at build time are included per service.
    #[command(name = "infracfg")]
    Infracfg(infra::Generate),
}

#[derive(Subcommand)]
enum GenCommands {
    /// Generate typed service clients
    ///
    /// Regenerates typed service-to-service clients under each selected
    /// service's `encore_gen` directory.
    Clients {
        /// Service-set expression selecting which consumer services to
        /// regenerate clients for (e.g. `users | billing` or `lang(go)`).
        /// Defaults to all services.
        #[arg(short, long)]
        services: Option<String>,
    },
    /// Write an OpenAPI document of the app's HTTP APIs
    ///
    /// Describes the selected services' framework endpoints and OpenAPI specs
    /// in one OpenAPI 3.1 document: as the services serve them, or with
    /// `--gateway`, only what that gateway exposes, at the paths it takes them
    /// at. GraphQL and gRPC APIs are left out. Writes JSON to stdout unless
    /// told otherwise.
    #[command(name = "openapi")]
    OpenApi {
        /// Service-set expression selecting the services to describe (e.g.
        /// `users | billing` or `lang(go)`). Defaults to all services.
        #[arg(short, long)]
        services: Option<String>,
        /// Describe the services as this gateway exposes them, rather than
        /// as they serve their APIs themselves.
        #[arg(short, long)]
        gateway: Option<String>,
        /// Write the document to this file rather than stdout. A `.yaml` or
        /// `.yml` file is written as YAML.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Write YAML rather than JSON.
        #[arg(long)]
        yaml: bool,
    },
}

#[derive(Subcommand)]
enum WorktreeCommands {
    /// List worktrees
    #[command(alias = "ls")]
    List,
    /// Resolve a worktree reference
    ///
    /// Resolves an `<app-id>#<worktree-name>` reference to its app root and
    /// infra namespace. A bare `<app-id>` resolves the `default` worktree.
    Resolve {
        /// The reference, e.g. `my-app-ab12#feature-x`.
        reference: String,
        /// Print only the resolved app root (useful for `cd "$(...)"`).
        #[arg(long)]
        root: bool,
    },
}

#[derive(Subcommand)]
enum TraceCommands {
    /// List recent traces
    #[command(name = "list", alias = "ls")]
    List {
        /// Maximum number of traces to show.
        #[arg(short, long, default_value_t = 50)]
        limit: u32,
        /// Infra namespace to query (defaults to the workspace's namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// List traces from the app's system test session instead of the main
        /// session.
        #[arg(long)]
        test: bool,
    },
    /// Print a trace
    Get {
        /// Include hidden Encore runtime spans and logs.
        #[arg(long)]
        include_internal: bool,
        /// Trace ID (32 hex characters), as shown by `encore trace list`.
        trace_id: String,
        /// Infra namespace to query (defaults to the workspace's namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// Read a trace from the app's system test session instead of the main
        /// session.
        #[arg(long)]
        test: bool,
    },
}

#[derive(Subcommand)]
enum MetricsCommands {
    /// List recent metrics
    ///
    /// Lists app and built-in metrics reported in the last hour with summary
    /// stats over the selected time window, plus declared Encore metrics with
    /// no recorded data yet.
    #[command(name = "list", alias = "ls")]
    List {
        /// Time window for summary stats up to now (e.g. `30s`, `5m`, `1h`).
        #[arg(long, value_name = "DURATION", default_value = "5m", value_parser = run_log::parse_since)]
        since: Duration,
        /// Refresh output every INTERVAL (e.g. `200ms`, `1s`, `1m`; defaults to
        /// `5s` when no interval is given).
        #[arg(
            short,
            long,
            value_name = "INTERVAL",
            num_args = 0..=1,
            default_missing_value = "5s",
            value_parser = parse_watch_interval
        )]
        watch: Option<Duration>,
        /// Infra namespace to query (defaults to the workspace's namespace).
        #[arg(short, long)]
        namespace: Option<String>,
    },
    /// Print a metric
    ///
    /// Prints a metric's series with summary stats over the selected window.
    Get {
        /// Metric name, as shown by `encore metrics list`.
        name: String,
        /// Filter series by attribute (`key=value`, repeatable). Matches
        /// resource attributes (`service.name`, `service.instance.id`, ...),
        /// `otel.scope.name`, `otel.scope.version`, and data-point attributes.
        #[arg(long = "attr", value_name = "KEY=VALUE", value_parser = parse_attr)]
        attrs: Vec<(String, String)>,
        /// Time window for summary stats up to now (e.g. `30s`, `5m`, `1h`).
        #[arg(long, value_name = "DURATION", default_value = "5m", value_parser = run_log::parse_since)]
        since: Duration,
        /// Group series by these comma-separated attribute keys (e.g.
        /// `http.route,service.name`); an empty value aggregates all series.
        /// Defaults to grouping by `service.name`, `otel.scope.name`, and
        /// data-point attributes.
        #[arg(long, value_name = "KEYS")]
        group_by: Option<String>,
        /// Maximum number of series to show (most active first).
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Print individual data points in the window instead of summary stats.
        #[arg(long)]
        points: bool,
        /// Refresh output every INTERVAL (e.g. `200ms`, `1s`, `1m`; defaults to
        /// `5s` when no interval is given).
        #[arg(
            short,
            long,
            value_name = "INTERVAL",
            num_args = 0..=1,
            default_missing_value = "5s",
            value_parser = parse_watch_interval
        )]
        watch: Option<Duration>,
        /// Infra namespace to query (defaults to the workspace's namespace).
        #[arg(short, long)]
        namespace: Option<String>,
    },
}

/// Parses `--watch`'s interval: a whole number of `ms`, `s`, `m` or `h`,
/// not zero.
fn parse_watch_interval(s: &str) -> Result<Duration, String> {
    let interval = match s.trim().strip_suffix("ms") {
        Some(ms) => ms.parse().map(Duration::from_millis).map_err(|_| ()),
        None => run_log::parse_since(s).map_err(|_| ()),
    }
    .map_err(|()| {
        format!(
            "{s:?} is not an interval such as `200ms`, `1s` or `1m`; \
             to watch every 5s, put the metric name before --watch, \
             or give an interval as --watch=<INTERVAL>"
        )
    })?;
    if interval.is_zero() {
        return Err("the interval must be more than zero".into());
    }
    Ok(interval)
}

/// Parses `key=value`.
fn parse_attr(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .filter(|(key, _)| !key.is_empty())
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .ok_or_else(|| format!("{s:?} is not key=value"))
}

/// Which environment on Encore Cloud a database command connects to, and as
/// whom, instead of the local databases.
#[derive(clap::Args, Clone, Debug, Default)]
struct CloudDbArgs {
    /// Connect to the databases of this environment on the Encore Platform instead
    /// of the local ones: its name or its id, as the Platform Dashboard
    /// shows it. Reads only, unless --write, --admin or --superuser says
    /// otherwise.
    #[arg(short, long, value_name = "ENV")]
    env: Option<String>,
    /// With --env, connect with write privileges.
    #[arg(long, requires = "env", conflicts_with_all = ["admin", "superuser"])]
    write: bool,
    /// With --env, connect with admin privileges: schema changes too.
    #[arg(long, requires = "env", conflicts_with = "superuser")]
    admin: bool,
    /// With --env, connect as the database server's superuser.
    #[arg(long, requires = "env")]
    superuser: bool,
}

impl CloudDbArgs {
    /// The environment, and the role the request asks for there.
    fn request(&self) -> (String, v3::PostgresCloudRole) {
        let role = if self.superuser {
            v3::PostgresCloudRole::POSTGRES_CLOUD_ROLE_SUPERUSER
        } else if self.admin {
            v3::PostgresCloudRole::POSTGRES_CLOUD_ROLE_ADMIN
        } else if self.write {
            v3::PostgresCloudRole::POSTGRES_CLOUD_ROLE_WRITE
        } else {
            v3::PostgresCloudRole::POSTGRES_CLOUD_ROLE_UNSPECIFIED
        };
        (self.env.clone().unwrap_or_default(), role)
    }
}

#[derive(Subcommand)]
enum PostgresCommands {
    /// Connect to a database via psql
    ///
    /// Connects to the local database, or to a deployed environment's
    /// database when `--env` is passed (read-only by default unless `--write`,
    /// `--admin`, or `--superuser` is specified).
    Shell {
        /// Encore name of the database to connect to.
        #[arg(short, long)]
        database: String,
        /// Connect to the shadow database (an empty database Encore never
        /// migrates, used by tools like Prisma Migrate).
        #[arg(long, conflicts_with = "env")]
        shadow: bool,
        /// Infra namespace to use (defaults to the workspace's namespace).
        #[arg(short, long, conflicts_with = "env")]
        namespace: Option<String>,
        #[command(flatten)]
        cloud: CloudDbArgs,
    },
    /// Print a database connection string
    ///
    /// Prints a connection string for the local database. With `--env`,
    /// connects to the deployed environment's database through the local Encore daemon
    /// using a temporary password; the proxy closes after 10 minutes of
    /// inactivity.
    #[command(name = "conn-uri")]
    ConnUri {
        /// Encore name of the database to connect to.
        #[arg(short, long)]
        database: String,
        /// Return the shadow database connection string (an empty database
        /// Encore never migrates, used by tools like Prisma Migrate).
        #[arg(long, conflicts_with = "env")]
        shadow: bool,
        /// Infra namespace to use (defaults to the workspace's namespace).
        #[arg(short, long, conflicts_with = "env")]
        namespace: Option<String>,
        #[command(flatten)]
        cloud: CloudDbArgs,
    },
    /// Run a local proxy to the databases
    ///
    /// Starts a local TCP proxy forwarding to the app's databases so any
    /// Postgres client can connect via `postgresql://localhost:<port>/<db>`.
    /// With `--env`, forwards to that deployed environment's databases
    /// instead.
    Proxy {
        /// Local TCP port to listen on (0 assigns an available port).
        #[arg(short, long, default_value_t = 0)]
        port: i32,
        /// Infra namespace to use (defaults to the workspace's namespace).
        #[arg(short, long, conflicts_with = "env")]
        namespace: Option<String>,
        #[command(flatten)]
        cloud: CloudDbArgs,
    },
    /// Run database migrations
    ///
    /// Runs schema migrations for a database. Specify exactly one of `--up`,
    /// `--down`, `--to`, or `--set`.
    Migrate {
        /// Encore name of the database to migrate.
        #[arg(short, long)]
        database: String,
        /// Infra namespace to use (defaults to the workspace's namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// Apply all pending migrations, or up to N migrations (`--up=N`).
        #[arg(long, value_name = "N", num_args = 0..=1, require_equals = true)]
        up: Option<Option<u64>>,
        /// Revert all applied migrations, or up to N migrations (`--down=N`).
        #[arg(long, value_name = "N", num_args = 0..=1, require_equals = true)]
        down: Option<Option<u64>>,
        /// Migrate up or down to schema version N.
        #[arg(long, value_name = "N")]
        to: Option<u64>,
        /// Set the recorded schema version to N without running migrations.
        #[arg(long, value_name = "N")]
        set: Option<i64>,
    },
    /// Print a database's schema version
    Version {
        /// Encore name of the database to inspect.
        #[arg(short, long)]
        database: String,
        /// Infra namespace to use (defaults to the workspace's namespace).
        #[arg(short, long)]
        namespace: Option<String>,
    },
    /// List databases
    #[command(alias = "ls")]
    List,
    /// Run a SQL query
    Query {
        /// Encore name of the database to query.
        #[arg(short, long)]
        database: String,
        /// Infra namespace to use (defaults to the workspace's namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// SQL query to execute.
        query: String,
    },
    /// Reset local databases
    ///
    /// Drops and recreates local databases from their migrations, discarding
    /// all existing data.
    // Grouped rather than paired with `conflicts_with`, so naming nothing at
    // all is answered with both ways to say what to reset.
    #[command(group = clap::ArgGroup::new("targets").required(true))]
    Reset {
        /// Encore name of a database to reset (repeatable).
        #[arg(short, long, group = "targets")]
        database: Vec<String>,
        /// Reset all databases declared by the application.
        #[arg(long, group = "targets")]
        all: bool,
        /// Infra namespace to use (defaults to the workspace's namespace).
        #[arg(short, long)]
        namespace: Option<String>,
    },
    /// Upgrade local databases to this Encore Postgres version
    ///
    /// Upgrades a Postgres cluster created by an older Encore Postgres version
    /// by dumping its databases and roles and restoring them into a fresh
    /// cluster on the current version. Stops the app's session first.
    Upgrade {
        /// Infra namespace whose cluster to upgrade (defaults to the
        /// workspace's namespace).
        #[arg(short, long)]
        namespace: Option<String>,
    },
}

/// `encore run`: attaches to the workspace's session, or opens one, when no
/// subcommand is given.
#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct RunCommand {
    #[command(subcommand)]
    command: Option<RunSubcommand>,
    #[command(flatten)]
    run: RunArgs,
}

#[derive(Subcommand)]
enum RunSubcommand {
    /// Replace the current session with a new one
    ///
    /// Stops any existing session for this workspace, starts a new one using
    /// this shell's environment and flags, and attaches to it. In-memory state
    /// (in-flight Pub/Sub messages, caches) is cleared, while database data is
    /// preserved. Other attached clients are detached.
    New(RunArgs),
    /// Attach to an open session
    ///
    /// Attaches to this workspace's session, or to another session by workspace
    /// ref (`shop`, `shop#pr-123`) or session ID (`s-4f2a9c`). Fails if no
    /// matching session is open.
    Attach {
        /// Session ID (`s-4f2a9c`) or workspace ref (`shop`, `shop#pr-123`).
        /// Defaults to the current workspace.
        #[arg(value_name = "REF")]
        target: Option<String>,
        #[command(flatten)]
        client: ClientArgs,
    },
    /// List open sessions
    ///
    /// Lists all sessions currently open in the daemon, including app,
    /// workspace, infra namespace, app port, and running services/frontends.
    #[command(alias = "ls")]
    List {
        /// Print sessions as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop a session
    ///
    /// Stops a session along with its services, frontends, emulators,
    /// listeners, and managed Postgres cluster. Database data is preserved;
    /// in-memory Pub/Sub and cache state is cleared. The next command that
    /// needs the app opens a new session.
    ///
    /// Also stops the workspace's test session and the test Postgres cluster
    /// that `encore test` keeps running between runs (unless a test run is
    /// currently using it). The next `encore test` starts it again.
    Stop {
        /// Session ID (`s-4f2a9c`) or workspace ref (`shop`, `shop#pr-123`).
        /// Defaults to the current workspace.
        #[arg(value_name = "REF")]
        target: Option<String>,
    },
}

/// What `encore run` and `encore run new` take: how to show the session, and
/// where one they open listens.
#[derive(clap::Args, Clone)]
struct RunArgs {
    /// Start in the background and return to the shell. Use `encore run`
    /// to see live activity and `encore run stop` to stop the app.
    #[arg(short = 'd', long, conflicts_with_all = ["json", "ui"])]
    background: bool,
    #[command(flatten)]
    client: ClientArgs,
    /// Listen address for the session's app port when opening a new session:
    /// a host (`0.0.0.0`) or `host:port` (`0.0.0.0:4000`), overriding
    /// `run.listen`. A port specified here takes precedence over `--port`.
    ///
    /// Sessions keep their app port until stopped. Passing `--listen` when a
    /// session is already open on a different address fails; use
    /// `encore run new` to replace it.
    #[arg(long, value_name = "ADDR", value_delimiter = ',')]
    listen: Vec<String>,
    /// App port to bind when opening a new session (see `--listen`). If
    /// omitted, reuses the workspace's previous port if free, then
    /// `run.listen` (default 4000), then the next available port above it.
    #[arg(short, long, value_name = "PORT", value_delimiter = ',')]
    port: Vec<String>,
    /// Redact sensitive values in local traces, matching deployed
    /// environments. Applies when opening a session or starting its first
    /// service.
    #[arg(long)]
    redact: bool,
}

/// How a run attached to is shown, and what it keeps up.
#[derive(clap::Args, Clone)]
struct ClientArgs {
    /// Service-set expression selecting which services to start and keep
    /// running while attached (e.g. `users | billing`, `lang(ts)`, `all()`).
    /// Unselected services start on demand and wind down when idle.
    #[arg(short, long)]
    services: Option<String>,
    /// Watch source files and rebuild affected services on change. Defaults to
    /// `run.watch` (true if unset). Pass `--watch=false` to disable automatic
    /// rebuilds (modified services stay running as stale until rebuilt).
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    watch: Option<bool>,
    /// Output mode: `auto` (TUI on a terminal, else plain), `tui`, or `plain`.
    #[arg(long, value_enum, default_value_t = UiMode::Auto)]
    ui: UiMode,
    /// Emit structured NDJSON records instead of formatted text, grouped by
    /// entry (requests, startups, reloads).
    #[arg(long, conflicts_with = "ui")]
    json: bool,
}

#[derive(Subcommand)]
enum McpCommands {
    /// Sign in to Encore Cloud MCP or review and change its permissions
    Login,
    /// List MCP clients that have connected to your apps
    ///
    /// Lists MCP clients seen on this machine, along with the workspace they
    /// used and when they were first and last seen.
    #[command(aliases = ["ls", "clients"])]
    List {
        /// Print clients as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Serves the daemon's MCP server at URL on stdin and stdout, for a client
    /// that can only start one: what `encore migrate` gives an agent without
    /// MCP over HTTP.
    #[command(hide = true)]
    Stdio {
        /// The endpoint, e.g. http://127.0.0.1:9400/mcp.
        url: String,
    },
}

#[derive(Subcommand)]
enum ObjectCommands {
    /// List buckets
    #[command(name = "list-buckets")]
    ListBuckets {
        /// The infra namespace whose stored data to report usage for (defaults
        /// to the app's automatically-derived namespace).
        #[arg(short, long)]
        namespace: Option<String>,
    },
    /// List objects in a bucket
    #[command(alias = "ls")]
    List {
        /// The Encore name of the bucket to list.
        #[arg(short, long)]
        bucket: String,
        /// The infra namespace whose cluster to use (defaults to the app's
        /// automatically-derived namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// Only list objects whose key starts with this prefix.
        #[arg(short, long)]
        prefix: Option<String>,
        /// The maximum number of objects to list (0 means no limit).
        #[arg(short, long, default_value_t = 0)]
        limit: u64,
        /// List every object instead of rolling keys up into folders.
        #[arg(short, long)]
        recursive: bool,
    },
    /// Show object metadata
    Stat {
        /// The Encore name of the bucket holding the object.
        #[arg(short, long)]
        bucket: String,
        /// The infra namespace whose cluster to use (defaults to the app's
        /// automatically-derived namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// The object key to inspect.
        key: String,
    },
    /// Print an object to stdout
    Cat {
        /// The Encore name of the bucket holding the object.
        #[arg(short, long)]
        bucket: String,
        /// The infra namespace whose cluster to use (defaults to the app's
        /// automatically-derived namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// The object key to read.
        key: String,
    },
    /// Download an object
    Download {
        /// The Encore name of the bucket holding the object.
        #[arg(short, long)]
        bucket: String,
        /// The infra namespace whose cluster to use (defaults to the app's
        /// automatically-derived namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// The object key to download.
        key: String,
        /// The destination path. A directory receives a file named after the
        /// key; omitting it writes the key's base name to the current directory.
        dest: Option<PathBuf>,
    },
    /// Upload a file
    Upload {
        /// The Encore name of the bucket to upload to.
        #[arg(short, long)]
        bucket: String,
        /// The infra namespace whose cluster to use (defaults to the app's
        /// automatically-derived namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// The local file to upload.
        src: PathBuf,
        /// The destination object key (defaults to the source file's base name).
        key: Option<String>,
    },
    /// Delete objects
    Rm {
        /// The Encore name of the bucket to delete from.
        #[arg(short, long)]
        bucket: String,
        /// The infra namespace whose cluster to use (defaults to the app's
        /// automatically-derived namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// The object key to delete. Omit when deleting by `--prefix` or, with
        /// `--recursive`, every object in the bucket.
        key: Option<String>,
        /// Delete every object whose key starts with this prefix.
        #[arg(short, long)]
        prefix: Option<String>,
        /// Permit deleting more than one object (required to clear a whole
        /// bucket).
        #[arg(short, long)]
        recursive: bool,
    },
    /// Show bucket storage usage
    Du {
        /// The Encore name of the bucket to measure.
        #[arg(short, long)]
        bucket: String,
        /// The infra namespace whose cluster to use (defaults to the app's
        /// automatically-derived namespace).
        #[arg(short, long)]
        namespace: Option<String>,
        /// Only measure objects whose key starts with this prefix.
        #[arg(short, long)]
        prefix: Option<String>,
    },
}

#[derive(Subcommand)]
enum DebugCommands {
    /// Parse the application and output its metadata to stdout
    Meta {
        /// Output format.
        #[arg(short, long, value_enum, default_value_t = MetaFormat::Proto)]
        format: MetaFormat,
    },
}

/// How `encore build` renders its progress.
#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum UiMode {
    /// The interactive TUI on a terminal, plain output otherwise.
    #[default]
    Auto,
    /// The full-screen TUI (collapsible per-service logs). Falls back to plain
    /// with a warning when stdout/stdin aren't a terminal.
    Tui,
    /// Plain line-by-line output (no TUI).
    Plain,
}

/// The output format for `debug meta`.
#[derive(Clone, Copy, Debug, ValueEnum)]
enum MetaFormat {
    /// Binary-encoded `encore.parser.meta.v2.Data` proto.
    Proto,
    /// protojson-encoded `encore.parser.meta.v2.Data`.
    Json,
}

/// The language passed to `encore explain --lang`. Mirrors [`Lang`], but is a
/// CLI-facing `ValueEnum` so clap validates the flag and lists the choices.
#[derive(Clone, Copy, Debug, ValueEnum)]
enum ExplainLang {
    #[value(name = "ts", alias = "typescript")]
    TypeScript,
    Go,
}

impl From<ExplainLang> for Lang {
    fn from(lang: ExplainLang) -> Self {
        match lang {
            ExplainLang::TypeScript => Lang::TypeScript,
            ExplainLang::Go => Lang::Go,
        }
    }
}

// The daemon is long-lived and allocates on many threads. On Linux, glibc's
// malloc keeps an arena per thread that it rarely hands back to the OS: freed
// memory stays fragmented across arenas, and the daemon's resident size only
// grows. mimalloc returns freed pages after a short delay, and is the
// allocator the supervisor and gateway use. On macOS it parses with about 30%
// less CPU than the system allocator, at the cost of keeping 40-100 MB more
// at rest. Windows keeps its own allocator: mimalloc has not been measured
// there.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    // `aws-lc-rs`, for dependencies that build TLS configurations without
    // naming a provider: rustls cannot pick one when `ring` is compiled in
    // too. See DEVELOPING.md.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("no rustls provider is installed before main");
    // The components built with this CLI are versioned with its release.
    if *version::RELEASE_CHANNEL != version::ReleaseChannel::Dev {
        encore_lib::components::set_release_tag(&version::RELEASE_TAG);
    }
    // Wrapped rather than returning `anyhow::Result` from `main`, because Rust's
    // own reporting for that prints the error and its causes but has nowhere to
    // put a hint — and the hint is the part that says what to do next.
    if let Err(err) = run_cli() {
        report::fail_anyhow(&err);
    }
    telemetry::flush();
}

/// Exits with `code`, after giving the telemetry sent so far a moment to
/// arrive.
///
/// The way out of the process for everything but `main` returning, since
/// `std::process::exit` would drop undelivered events with the thread sending
/// them.
pub(crate) fn exit(code: i32) -> ! {
    telemetry::flush();
    std::process::exit(code);
}

fn run_cli() -> anyhow::Result<()> {
    // Before anything resolves a path: a development checkout points at its own
    // toolchain, runtimes and SDK through `.env.local`, and the environment is
    // process state, so a later load would leave some readers seeing it and
    // some not. A no-op for an installed Encore, which has no such file.
    encore_lib::devenv::load();

    // Before parsing: an Encore v1 app's commands are Encore v1's, with
    // arguments of their own.
    v1::run_if_v1_app()?;

    let mut cmd = cli_command();
    let cli = <Cli as clap::FromArgMatches>::from_arg_matches(&cmd.get_matches_mut())
        .map_err(|err| err.format(&mut cmd))
        .unwrap_or_else(|err| err.exit());
    restore_default_sigpipe(&cli.command);
    start_telemetry(&cli.command);
    match cli.command {
        Commands::Daemon { foreground } => run_daemon(foreground),
        Commands::Run(cmd) => match cmd.command {
            None => {
                agent_hint::print("run");
                exit(run_run(Attaching::Workspace(cmd.run))?)
            }
            Some(RunSubcommand::New(args)) => {
                agent_hint::print("run new");
                exit(run_run(Attaching::New(args))?)
            }
            Some(RunSubcommand::Attach { target, client }) => {
                agent_hint::print("run attach");
                exit(run_run(Attaching::Open { target, client })?)
            }
            Some(RunSubcommand::List { json }) => list_sessions(json),
            Some(RunSubcommand::Stop { target }) => run_stop(target),
        },
        Commands::Logs {
            json,
            env: Some(env),
            quiet,
            ..
        } => platform::logs::run(platform::logs::Logs {
            env: Some(env),
            json,
            quiet,
        }),
        Commands::Logs {
            entry,
            errors,
            svc,
            since,
            session,
            json,
            all,
            include_internal,
            env: None,
            quiet: _,
        } => {
            let query = run_log::Query {
                entry,
                errors,
                service: svc,
                text: None,
                since,
                session,
                json,
                dated: false,
                all,
                hide_internal: !include_internal,
            };
            let events = stored_session(query.session)?;
            let stdout = std::io::stdout();
            let printed = run_log::print(
                &events,
                &query,
                &mut stdout.lock(),
                term::colors_enabled_stdout(),
            );
            // A reader that stopped listening (`| head`) is not an error.
            match printed {
                Err(err)
                    if err
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe) =>
                {
                    Ok(())
                }
                other => other,
            }
        }
        Commands::Status { json } => run_status(json),
        Commands::Migrate(args) => migrate::run(args),
        Commands::Dashboard => dashboard::run(),
        Commands::Mcp { command } => run_mcp(command),
        Commands::Check {
            spec,
            timeout,
            gateway,
            service,
        } => {
            agent_hint::print("check");
            let code = check::run(spec, timeout, gateway, service)?;
            exit(code);
        }
        Commands::Build(BuildCommands::Infracfg(args)) => infra::run(args),
        Commands::Build(BuildCommands::Check(args)) => {
            let code = crate::daemon::build::check::run_cli(args)?;
            exit(code);
        }
        Commands::Build(cmd) => {
            let mut status = ProgramStatus::start("Building");
            let code = run_build(cmd, &mut status).inspect_err(|_| status.error("Build failed"))?;
            exit(code);
        }
        Commands::Version { command: None } => run_version(),
        Commands::Version {
            command: Some(VersionCommands::Upgrade),
        } => upgrade::run(),
        Commands::ServeStub => runtime()?.block_on(crate::daemon::run::serve_stub()),
        Commands::DaemonGuard { dir } => run_daemon_guard(&dir),
        Commands::CtrlBreak { pid, console } => run_ctrl_break(pid, console),
        Commands::TelemetryCourier { events } => {
            telemetry::run_courier(&events);
            Ok(())
        }
        Commands::Docs(cmd) => runtime()?.block_on(docs::run(cmd)),
        Commands::Explain { code, lang } => run_explain(&code, lang),
        Commands::App(cmd) => app::run(cmd),
        Commands::LlmRules(cmd) => app::llm_rules::run(cmd),
        Commands::Auth(cmd) => auth::run(cmd),
        Commands::Completion(cmd) => std::io::stdout()
            .lock()
            .write_all(&cmd.script(&std::env::args_os().next().unwrap_or_default()))
            .context("write completion script"),
        Commands::Deploy(cmd) => deploy::run(cmd),
        Commands::Env(cmd) => envs::run(cmd),
        Commands::Cloud(cmd) => platform::run(cmd),
        Commands::Kubernetes(command) => {
            platform::run(platform::PlatformCommands::Kubernetes { command })
        }
        Commands::Secret(cmd) => secret::run(cmd),
        Commands::Config(cmd) => config::run(cmd),
        Commands::Policy(cmd) => policy::run(cmd),
        Commands::Service(cmd) => service::run(cmd),
        Commands::Component(cmd) => components::cli::run(cmd),
        Commands::Settings(cmd) => settings::run(cmd),
        Commands::V1 { args } => v1::run(args),
        Commands::Telemetry(args) => telemetry::run(args),
        Commands::Postgres(cmd) => run_postgres(cmd),
        Commands::Clickhouse(cmd) => clickhouse::run(cmd),
        Commands::Trace(cmd) => run_trace(cmd),
        Commands::Metrics(cmd) => run_metrics(cmd),
        Commands::Object(cmd) => run_objects(cmd),
        Commands::PubSub(cmd) => pubsub::run(cmd),
        Commands::Cron(cmd) => cron::run(cmd),
        Commands::Worktree(cmd) => run_worktree(cmd),
        Commands::Namespace(cmd) => namespace::run(cmd),
        Commands::Test {
            services,
            concurrency,
            redact,
            report_dir,
            coverage,
            pass_with_no_tests,
            args,
        } => {
            agent_hint::print("test");
            let mut status = ProgramStatus::for_terminal();
            let result = interruptible(status.is_active(), async {
                status.working("Testing");
                let reporting = report_dir
                    .map(|dir| test_report::ReportArgs::new(&dir, coverage))
                    .transpose()?;
                run_test(
                    services,
                    concurrency,
                    args,
                    redact,
                    reporting,
                    pass_with_no_tests,
                    status.is_active(),
                )
                .await
            });
            match result {
                Ok(0) => status.done("Testing complete"),
                Ok(130) => status.idle("Tests cancelled"),
                #[cfg(windows)]
                Ok(code) if code as u32 == 0xc000013a => status.idle("Tests cancelled"), // STATUS_CONTROL_C_EXIT
                _ => status.error("Tests failed"),
            }
            exit(result?);
        }
        Commands::GoTestReport {
            service,
            junit,
            coverprofile,
            lcov,
            command,
        } => {
            let status = test_report::go::run(&test_report::go::GoReportArgs {
                service,
                junit,
                coverage: coverprofile.zip(lcov),
                command,
            })?;
            exit(exit_code(status));
        }
        Commands::CargoBuild { out, bin, args } => {
            exit(cargo_build::run(&cargo_build::CargoBuildArgs {
                out,
                bin,
                args,
            })?);
        }
        Commands::Exec { redact, args } => run_exec(args, redact),
        Commands::Gen(GenCommands::Clients { services }) => {
            let code = run_gen_clients(services)?;
            exit(code);
        }
        Commands::Gen(GenCommands::OpenApi {
            services,
            gateway,
            output,
            yaml,
        }) => {
            let code = run_gen_openapi(services, gateway, output, yaml)?;
            exit(code);
        }
        Commands::Debug(DebugCommands::Meta { format }) => run_debug_meta(format),
    }
}

/// Applies the telemetry environment variables and shows the first-run notice.
///
/// Not for the daemon or the processes it spawns (its stubs, its guard and
/// the Rust builds of `cargo-build`): their output goes to a
/// log nobody reads at first run, and the daemon must not persist variables
/// from whichever shell happened to start it. The variables still apply to
/// them in memory. Nor for `go-test-report`, which `encore test` runs and
/// which has already started, or `completion`, which only prints a script.
/// Nor the notice for `version`, as in the Go CLI.
fn start_telemetry(command: &Commands) {
    match command {
        Commands::Daemon { .. }
        | Commands::ServeStub
        | Commands::GoTestReport { .. }
        | Commands::CargoBuild { .. }
        | Commands::DaemonGuard { .. }
        | Commands::CtrlBreak { .. }
        // Started by a command that has done this already.
        | Commands::TelemetryCourier { .. }
        | Commands::Completion(_)
        // Replaced by Encore v1 before an event would be sent.
        | Commands::V1 { .. } => {}
        Commands::Version { .. } => telemetry::startup(false),
        _ => telemetry::startup(true),
    }
}

/// Restores the default `SIGPIPE` disposition for the client commands.
///
/// Rust starts processes with `SIGPIPE` ignored, so a write to a closed pipe
/// returns `EPIPE` and `println!` panics on it — which is why `encore … | head`
/// ends in a panic message rather than quietly, the way every other unix tool
/// does.
///
/// The trade-off is that a daemon dying mid-command now kills the client
/// silently instead of reporting a lost connection. Rare, and already broken;
/// piping into `head` is everyday.
fn restore_default_sigpipe(command: &Commands) {
    if !wants_default_sigpipe(command) {
        return;
    }

    // Windows has no SIGPIPE. The same symptom exists there — a write to a
    // closed pipe fails and `println!` panics on it — but the fix is to handle
    // the error rather than to change a signal disposition, so there is nothing
    // to do here.
    #[cfg(unix)]
    // SAFETY: setting a signal's disposition to the system default handler,
    // before any threads exist to observe the change.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

/// Whether `command` is a client command, and so wants the default `SIGPIPE`.
///
/// The servers are excluded: they write to client sockets, where a vanished
/// peer has to arrive as an error to handle and not a signal that takes the
/// process down. Separated from the `libc` call so that stays tested — a future
/// command that serves connections needs adding here. So is `go-test-report`,
/// which must outlast a closed stdout to write its reports.
fn wants_default_sigpipe(command: &Commands) -> bool {
    !matches!(
        command,
        Commands::Daemon { .. }
            | Commands::ServeStub
            | Commands::GoTestReport { .. }
            | Commands::TelemetryCourier { .. }
    )
}

/// Builds a single-threaded-friendly multi-thread tokio runtime.
fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")
}

/// How many days of rotated daemon logs to keep. The daemon is long-lived and
/// chatty enough that an unbounded log is a slow leak; a week is long enough to
/// still hold the run someone is asking about.
const DAEMON_LOG_FILES: usize = 7;

/// The daemon's log filter when `RUST_LOG` is unset. Salsa narrates every
/// query it runs at info (`validate_file_usages(Id(3c00)): executing query`),
/// which is trace detail, so it is held to warnings; `RUST_LOG=salsa=info`
/// brings it back.
const DAEMON_DEFAULT_LOG_FILTER: &str = "info,salsa=warn";

/// Where the daemon writes its log, honouring `ENCORE_DAEMON_LOG_PATH` and
/// otherwise landing in the user's cache directory — the same variable and
/// location the Go daemon used, so an existing habit still finds it.
///
/// The path names the *current* file; rotation adds a date, so the directory
/// holds `daemon.2026-08-10.log` and so on.
fn daemon_log_path() -> anyhow::Result<PathBuf> {
    if let Some(p) = std::env::var_os("ENCORE_DAEMON_LOG_PATH") {
        return Ok(PathBuf::from(p));
    }
    let cache = encore_lib::paths::cache_dir()
        .ok_or_else(|| anyhow!("could not determine user cache dir"))?;
    Ok(cache.join("daemon.log"))
}

/// Installs the daemon's logging: to stderr *and* to a rotating file.
///
/// Both, always, because the daemon's own logs must not depend on how it was
/// started. `encore daemon` backgrounds itself by re-spawning `encore daemon -f`
/// with stderr pointed at `/dev/null`, so stderr alone means the ordinary case —
/// a daemon started on demand behind a `encore run` — keeps no record at all.
/// The file is what makes a backgrounded daemon diagnosable after the fact.
///
/// Returns the appender's flush guard, which must outlive the daemon: dropping
/// it stops the background writer, and buffered lines are lost.
fn init_daemon_logging() -> anyhow::Result<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let path = daemon_log_path()?;
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("daemon log path {} has no directory", path.display()))?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("create daemon log directory {}", dir.display()))?;

    // `daemon.log` becomes prefix `daemon` + suffix `log`, so a rotated file
    // reads as `daemon.<date>.log` and keeps its extension.
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let (prefix, suffix) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), ext.to_string()),
        _ => (name.clone(), "log".to_string()),
    };
    let mut builder = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(prefix)
        .filename_suffix(suffix)
        .max_log_files(DAEMON_LOG_FILES);
    // Point the configured path itself at today's file, so `daemon.log` is a
    // thing you can `tail` without first working out today's date — and so the
    // path this function reports is one that opens.
    //
    // Unix only: the appender treats a failed symlink as fatal and re-creates
    // it on every rotation, and creating one on Windows needs a privilege the
    // daemon may not have. Losing the whole log there to gain a convenience
    // link is a bad trade, so Windows just gets the dated files.
    #[cfg(unix)]
    {
        builder = builder.latest_symlink(name.clone());
    }
    let appender = builder
        .build(dir)
        .with_context(|| format!("open daemon log in {}", dir.display()))?;
    let (file, guard) = tracing_appender::non_blocking(appender);

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(DAEMON_DEFAULT_LOG_FILTER));
    // Telemetry's lines go to the file only (see `is_telemetry_line`). A
    // dynamic filter, as which thread a line is logged on is not something a
    // callsite's interest can be cached for.
    let not_telemetry =
        tracing_subscriber::filter::dynamic_filter_fn(|meta, _| !is_telemetry_line(meta));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::Layer::with_filter(
            tracing_subscriber::fmt::layer().with_writer(std::io::stderr),
            not_telemetry,
        ))
        // No ANSI in the file: escape codes in a log someone will `grep` and
        // paste into an issue are noise.
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(file),
        )
        .init();
    tracing::info!(path = %path.display(), "daemon logging to file");
    Ok(guard)
}

/// Whether a line the daemon logs is telemetry's, which goes to the log file
/// only, as that is written without blocking: on stderr, a reader that stops
/// reading would have the thread sending telemetry hold the lock every other
/// line waits on, an MCP tool call's included. Telemetry's own lines, and
/// whatever is logged on its threads (the platform's client, say), wherever
/// the same line is logged from otherwise.
fn is_telemetry_line(meta: &tracing::Metadata<'_>) -> bool {
    let on_its_thread = std::thread::current()
        .name()
        .is_some_and(|name| name.starts_with("encore-telemetry"));
    on_its_thread
        || meta
            .target()
            .starts_with(concat!(module_path!(), "::telemetry"))
}

fn run_daemon(foreground: bool) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    if foreground {
        // Held for the lifetime of the daemon so buffered log lines are flushed.
        let _log_guard = init_daemon_logging()?;
        // Whether telemetry is on, read as the daemon starts, in the
        // background (see `start_telemetry`, which the daemon skips).
        telemetry::prime();
        // launchd's soft limit of 256 open files is a few sessions' worth of
        // connections: raise it as far as the hard limit allows.
        match encore_os::rlimit::raise_open_files_limit() {
            Ok(Some(raised)) => tracing::info!(
                from = raised.from,
                to = raised.to,
                "raised the open files limit"
            ),
            Ok(None) => {}
            Err(err) => tracing::warn!(error = %err, "could not raise the open files limit"),
        }
        return runtime()?.block_on(crate::daemon::serve(&socket_path));
    }

    start_daemon_in_background(&socket_path)?;
    println!("encore daemon is now running");
    Ok(())
}

fn run_ctrl_break(pid: u32, consoles: Vec<u32>) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let consoles = if consoles.is_empty() {
            vec![pid]
        } else {
            consoles
        };
        encore_os::process::send_ctrl_break(pid, &consoles)
            .with_context(|| format!("send Ctrl-Break to the process group of {pid}"))
    }
    #[cfg(not(windows))]
    {
        let _ = (pid, consoles);
        Err(anyhow!("Ctrl-Break is sent on Windows only"))
    }
}

fn run_daemon_guard(dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        encore_os::process::guard::watch(dir)
            .with_context(|| format!("guard the processes recorded in {}", dir.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Err(anyhow!("the daemon guard runs on Unix only"))
    }
}

#[derive(Subcommand)]
enum VersionCommands {
    /// Upgrade Encore to the latest release on its channel
    ///
    /// Checks encore.dev for a newer release on this installation's channel
    /// (alpha, beta, nightly, or stable) and installs it via Homebrew (if
    /// installed with Homebrew) or from the release archive. Restarts any
    /// running daemon on the new version.
    #[command(alias = "update")]
    Upgrade,
}

fn run_version() -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let version = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .host
            .version(v3::VersionRequest::default())
            .await
            .map_err(|err| api_error("Host.Version", err))?;
        anyhow::Ok(resp.into_owned().version)
    })?;
    // As the release is tagged. `encore --version` keeps the bare version:
    // released CLIs' `encore version update` reads it from the new executable.
    println!("v{version}");
    Ok(())
}

/// Prints the extended explanation for an error code, rendered for the terminal
/// (`rustc --explain` style). Runs entirely locally — the explanations are
/// compiled into the binary via the parser's error registry.
fn run_explain(code: &str, lang: ExplainLang) -> anyhow::Result<()> {
    let parsed =
        ErrorCode::from_code(code).ok_or_else(|| anyhow!("unknown error code '{code}'"))?;
    let color = term::colors_enabled_stdout();
    print!(
        "{}",
        encore_parser::render::explain(parsed, lang.into(), color)
    );
    Ok(())
}

/// Parses the application via the daemon and writes its metadata to stdout in the
/// requested format. Mirrors the Go CLI's `encore debug meta`.
fn run_debug_meta(format: MetaFormat) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;

    let meta = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .workspaces
            .get_metadata(v3::GetMetadataRequest {
                workspace: workspace(&app_root, None),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Workspaces.GetMetadata", err))?;
        anyhow::Ok(resp.into_owned().data)
    })?;
    // The daemon gives the metadata as the parser encodes it; as JSON is how
    // this command was asked to show it.
    let meta = match format {
        MetaFormat::Proto => meta,
        MetaFormat::Json => {
            use prost::Message as _;
            let data = encore_lib::metapb::Data::decode(meta.as_slice())
                .context("decode the app's metadata")?;
            crate::daemon::meta_to_json(&data).context("render metadata as json")?
        }
    };

    std::io::stdout()
        .write_all(&meta)
        .context("write metadata to stdout")
}

/// Runs an `encore postgres` subcommand.
fn run_postgres(cmd: PostgresCommands) -> anyhow::Result<()> {
    match cmd {
        PostgresCommands::Shell {
            database,
            shadow,
            namespace,
            cloud,
        } => run_db_shell(database, shadow, namespace, cloud),
        PostgresCommands::ConnUri {
            database,
            shadow,
            namespace,
            cloud,
        } => run_db_conn_uri(database, shadow, namespace, cloud),
        PostgresCommands::Proxy {
            port,
            namespace,
            cloud,
        } => run_db_proxy(port, namespace, cloud),
        PostgresCommands::Migrate {
            database,
            namespace,
            up,
            down,
            to,
            set,
        } => run_db_migrate(database, namespace, up, down, to, set),
        PostgresCommands::Version {
            database,
            namespace,
        } => run_db_version(database, namespace),
        PostgresCommands::List => run_db_list(),
        PostgresCommands::Query {
            database,
            namespace,
            query,
        } => run_db_query(database, namespace, query),
        PostgresCommands::Reset {
            database,
            all,
            namespace,
        } => run_db_reset(database, all, namespace),
        PostgresCommands::Upgrade { namespace } => run_db_upgrade(namespace),
    }
}

/// Asks the daemon to ensure database `db` and return a connection URI for it:
/// the local database, or with `cloud`'s environment, the one there.
fn db_connect(
    db: String,
    shadow: bool,
    namespace: Option<String>,
    cloud: CloudDbArgs,
) -> anyhow::Result<String> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let (env, role) = cloud.request();
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .databases
            .connect(v3::ConnectPostgresDatabaseRequest {
                workspace: workspace(&app_root, namespace),
                database: db,
                shadow,
                env,
                role: role.into(),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Databases.Connect", err))?;
        anyhow::Ok(resp.into_owned().dsn)
    })
}

/// Hands control to an interactive `psql` shell connected to database `db`.
fn run_db_shell(
    db: String,
    shadow: bool,
    namespace: Option<String>,
    cloud: CloudDbArgs,
) -> anyhow::Result<()> {
    let dsn = db_connect(db, shadow, namespace, cloud)?;
    // The bundled one where this installation has it, else the `postgres`
    // component's when it is installed (connecting to a native database
    // installed it), so that no client tools need installing.
    let psql = encore_lib::toolchain::postgres_path()
        .ok()
        .filter(|root| root.is_dir())
        .or_else(|| encore_lib::components::find("postgres"))
        .map(|root| {
            root.join("bin")
                .join(format!("psql{}", std::env::consts::EXE_SUFFIX))
        })
        .filter(|psql| psql.is_file())
        .unwrap_or_else(|| "psql".into());
    let mut cmd = Command::new(psql);
    cmd.arg(&dsn);
    let err = encore_os::process::run_foreground(cmd);
    if err.kind() == std::io::ErrorKind::NotFound {
        return Err(anyhow!(
            "could not run `psql`: not found in PATH. Install the PostgreSQL \
             client tools, or connect with your own client using: {dsn}"
        ));
    }
    Err(anyhow!("could not run `psql`: {err}"))
}

/// Prints a libpq connection URI for database `db`.
fn run_db_conn_uri(
    db: String,
    shadow: bool,
    namespace: Option<String>,
    cloud: CloudDbArgs,
) -> anyhow::Result<()> {
    let dsn = db_connect(db, shadow, namespace, cloud)?;
    println!("{dsn}");
    Ok(())
}

/// Runs a local database proxy forwarding to the application's databases,
/// streaming the daemon's status output until interrupted. Disconnecting (on
/// Ctrl-C) tells the daemon to stop the proxy.
fn run_db_proxy(port: i32, namespace: Option<String>, cloud: CloudDbArgs) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let (env, role) = cloud.request();

    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let mut stream = api
            .databases
            .proxy(v3::ProxyPostgresDatabasesRequest {
                workspace: workspace(&app_root, namespace),
                port,
                env,
                role: role.into(),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Databases.Proxy", err))?;

        let mut stdout = std::io::stdout();
        let mut stderr = std::io::stderr();
        loop {
            tokio::select! {
                // Ctrl-C ends the command; dropping the stream disconnects and
                // tells the daemon to stop the proxy.
                _ = encore_os::signal::interrupt() => break,
                msg = stream.message() => match msg.context("read the proxy's output")? {
                    Some(msg) => match msg.to_owned_message().msg {
                        Some(CommandMsg::Output(out)) => {
                            if !out.stdout.is_empty() {
                                stdout.write_all(&out.stdout)?;
                                stdout.flush()?;
                            }
                            if !out.stderr.is_empty() {
                                stderr.write_all(&out.stderr)?;
                                stderr.flush()?;
                            }
                        }
                        Some(CommandMsg::Exit(_)) | None => {}
                    },
                    // The daemon ended the stream (e.g. it shut down).
                    None => break,
                }
            }
        }
        anyhow::Ok(())
    })
}

/// Runs `encore postgres migrate`, resolving the requested operation from the flags
/// (exactly one of `--up`/`--down`/`--to`/`--set`) and reporting the resulting
/// schema version.
fn run_db_migrate(
    database: String,
    namespace: Option<String>,
    up: Option<Option<u64>>,
    down: Option<Option<u64>>,
    to: Option<u64>,
    set: Option<i64>,
) -> anyhow::Result<()> {
    let (operation, count) = resolve_migrate_op(up, down, to, set)?;

    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let (version, dirty) = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .databases
            .migrate(v3::MigratePostgresDatabaseRequest {
                workspace: workspace(&app_root, namespace),
                database,
                operation: operation.into(),
                count,
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Databases.Migrate", err))?
            .into_owned();
        anyhow::Ok((resp.version, resp.dirty))
    })?;

    print_schema_version(version, dirty);
    Ok(())
}

/// Resolves the migration flags into the proto operation and its optional count,
/// requiring exactly one of `--up`/`--down`/`--to`/`--set`. For `--up`/`--down`
/// the count is the (optional) number of steps; for `--to`/`--set` it's the
/// version.
fn resolve_migrate_op(
    up: Option<Option<u64>>,
    down: Option<Option<u64>>,
    to: Option<u64>,
    set: Option<i64>,
) -> anyhow::Result<(Operation, Option<i64>)> {
    let selected = [up.is_some(), down.is_some(), to.is_some(), set.is_some()]
        .iter()
        .filter(|&&b| b)
        .count();
    if selected != 1 {
        return Err(anyhow!(
            "specify exactly one of --up, --down, --to, or --set"
        ));
    }

    Ok(if let Some(steps) = up {
        (Operation::Up, steps.map(|n| n as i64))
    } else if let Some(steps) = down {
        (Operation::Down, steps.map(|n| n as i64))
    } else if let Some(version) = to {
        (Operation::To, Some(version as i64))
    } else {
        (Operation::Set, Some(set.expect("set is some")))
    })
}

/// Runs `encore postgres version`, printing the database's current schema version.
fn run_db_version(database: String, namespace: Option<String>) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let (version, dirty) = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .databases
            .migrations(v3::PostgresMigrationsRequest {
                workspace: workspace(&app_root, namespace),
                database,
                // The question is where the schema is, which a cluster that
                // is not running cannot say.
                start: true,
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Databases.Migrations", err))?
            .into_owned();
        let schema = resp.databases.first();
        anyhow::Ok((
            schema.and_then(|schema| schema.version),
            schema.is_some_and(|schema| schema.dirty),
        ))
    })?;

    print_schema_version(version, dirty);
    Ok(())
}

/// Prints a schema version line. The base state (no migrations applied, or a
/// database that doesn't exist yet) is reported as version 0.
fn print_schema_version(version: Option<u64>, dirty: bool) {
    let dirty = if dirty { " (dirty)" } else { "" };
    println!("version: {}{dirty}", version.unwrap_or(0));
}

/// Runs `encore postgres list`, printing the application's database names.
fn run_trace(cmd: TraceCommands) -> anyhow::Result<()> {
    match cmd {
        TraceCommands::List {
            limit,
            namespace,
            test,
        } => run_trace_list(limit, namespace, test),
        TraceCommands::Get {
            trace_id,
            namespace,
            test,
            include_internal,
        } => run_trace_get(trace_id, namespace, test, include_internal),
    }
}

/// Runs `encore trace list`, printing the newest captured traces.
fn run_trace_list(limit: u32, namespace: Option<String>, test: bool) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let traces = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .telemetry
            .list_traces(v3::ListTracesRequest {
                workspace: telemetry_of(&app_root, namespace, test),
                limit,
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Telemetry.ListTraces", err))?
            .into_owned();
        anyhow::Ok(resp.traces)
    })?;

    if traces.is_empty() {
        println!("no traces captured yet");
        return Ok(());
    }

    println!(
        "{:<32}  {:<12}  {:<10}  {:>5}  {:>4}  {:>3}  NAME",
        "TRACE ID", "SERVICE", "DURATION", "SPANS", "LOGS", "ERR"
    );
    for t in traces {
        println!(
            "{:<32}  {:<12}  {:<10}  {:>5}  {:>4}  {:>3}  {}",
            t.trace_id,
            t.service_name.as_deref().unwrap_or("-"),
            format!("{:.2}ms", t.duration_nanos as f64 / 1e6),
            t.span_count,
            t.log_count,
            if t.is_error { "yes" } else { "" },
            t.root_name.as_deref().unwrap_or("-"),
        );
    }
    Ok(())
}

/// Runs `encore trace get`, printing one trace as a span tree.
fn run_trace_get(
    trace_id: String,
    namespace: Option<String>,
    test: bool,
    include_internal: bool,
) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let resp = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .telemetry
            .get_trace(v3::GetTraceRequest {
                workspace: telemetry_of(&app_root, namespace, test),
                trace_id,
                ..Default::default()
            })
            .await;
        match resp {
            Ok(resp) => anyhow::Ok(Some(resp.into_owned())),
            Err(err) if err.code == connectrpc::ErrorCode::NotFound => Ok(None),
            Err(err) => Err(api_error("Telemetry.GetTrace", err)),
        }
    })?;
    let Some(resp) = resp else {
        println!("trace not found");
        return Ok(());
    };

    let request = encore_telemetry::otlp::collector::trace::v1::ExportTraceServiceRequest {
        resource_spans: resp.resource_spans.iter().map(api::down).collect(),
    };
    let logs = encore_telemetry::otlp::collector::logs::v1::ExportLogsServiceRequest {
        resource_logs: resp.resource_logs.iter().map(api::down).collect(),
    };
    print!(
        "{}",
        trace_view::render_tree(&request, &logs, include_internal)
    );
    Ok(())
}

fn run_metrics(cmd: MetricsCommands) -> anyhow::Result<()> {
    match cmd {
        MetricsCommands::List {
            since,
            watch,
            namespace,
        } => run_metrics_list(since, watch, namespace),
        MetricsCommands::Get {
            name,
            attrs,
            since,
            group_by,
            limit,
            points,
            watch,
            namespace,
        } => run_metrics_get(
            MetricsGet {
                name,
                attrs,
                group_by,
                limit,
                points,
            },
            since,
            watch,
            namespace,
        ),
    }
}

/// When the window `since` long up to now starts.
fn since_unix_ms(since: Duration) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    now.saturating_sub(since).as_millis() as u64
}

/// Prints what `render` renders, and with `watch` again every interval it
/// holds, over what was printed where stdout is a terminal.
async fn render_metrics<F, Fut>(watch: Option<Duration>, mut render: F) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<String>>,
{
    let term = console::Term::stdout();
    loop {
        let out = render().await?;
        if watch.is_some() && term.is_term() {
            term.clear_screen()?;
        }
        print!("{out}");
        let Some(interval) = watch else {
            return Ok(());
        };
        std::io::stdout().flush()?;
        tokio::time::sleep(interval).await;
        if !term.is_term() {
            println!();
        }
    }
}

/// Runs `encore metrics list`, printing each metric with its stats over the
/// window.
fn run_metrics_list(
    since: Duration,
    watch: Option<Duration>,
    namespace: Option<String>,
) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let view = metrics_view::View::for_stdout(since);
    let note = metrics_view::retention_note(since).map_or_else(String::new, |n| format!("{n}\n\n"));
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        render_metrics(watch, || async {
            let metrics = api
                .telemetry
                .list_metrics(v3::ListMetricsRequest {
                    workspace: workspace(&app_root, namespace.clone()),
                    since_unix_ms: Some(since_unix_ms(since)),
                    trend_buckets: if view.trend {
                        metrics_view::TREND_BUCKETS
                    } else {
                        0
                    },
                    ..Default::default()
                })
                .await
                .map_err(|err| api_error("Telemetry.ListMetrics", err))?
                .into_owned()
                .metrics;
            let out = if metrics.is_empty() {
                "no metrics reported in the last hour\n".to_string()
            } else {
                metrics_view::render_list(&metrics, view)
            };
            Ok(format!("{note}{out}"))
        })
        .await
    })
}

/// What `encore metrics get` reads, and how much of it it prints.
struct MetricsGet {
    name: String,
    attrs: Vec<(String, String)>,
    group_by: Option<String>,
    limit: usize,
    points: bool,
}

/// Runs `encore metrics get`, printing a metric's series with their stats
/// over the window, or their points in it.
fn run_metrics_get(
    get: MetricsGet,
    since: Duration,
    watch: Option<Duration>,
    namespace: Option<String>,
) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let view = metrics_view::View::for_stdout(since);
    let note = metrics_view::retention_note(since).map_or_else(String::new, |n| format!("{n}\n\n"));
    let group_by = get.group_by.as_deref().map(|keys| v3::MetricGroupBy {
        keys: keys
            .split(',')
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(String::from)
            .collect(),
        ..Default::default()
    });
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        render_metrics(watch, || async {
            let series = api
                .telemetry
                .get_metric(v3::GetMetricRequest {
                    workspace: workspace(&app_root, namespace.clone()),
                    name: get.name.clone(),
                    attributes: get
                        .attrs
                        .iter()
                        .map(|(key, value)| v3::Attribute {
                            key: key.clone(),
                            value: value.clone(),
                            ..Default::default()
                        })
                        .collect(),
                    since_unix_ms: Some(since_unix_ms(since)),
                    group_by: group_by.clone().into(),
                    points: get.points,
                    trend_buckets: if view.trend {
                        metrics_view::TREND_BUCKETS
                    } else {
                        0
                    },
                    ..Default::default()
                })
                .await
                .map_err(|err| api_error("Telemetry.GetMetric", err))?
                .into_owned()
                .series;
            let out = if series.is_empty() {
                format!("no matching series for {}\n", get.name)
            } else if get.points {
                metrics_view::render_points(&series)
            } else {
                let keys = group_by.as_ref().map_or(&[][..], |g| &g.keys[..]);
                metrics_view::render_stats(&series, view, get.limit, keys)
            };
            Ok(format!("{note}{out}"))
        })
        .await
    })
}

fn run_db_list() -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let databases = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .databases
            .list(v3::ListPostgresDatabasesRequest {
                workspace: workspace(&app_root, None),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Databases.List", err))?
            .into_owned();
        anyhow::Ok(resp.databases)
    })?;

    if databases.is_empty() {
        println!("this application has no databases");
    } else {
        for db in databases {
            println!("{db}");
        }
    }
    Ok(())
}

/// Runs `encore postgres query`, printing the formatted query result.
fn run_db_query(database: String, namespace: Option<String>, query: String) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let output = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .databases
            .query(v3::QueryPostgresDatabaseRequest {
                workspace: workspace(&app_root, namespace),
                database,
                query,
                // `encore postgres query` is the developer's own hand on the
                // database: it writes if the SQL says to.
                read_only: false,
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Databases.Query", err))?
            .into_owned();
        anyhow::Ok(resp.output)
    })?;

    println!("{output}");
    Ok(())
}

/// Runs `encore postgres reset`, dropping the requested databases and creating them
/// again from their migrations.
fn run_db_reset(database: Vec<String>, all: bool, namespace: Option<String>) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let reset = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .databases
            .reset(v3::ResetPostgresDatabasesRequest {
                workspace: workspace(&app_root, namespace),
                databases: database,
                all,
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Databases.Reset", err))?
            .into_owned();
        anyhow::Ok(resp.databases)
    })?;

    // `--all` on an app with no databases is not a failure, but printing
    // "reset " with nothing after it would read like one.
    if reset.is_empty() {
        println!("this application has no databases");
    } else {
        println!("reset {}", reset.join(", "));
    }
    Ok(())
}

fn run_db_upgrade(namespace: Option<String>) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let upgraded = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        anyhow::Ok(
            api.databases
                .upgrade(v3::UpgradePostgresClusterRequest {
                    workspace: workspace(&app_root, namespace),
                    ..Default::default()
                })
                .await
                .map_err(|err| api_error("Databases.Upgrade", err))?
                .into_owned(),
        )
    })?;
    if upgraded.stopped_session {
        println!("stopped the app's session");
    }
    if upgraded.upgraded {
        println!(
            "upgraded the databases from Postgres {} to {}",
            upgraded.from, upgraded.to
        );
    } else {
        println!("databases are already running Postgres {}", upgraded.to);
    }
    Ok(())
}

/// Preserve the signal exit without waiting for blocking tasks on runtime shutdown.
fn exit_interrupted() -> ! {
    #[cfg(unix)]
    {
        // SAFETY: restore the default disposition before signalling ourselves.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::raise(libc::SIGINT);
        }
        std::process::exit(130);
    }
    #[cfg(windows)]
    std::process::exit(0xc000013a_u32 as i32); // STATUS_CONTROL_C_EXIT
}

/// Listen before announcing work, including during daemon setup. Foreground
/// waits temporarily leave interrupts to the runner. Noninteractive commands
/// keep their own signal handling.
fn interruptible(
    interactive: bool,
    work: impl Future<Output = anyhow::Result<i32>>,
) -> anyhow::Result<i32> {
    runtime()?.block_on(async {
        tokio::select! {
            biased;
            Ok(()) = encore_os::signal::interrupt(), if interactive => Ok(130),
            result = async {
                let result = work.await;
                // Cold startup waits synchronously under daemon.lock. Give a
                // queued interrupt priority even if that wait timed out.
                tokio::task::yield_now().await;
                result
            } => result,
        }
    })
}

/// Runs `encore test`: ensures the daemon is running and runs the tests of the
/// selected services with `ENCORE_TEST` set, so the Encore runtime in each test
/// process drives infrastructure provisioning over the daemon's
/// `TestOrchestration` stream.
///
/// A single runner keeps the terminal. Wait for it when reporting terminal
/// status, writing reports or running an after hook; otherwise hand off the
/// process. Multiple services run in parallel with prefixed output.
async fn run_test(
    services: Option<String>,
    concurrency: Option<usize>,
    args: Vec<String>,
    redact: bool,
    reporting: Option<test_report::ReportArgs>,
    pass_with_no_tests: bool,
    wait: bool,
) -> anyhow::Result<i32> {
    let (app_root, app_ref) = prepare_daemon_app_ref().await?;

    let config =
        encore_lib::settings::ResolvedSettings::for_app(&app_root).context("load app settings")?;
    let service_set = match &services {
        Some(expr) => Some(
            config
                .parse_service_set(expr)
                .with_context(|| format!("invalid --services expression {expr:?}"))?,
        ),
        None => None,
    };

    // An explicit command with no service selection runs verbatim from the
    // current directory (the escape hatch).
    if !args.is_empty() && service_set.is_none() {
        report_first_test_run(None, None);
        return foreground_test(
            &args,
            None,
            &redaction_env(redact, dotenv_here(&app_root)?),
            &app_ref,
            wait,
        )
        .await;
    }

    // Derive a command per selected service from its `test` strategy; an
    // explicit command combined with `--services` runs that command in each
    // selected service's root instead.
    let mut targets = test_commands(&app_root, services.as_deref(), reporting.as_ref()).await?;
    for t in &mut targets {
        if !args.is_empty() {
            t.command = args.clone();
        } else if t.failed.is_none() {
            // Its own command would only run `encore test` again.
            t.failed = t.recursive.take();
        }
    }
    let targets: Vec<_> = targets
        .into_iter()
        .filter(|t| !t.command.is_empty())
        .map(|mut t| {
            t.env = redaction_env(redact, std::mem::take(&mut t.env));
            t
        })
        .collect();

    if targets.is_empty() {
        // Nothing to run is how some first tests end: it is still the first.
        report_first_test_run(Some(0), Some(pass_with_no_tests));
        if !pass_with_no_tests {
            return Err(anyhow!(
                "no selected services, frontends or system test suites have a \"test\" \
                 command; pass one explicitly, e.g. `encore test go test ./...`, or pass \
                 --pass-with-no-tests to pass without running any"
            ));
        }
        eprintln!(
            "==> no selected services, frontends or system test suites have a \"test\" \
             command: nothing to test"
        );
        // A reader of the reports finds a manifest saying no service ran,
        // rather than a previous run's results.
        if let Some(reporting) = &reporting {
            test_report::prepare(reporting, &[])?;
            if let Err(err) = test_report::finish(reporting, &[], &Default::default()) {
                eprintln!("==> failed to write test reports: {err:#}");
            }
        }
        return Ok(0);
    }
    if let Some(reporting) = &reporting {
        test_report::prepare(reporting, &targets)?;
    }

    // Report preparation is synchronous. Let a queued interrupt win before
    // starting even a before hook or scheduling the first parallel target.
    tokio::task::yield_now().await;
    let exit_codes = match targets.as_slice() {
        [t] if t.failed.is_none() => {
            use test_hooks::{Output, Which};
            let before = test_hooks::run(t, Which::Before, Output::Inherit).await;
            if reporting.is_none() && t.hooks.after.is_none() {
                if let Err(code) = before {
                    report_first_test_run(Some(1), Some(false));
                    return Ok(code);
                }
                report_first_test_run(Some(1), None);
                return foreground_test(&t.command, Some(&t.root_dir), &t.env, &app_ref, wait)
                    .await;
            }

            let mut code = before.err().unwrap_or(0);
            if code == 0 {
                // A runner that cannot start is a failed service, as when
                // several run: the manifest still says so.
                code = foreground_test(&t.command, Some(&t.root_dir), &t.env, &app_ref, true)
                    .await
                    .unwrap_or_else(|err| {
                        eprintln!("==> {}: {err:#}", t.service);
                        1
                    });
            }
            if code == 0 {
                code = test_hooks::run(t, Which::After, Output::Inherit)
                    .await
                    .err()
                    .unwrap_or(0);
            }
            vec![(t.service.clone(), code)]
        }
        // Multiple services, or one whose tests cannot run: run them in
        // parallel under the concurrency limit, prefixing their output, and
        // surface a non-zero exit code if any fail.
        _ => {
            let concurrency = match concurrency {
                Some(n) => n.max(1),
                None => match config
                    .test_concurrency()
                    .context("read the test.concurrency setting")?
                {
                    Some(n) => n.max(1),
                    None => std::thread::available_parallelism().map_or(1, |n| n.get()),
                },
            };
            run_tests_parallel(&targets, concurrency, &app_ref).await
        }
    };

    if let Some(reporting) = &reporting {
        // The tests' result is their commands', whatever became of the
        // reports: a CI system must not see passing tests fail on a full disk.
        let exit_codes = exit_codes.iter().cloned().collect();
        if let Err(err) = test_report::finish(reporting, &targets, &exit_codes) {
            eprintln!("==> failed to write test reports: {err:#}");
        }
    }
    let code = test_exit_code(&exit_codes);
    report_first_test_run(Some(targets.len()), Some(code == 0));
    Ok(code)
}

/// The last failure's exit code, in completion order.
fn test_exit_code(results: &[(String, i32)]) -> i32 {
    results
        .iter()
        .rfind(|(_, code)| *code != 0)
        .map_or(0, |&(_, code)| code)
}

async fn foreground_test(
    command: &[String],
    cwd: Option<&Path>,
    env: &std::collections::BTreeMap<String, String>,
    app_ref: &str,
    wait: bool,
) -> anyhow::Result<i32> {
    let (program, args) = command.split_first().expect("command is non-empty");
    let cmd = foreground_command(program, args, cwd, env, "ENCORE_TEST", app_ref);
    if wait {
        // Dotenv and runner setup can block. Recheck cancellation before the
        // foreground wait takes over signal handling until the runner exits.
        tokio::task::yield_now().await;
        encore_os::process::wait_foreground(cmd).map(exit_code)
    } else {
        Err(encore_os::process::run_foreground(cmd))
    }
    .map_err(|err| command_error(program, err))
}

/// Reports the first `encore test` this install runs, once: how many services
/// and suites it tested (unknown for an explicit command), and whether they
/// passed — unknown when sent before handing off to a single runner.
///
/// Seen on its way at once, since what comes next may be an exec: handed to a
/// process of its own, so the tests never wait for it. Not at all once this
/// install has sent it, as the telemetry file said when the command started.
fn report_first_test_run(targets: Option<usize>, passed: Option<bool>) {
    if telemetry::sent("first_test_run") {
        return;
    }
    let serde_json::Value::Object(properties) = serde_json::json!({
        "targets": targets,
        "passed": passed,
    }) else {
        unreachable!("an object literal");
    };
    telemetry::send_once("first_test_run", properties);
    telemetry::flush();
}

/// The exit code a finished command's status stands for, the shell's way: a
/// command killed by a signal is 128 plus the signal.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(1)
}

/// Each service's test command, as the daemon resolves it from the app's
/// parse in its workspace, for the services `services` selects (every one
/// when `None`), each with what the app's `.env` files set for its service
/// too ([`dotenv_under`]). Those are applied here rather than by the daemon:
/// the CLI's own environment, which the daemon does not have, wins over them.
/// What resolving them did that the user is told of goes to stderr.
async fn test_commands(
    app_root: &Path,
    services: Option<&str>,
    reporting: Option<&test_report::ReportArgs>,
) -> anyhow::Result<Vec<crate::daemon::test::strategy::TestTarget>> {
    use crate::daemon::test::strategy::{TargetReports, TestOutputs};
    let socket_path = crate::daemon::default_socket_path()?;
    let api = daemon_api(&socket_path).await?;
    // Preparing the tests may install a runtime: shown as it downloads.
    let resp = components::cli::showing_downloads(
        &api,
        api.workspaces
            .get_test_commands(v3::GetTestCommandsRequest {
                workspace: workspace(app_root, None),
                services: services.unwrap_or_default().to_string(),
                // Our environment, for what the daemon runs to prepare the
                // tests (installs), as a build gets it.
                environ: std::env::vars().map(|(k, v)| format!("{k}={v}")).collect(),
                reporting: match reporting {
                    Some(r) => buffa::MessageField::some(v3::TestReporting {
                        dir: r.dir.to_string_lossy().into_owned(),
                        coverage: r.coverage,
                        ..Default::default()
                    }),
                    None => buffa::MessageField::none(),
                },
                ..Default::default()
            }),
    )
    .await
    .map_err(said)?
    .into_owned();
    for note in &resp.notes {
        eprintln!("{note}");
    }
    Ok(resp
        .commands
        .into_iter()
        .map(|c| {
            let path = |p: &str| (!p.is_empty()).then(|| PathBuf::from(p));
            let reports = c.outputs.as_option().map(|o| TargetReports {
                dir: PathBuf::from(&o.dir),
                outputs: TestOutputs {
                    runner: o.runner.clone(),
                    junit: path(&o.junit),
                    lcov: path(&o.lcov),
                    search: o.search,
                },
            });
            let hook = |h: Option<&v3::TestHook>| {
                h.map(|h| encore_parser::ir::Hook {
                    command: h.command.clone(),
                    env: h.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                })
            };
            let hooks = encore_parser::ir::Hooks {
                before: hook(c.before.as_option()),
                after: hook(c.after.as_option()),
            };
            crate::daemon::test::strategy::TestTarget {
                // With what the app's `.env` files set for the service, as
                // the daemon resolved them.
                env: c.env.into_iter().collect(),
                service: c.service,
                suite: c.suite,
                root_dir: PathBuf::from(c.root_dir),
                command: c.argv,
                language: c.language,
                reports,
                hooks,
                failed: (!c.failed.is_empty()).then_some(c.failed),
                recursive: (!c.recursive.is_empty()).then_some(c.recursive),
            }
        })
        .collect())
}

/// Runs each target's test command in its service root, at most `concurrency`
/// at a time, prefixing every output line with the service name. Returns each
/// service's exit code, in the order they finished.
async fn run_tests_parallel(
    targets: &[crate::daemon::test::strategy::TestTarget],
    concurrency: usize,
    app_ref: &str,
) -> Vec<(String, i32)> {
    eprintln!(
        "==> testing {} service(s) (up to {concurrency} in parallel)",
        targets.len()
    );

    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(concurrency));
    let mut set = tokio::task::JoinSet::new();
    let mut services = std::collections::HashMap::new();
    for t in targets.iter().cloned() {
        let sem = std::sync::Arc::clone(&sem);
        let app_ref = app_ref.to_string();
        let service = t.service.clone();
        let task = set.spawn(async move {
            let _permit = sem
                .acquire_owned()
                .await
                .expect("semaphore is never closed");
            run_one_test(&t, &app_ref).await
        });
        services.insert(task.id(), service);
    }

    let mut exit_codes = Vec::new();
    while let Some(res) = set.join_next_with_id().await {
        let (service, code) = match res {
            Ok((id, code)) => (services[&id].clone(), code),
            Err(e) => {
                eprintln!("==> test task failed: {e}");
                (services[&e.id()].clone(), 1)
            }
        };
        if code == 0 {
            eprintln!("==> {service} passed");
        } else {
            eprintln!("==> {service} failed (exit {code})");
        }
        exit_codes.push((service, code));
    }
    exit_codes
}

/// Runs one service's tests: its `test.before`, its test command, and once
/// that has passed its `test.after` (see [`test_hooks`]), each with its output
/// re-printed line-by-line under a `[service]` prefix. Returns the exit code:
/// the first that failed's, or 1 when the tests could not run at all.
async fn run_one_test(target: &crate::daemon::test::strategy::TestTarget, app_ref: &str) -> i32 {
    use test_hooks::{Output, Which};
    if let Some(why) = &target.failed {
        eprintln!("==> {}: {why}", target.service);
        return 1;
    }
    if let Err(code) = test_hooks::run(target, Which::Before, Output::Prefixed).await {
        return code;
    }
    match run_test_command(target, app_ref).await {
        0 => test_hooks::run(target, Which::After, Output::Prefixed)
            .await
            .err()
            .unwrap_or(0),
        code => code,
    }
}

/// Spawns one service's test command with its output piped and re-printed
/// line-by-line under a `[service]` prefix. Returns the exit code (1 when the
/// command could not be run at all).
async fn run_test_command(
    target: &crate::daemon::test::strategy::TestTarget,
    app_ref: &str,
) -> i32 {
    let (program, rest) = target.command.split_first().expect("command is non-empty");
    // A reporting command can be a wrapper (`encore go-test-report`): name
    // the runner it reports for.
    let runner = target
        .reports
        .as_ref()
        .map(|reports| reports.outputs.runner.as_str())
        .filter(|runner| !runner.is_empty());
    eprintln!(
        "==> testing {} ({})",
        target.service,
        runner.unwrap_or(program)
    );

    let mut env = target.env.clone();
    python_runtime_env::configure_python_runtime(&mut env);
    ts_runtime_env::configure_ts_runtime(&mut env);
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(rest)
        // Without a verbatim prefix, as `foreground_command` says.
        .current_dir(dunce::simplified(&target.root_dir))
        // What the strategy asked for, before the run's own variables — those
        // are not the strategy's to set.
        .envs(&env)
        .env("ENCORE_TEST", app_ref)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!(
                "==> {}: could not run test command `{program}`: {e}",
                target.service
            );
            return 1;
        }
    };

    let out_pump = tokio::spawn(pump_prefixed(
        child.stdout.take().expect("stdout is piped"),
        target.service.clone(),
        false,
    ));
    let err_pump = tokio::spawn(pump_prefixed(
        child.stderr.take().expect("stderr is piped"),
        target.service.clone(),
        true,
    ));

    let status = child.wait().await;
    let _ = out_pump.await;
    let _ = err_pump.await;

    match status {
        Ok(s) if s.success() => 0,
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!(
                "==> {}: error waiting for test command: {e}",
                target.service
            );
            1
        }
    }
}

/// Re-prints every line from `reader` prefixed with `[service]`, to stdout or
/// stderr.
async fn pump_prefixed(
    reader: impl tokio::io::AsyncRead + Unpin,
    service: String,
    is_stderr: bool,
) {
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if is_stderr {
            eprintln!("[{service}] {line}");
        } else {
            println!("[{service}] {line}");
        }
    }
}

/// Resolves the current app root and the `<app-id>[#<worktree>]` reference
/// test/exec runtimes send to the daemon, and ensures the daemon is running
/// (the runtime connects to it but never starts it). The reference is the
/// daemon's to give: which app a checkout is, is something it remembers, and
/// asking it here is what makes the stream target the same app a run does.
async fn prepare_daemon_app_ref() -> anyhow::Result<(PathBuf, String)> {
    let app_root = find_app_root()?;

    // The daemon does the app's setup — currently fetching the secret values
    // Encore Cloud shares — and hands back anything worth saying, which is
    // printed *here*, before the caller replaces this process with the
    // developer's command. After that there is no Encore process left to say
    // anything: see `daemon::secrets`.
    let socket_path = crate::daemon::default_socket_path()?;
    let api = daemon_api(&socket_path)
        .await
        .context("ensure the Encore daemon is running")?;
    let prepared = api
        .workspaces
        .prepare(v3::PrepareRequest {
            workspace: workspace(&app_root, None),
            ..Default::default()
        })
        .await
        .map_err(|err| api_error("Workspaces.Prepare", err))?
        .into_owned();
    for warning in prepared.warnings {
        eprintln!("warning: {warning}");
    }

    Ok((app_root, prepared.r#ref))
}

/// Runs `encore exec`: ensures the daemon is running and hands control to the
/// given command, with `ENCORE_EXEC` set so the Encore runtime inside it
/// attaches to the app's run over the daemon's `ExecOrchestration` stream:
/// it calls the run's services and uses the run's databases, object storage,
/// Pub/Sub and Redis, on demand as the command uses them.
fn run_exec(args: Vec<String>, redact: bool) -> anyhow::Result<()> {
    let (app_root, app_ref) = runtime()?.block_on(prepare_daemon_app_ref())?;
    let (program, rest) = args.split_first().expect("clap requires a command");
    let cmd = foreground_command(
        program,
        rest,
        None,
        &redaction_env(redact, dotenv_here(&app_root)?),
        "ENCORE_EXEC",
        &app_ref,
    );
    Err(command_error(
        program,
        encore_os::process::run_foreground(cmd),
    ))
}

/// What the app's `.env` files set (`encore_parser::dotenv::read`). A file
/// that does not parse fails the command, as it fails a run.
fn read_dotenv(app_root: &Path) -> anyhow::Result<encore_parser::dotenv::OnDisk> {
    let read = encore_parser::dotenv::read(app_root);
    if !read.errors.is_empty() {
        return Err(anyhow!("{}", read.errors.join("\n")));
    }
    Ok(read)
}

/// The environment a command of the app runs with on top of the CLI's own:
/// `given`, the variables Encore gives it, over what the app's `.env` files
/// set for `service` (the app root's alone with `None`). Names the CLI's
/// environment sets are left to it: the command inherits that, and it wins
/// over the files, as it does in `encore run`.
fn dotenv_under(
    read: &encore_parser::dotenv::OnDisk,
    service: Option<&str>,
    given: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    let dotenv = encore_parser::dotenv::environment(&read.vars, service);
    let (mut env, left_out) = crate::daemon::resolve_dotenv(None, None, dotenv, None);
    for (name, secret) in left_out {
        if std::env::var_os(&name).is_none() {
            eprintln!(
                "warning: omitting {name} from the command's environment: it references secret \
                 {secret}, which is only available to services"
            );
        }
    }
    env.retain(|name, _| std::env::var_os(name).is_none());
    env.extend(given);
    env
}

/// What the app's `.env` files set for a command `encore exec` (or `encore
/// test` given one) runs in the current directory: the app root's, and the
/// own of the service whose root holds the directory, if one does. See
/// [`dotenv_under`].
fn dotenv_here(app_root: &Path) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    let read = read_dotenv(app_root)?;
    let here = std::env::current_dir().context("read the current directory")?;
    Ok(dotenv_under(
        &read,
        read.service_at(&here),
        Default::default(),
    ))
}

/// `envs` with `ENCORE_REDACT` set when `redact`: the Encore runtime in the
/// command then asks the daemon for a config that redacts Sensitive Values.
fn redaction_env(
    redact: bool,
    mut envs: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    if redact {
        envs.insert(REDACT_ENV.to_string(), "1".to_string());
    }
    envs
}

/// Names whether `encore test` or `encore exec` was asked to `--redact`.
const REDACT_ENV: &str = "ENCORE_REDACT";

/// The command `test` or `exec` hands the terminal to, with the app reference
/// its runtime uses to provision infrastructure through the daemon.
fn foreground_command(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    envs: &std::collections::BTreeMap<String, String>,
    env_key: &str,
    app_ref: &str,
) -> Command {
    let mut cmd = Command::new(program);
    let mut envs = envs.clone();
    python_runtime_env::configure_python_runtime(&mut envs);
    ts_runtime_env::configure_ts_runtime(&mut envs);
    cmd.args(args).envs(envs).env(env_key, app_ref);
    // A service's root comes from the daemon canonicalized, and so on Windows
    // with a verbatim `\\?\` prefix that not every runner resolves paths
    // against (`bun run` finds no `node_modules/.bin`): without it, where it
    // can go.
    if let Some(dir) = cwd {
        cmd.current_dir(dunce::simplified(dir));
    }
    cmd
}

/// Why a foreground command could not be run.
fn command_error(program: &str, err: std::io::Error) -> anyhow::Error {
    if err.kind() == std::io::ErrorKind::NotFound {
        return anyhow!("could not run command `{program}`: it was not found in PATH");
    }
    anyhow!("could not run command `{program}`: {err}")
}

/// Runs an `encore worktree` subcommand.
fn run_worktree(cmd: WorktreeCommands) -> anyhow::Result<()> {
    match cmd {
        WorktreeCommands::List => run_worktree_ls(),
        WorktreeCommands::Resolve { reference, root } => run_worktree_resolve(reference, root),
    }
}

/// Runs `encore worktree list`, listing the current app's tracked worktrees.
fn run_worktree_ls() -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let worktrees = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        // Which app this checkout is one of is the daemon's to say; asking
        // how it stands is also what has the daemon take note of it.
        let here = api
            .workspaces
            .get_state(v3::GetStateRequest {
                workspace: workspace(&app_root, None),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Workspaces.GetState", err))?
            .into_owned();
        let apps = api
            .apps
            .list(v3::ListAppsRequest::default())
            .await
            .map_err(|err| api_error("Apps.List", err))?
            .into_owned()
            .apps;
        let app = apps.into_iter().find(|app| app.id == here.app_id);
        anyhow::Ok(app.map(|app| app.workspaces).unwrap_or_default())
    })?;

    if worktrees.is_empty() {
        println!("no worktrees tracked for this app yet");
        return Ok(());
    }
    let seen = |unix_ms: u64| {
        chrono::DateTime::from_timestamp_millis(unix_ms as i64)
            .map(|at| at.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default()
    };
    let rows = worktrees
        .iter()
        .map(|w| {
            vec![
                w.name.clone(),
                w.vcs.clone(),
                w.app_root.clone(),
                seen(w.last_seen_unix_ms),
            ]
        })
        .collect();
    print_table(&["NAME", "VCS", "ROOT", "LAST SEEN"], rows);
    Ok(())
}

/// Runs `encore worktree resolve <ref>`, resolving an `<app-id>#<worktree-name>`
/// reference to its app root and infra namespace.
fn run_worktree_resolve(reference: String, root_only: bool) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let resp = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        // A workspace named by its reference says, among how it stands, which
        // one it is and where.
        let named = v3::WorkspaceRef {
            by: Some(v3::__buffa::oneof::workspace_ref::By::Ref(reference)),
            ..Default::default()
        };
        let resp = api
            .workspaces
            .get_state(v3::GetStateRequest {
                workspace: buffa::MessageField::some(named),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Workspaces.GetState", err))?
            .into_owned();
        anyhow::Ok(resp)
    })?;

    if root_only {
        println!("{}", resp.app_root);
    } else {
        print_table(
            &["APP", "WORKTREE", "NAMESPACE", "ROOT"],
            vec![vec![
                resp.app_id,
                resp.workspace,
                resp.namespace,
                resp.app_root,
            ]],
        );
    }
    Ok(())
}

/// Runs an `encore object` subcommand.
fn run_objects(cmd: ObjectCommands) -> anyhow::Result<()> {
    match cmd {
        ObjectCommands::ListBuckets { namespace } => run_objects_list_buckets(namespace),
        ObjectCommands::List {
            bucket,
            namespace,
            prefix,
            limit,
            recursive,
        } => run_objects_list(bucket, namespace, prefix, limit, recursive),
        ObjectCommands::Stat {
            bucket,
            namespace,
            key,
        } => run_objects_stat(bucket, namespace, key),
        ObjectCommands::Cat {
            bucket,
            namespace,
            key,
        } => run_objects_cat(bucket, namespace, key),
        ObjectCommands::Download {
            bucket,
            namespace,
            key,
            dest,
        } => run_objects_download(bucket, namespace, key, dest),
        ObjectCommands::Upload {
            bucket,
            namespace,
            src,
            key,
        } => run_objects_upload(bucket, namespace, src, key),
        ObjectCommands::Rm {
            bucket,
            namespace,
            key,
            prefix,
            recursive,
        } => run_objects_rm(bucket, namespace, key, prefix, recursive),
        ObjectCommands::Du {
            bucket,
            namespace,
            prefix,
        } => run_objects_du(bucket, namespace, prefix),
    }
}

/// Runs `encore object list-buckets`, printing the app's buckets and usage.
fn run_objects_list_buckets(namespace: Option<String>) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let buckets = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .objects
            .list_buckets(v3::ListBucketsRequest {
                workspace: workspace(&app_root, namespace),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Objects.ListBuckets", err))?
            .into_owned();
        anyhow::Ok(resp.buckets)
    })?;

    if buckets.is_empty() {
        println!("this application has no object storage buckets");
        return Ok(());
    }
    let yes_no = |b: bool| if b { "yes" } else { "no" }.to_string();
    let rows = buckets
        .iter()
        .map(|b| {
            vec![
                b.name.clone(),
                yes_no(b.versioned),
                yes_no(b.public),
                b.object_count.to_string(),
                human_bytes(b.total_size),
            ]
        })
        .collect();
    print_table(&["NAME", "VERSIONED", "PUBLIC", "OBJECTS", "SIZE"], rows);
    Ok(())
}

/// Runs `encore object list`, printing a bucket's objects (and, in the default
/// folder view, the common key prefixes rolled up under the next `/`).
fn run_objects_list(
    bucket: String,
    namespace: Option<String>,
    prefix: Option<String>,
    limit: u64,
    recursive: bool,
) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let mut resp = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let mut listed = v3::ListObjectsResponse::default();
        loop {
            let page = api
                .objects
                .list(v3::ListObjectsRequest {
                    workspace: workspace(&app_root, namespace.clone()),
                    bucket: bucket.clone(),
                    prefix: prefix.clone().unwrap_or_default(),
                    recursive,
                    page_token: std::mem::take(&mut listed.next_page_token),
                    ..Default::default()
                })
                .await
                .map_err(|err| api_error("Objects.List", err))?
                .into_owned();
            listed.objects.extend(page.objects);
            listed.prefixes.extend(page.prefixes);
            if page.next_page_token.is_empty() {
                break;
            }
            listed.next_page_token = page.next_page_token;
        }
        anyhow::Ok(listed)
    })?;
    // `--limit` caps the objects shown and leaves the folders whole, so it is
    // applied here to the whole listing rather than asked for as a page,
    // which counts both.
    let truncated = limit > 0 && resp.objects.len() as u64 > limit;
    if truncated {
        resp.objects.truncate(limit as usize);
    }

    if resp.objects.is_empty() && resp.prefixes.is_empty() {
        println!("no objects found");
        return Ok(());
    }
    let mut rows: Vec<Vec<String>> = Vec::new();
    // Common prefixes ("folders") first, then objects.
    for p in &resp.prefixes {
        rows.push(vec![String::new(), String::new(), p.clone()]);
    }
    for o in &resp.objects {
        rows.push(vec![human_bytes(o.size), o.updated.clone(), o.key.clone()]);
    }
    print_table(&["SIZE", "UPDATED", "NAME"], rows);
    if truncated {
        println!(
            "(stopped at the --limit of {limit} objects; narrow with --prefix or raise --limit)"
        );
    }
    Ok(())
}

/// Runs `encore object stat`, printing a single object's metadata.
fn run_objects_stat(bucket: String, namespace: Option<String>, key: String) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let attrs = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .objects
            .stat(v3::StatObjectRequest {
                workspace: workspace(&app_root, namespace),
                bucket,
                key,
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Objects.Stat", err))?
            .into_owned();
        anyhow::Ok(resp.attrs)
    })?;

    let attrs = attrs
        .as_option()
        .ok_or_else(|| anyhow!("daemon returned no object attributes"))?;
    println!("key:           {}", attrs.key);
    println!(
        "size:          {} ({} bytes)",
        human_bytes(attrs.size),
        attrs.size
    );
    if !attrs.content_type.is_empty() {
        println!("content-type:  {}", attrs.content_type);
    }
    if !attrs.etag.is_empty() {
        println!("etag:          {}", attrs.etag);
    }
    if attrs.generation != 0 {
        println!("generation:    {}", attrs.generation);
    }
    if !attrs.time_created.is_empty() {
        println!("created:       {}", attrs.time_created);
    }
    if !attrs.updated.is_empty() {
        println!("updated:       {}", attrs.updated);
    }
    Ok(())
}

/// Runs `encore object cat`, streaming an object's contents to stdout.
fn run_objects_cat(bucket: String, namespace: Option<String>, key: String) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let mut contents = object_contents(&api, &app_root, bucket, namespace, key).await?;
        let mut stdout = std::io::stdout();
        while let Some(chunk) = contents.chunk().await.context("read object contents")? {
            stdout.write_all(&chunk)?;
        }
        stdout.flush()?;
        anyhow::Ok(())
    })
}

/// Runs `encore object download`, streaming an object's contents to a local
/// file.
fn run_objects_download(
    bucket: String,
    namespace: Option<String>,
    key: String,
    dest: Option<PathBuf>,
) -> anyhow::Result<()> {
    // A trailing path segment of the key is the natural default file name,
    // as long as it is one: a key's segment can be "..", or, on Windows, hold
    // a separator or a drive.
    let base = key
        .rsplit('/')
        .find(|s| !s.is_empty())
        .filter(|s| {
            let mut parts = Path::new(s).components();
            matches!(
                (parts.next(), parts.next()),
                (Some(std::path::Component::Normal(name)), None) if name == *s
            )
        })
        .unwrap_or("download");
    let dest = match dest {
        Some(p) if p.is_dir() => p.join(base),
        Some(p) => p,
        None => PathBuf::from(base),
    };

    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let written = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let mut contents = object_contents(&api, &app_root, bucket, namespace, key.clone()).await?;

        let mut file =
            std::fs::File::create(&dest).with_context(|| format!("create {}", dest.display()))?;
        let mut total = 0u64;
        while let Some(chunk) = contents.chunk().await.context("read object contents")? {
            file.write_all(&chunk)?;
            total += chunk.len() as u64;
        }
        file.flush()?;
        anyhow::Ok(total)
    })?;

    println!(
        "downloaded {key} -> {} ({})",
        dest.display(),
        human_bytes(written)
    );
    Ok(())
}

/// Runs `encore object upload`, streaming a local file's contents into a
/// bucket.
fn run_objects_upload(
    bucket: String,
    namespace: Option<String>,
    src: PathBuf,
    key: Option<String>,
) -> anyhow::Result<()> {
    let key = key.unwrap_or_else(|| {
        src.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("upload")
            .to_string()
    });
    let data = std::fs::read(&src).with_context(|| format!("read {}", src.display()))?;

    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let size = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        // An object's bytes go to a URL the daemon gives, not through the API.
        let url = api
            .objects
            .upload_url(v3::UploadUrlRequest {
                workspace: workspace(&app_root, namespace),
                bucket: bucket.clone(),
                key: key.clone(),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Objects.UploadUrl", err))?
            .into_owned()
            .url;
        let size = data.len() as u64;
        let stored = encore_platform::tls::http_client()
            .build()
            .context("build the HTTP client")?
            .put(&url)
            .body(data)
            .send()
            .await
            .context("send the object to the daemon")?;
        if !stored.status().is_success() {
            let said = stored.text().await.unwrap_or_default();
            return Err(anyhow!("upload object: {said}"));
        }
        anyhow::Ok(size)
    })?;

    println!(
        "uploaded {} -> {bucket}/{key} ({})",
        src.display(),
        human_bytes(size)
    );
    Ok(())
}

/// Runs `encore object rm`, deleting one object or, with `--prefix`/`--recursive`,
/// a set of objects.
fn run_objects_rm(
    bucket: String,
    namespace: Option<String>,
    key: Option<String>,
    prefix: Option<String>,
    recursive: bool,
) -> anyhow::Result<()> {
    // A prefix, or --recursive, deletes a set of objects; otherwise exactly
    // one key, which must be given.
    let prefix = prefix.unwrap_or_default();
    let by_prefix = recursive || !prefix.is_empty();
    let key = key.unwrap_or_default();
    if !by_prefix && key.is_empty() {
        return Err(anyhow!(
            "an object key is required (use --recursive to delete multiple objects)"
        ));
    }

    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let deleted = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .objects
            .delete(v3::DeleteObjectsRequest {
                workspace: workspace(&app_root, namespace),
                bucket: bucket.clone(),
                keys: if by_prefix {
                    Vec::new()
                } else {
                    vec![key.clone()]
                },
                prefix,
                recursive: by_prefix,
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Objects.Delete", err))?
            .into_owned();
        anyhow::Ok(resp.deleted)
    })?;
    // The API passes over a key that is not there; asked to delete one object
    // by name, that it was not there is the answer.
    if !by_prefix && deleted == 0 {
        return Err(anyhow!("object {key:?} not found in bucket {bucket:?}"));
    }

    let noun = if deleted == 1 { "object" } else { "objects" };
    println!("deleted {deleted} {noun}");
    Ok(())
}

/// Runs `encore object du`, printing the object count and total size.
fn run_objects_du(
    bucket: String,
    namespace: Option<String>,
    prefix: Option<String>,
) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let (count, size) = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .objects
            .usage(v3::ObjectUsageRequest {
                workspace: workspace(&app_root, namespace),
                bucket,
                prefix: prefix.unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Objects.Usage", err))?
            .into_owned();
        anyhow::Ok((resp.object_count, resp.total_size))
    })?;

    let noun = if count == 1 { "object" } else { "objects" };
    println!(
        "{} ({} bytes) across {count} {noun}",
        human_bytes(size),
        size
    );
    Ok(())
}

/// The contents of an object, to be read a chunk at a time. An object's bytes
/// do not go through the API: it gives a URL to read them from.
async fn object_contents(
    api: &api::Client,
    app_root: &Path,
    bucket: String,
    namespace: Option<String>,
    key: String,
) -> anyhow::Result<reqwest::Response> {
    let url = api
        .objects
        .download_url(v3::DownloadUrlRequest {
            workspace: workspace(app_root, namespace),
            bucket,
            key,
            ..Default::default()
        })
        .await
        .map_err(|err| api_error("Objects.DownloadUrl", err))?
        .into_owned()
        .url;
    let contents = encore_platform::tls::http_client()
        .build()
        .context("build the HTTP client")?
        .get(&url)
        .send()
        .await
        .context("read the object from the daemon")?;
    if !contents.status().is_success() {
        let said = contents.text().await.unwrap_or_default();
        return Err(anyhow!("read object: {said}"));
    }
    Ok(contents)
}

/// Formats a byte count in human-readable binary units (e.g. "1.2 KiB").
fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Prints `rows` as a left-aligned, two-space-separated table under `headers`.
/// Trailing whitespace on each line is trimmed so blank cells don't dangle.
fn print_table(headers: &[&str], rows: Vec<Vec<String>>) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(i) {
                *w = (*w).max(cell.chars().count());
            }
        }
    }
    let render = |cells: &[String]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{:<width$}", c, width = widths[i]))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    let header_cells: Vec<String> = headers.iter().map(|h| h.to_string()).collect();
    println!("{}", render(&header_cells));
    for row in &rows {
        println!("{}", render(row));
    }
}

/// Which session `encore run` attaches to.
enum Attaching {
    /// This checkout's, opened if it is not: `encore run`.
    Workspace(RunArgs),
    /// A new one for this checkout, in place of the one open: `encore run
    /// new`.
    New(RunArgs),
    /// One that is open: this checkout's, or the one `target` names. `encore
    /// run attach`.
    Open {
        target: Option<String>,
        client: ClientArgs,
    },
}

fn run_app_root(
    target: Option<&str>,
    services: &str,
    listen: &[String],
    port: &[String],
) -> anyhow::Result<Option<PathBuf>> {
    // A session named by ref or id can belong to another checkout.
    if target.is_some() {
        return Ok(None);
    }
    let app_root = find_app_root()?;
    // Validate the service-set expression locally so syntax errors fail
    // fast, before involving the daemon. Resolve the app's config so
    // aliases are honored exactly as the daemon will; the daemon
    // re-parses and evaluates it against the parsed application. An
    // empty string means "use the default".
    if !services.is_empty() {
        encore_lib::settings::ResolvedSettings::for_app(&app_root)
            .context("load app settings")?
            .parse_service_set(services)
            .with_context(|| format!("invalid --services expression {services:?}"))?;
    }
    // Likewise check `--listen`/`--port` locally so a typo, or a port for
    // a gateway, fails before we involve the daemon. The daemon folds
    // them together with the app's `run.listen` config again, which is
    // where the precedence lives.
    encore_lib::settings::listen::parse_entries(listen, false).context("invalid --listen value")?;
    encore_lib::settings::listen::parse_entries(port, true).context("invalid --port value")?;
    let configured = encore_lib::settings::ResolvedSettings::for_app(&app_root)
        .ok()
        .and_then(|settings| settings.run_listen().ok())
        .unwrap_or_else(|| "127.0.0.1:4000".to_string());
    if let Err(err @ encore_lib::settings::listen::ListenAddrError::GatewayPort { .. }) =
        encore_lib::settings::listen::plan(&configured, listen, port)
    {
        anyhow::bail!("{err}");
    }
    Ok(Some(app_root))
}

/// Runs the application via the daemon, attaching to its session as
/// `attaching` says, streaming its output to the terminal, and returns the
/// command's exit code.
fn run_run(attaching: Attaching) -> anyhow::Result<i32> {
    use encore_run_tui::Exit;

    let (client, opening, target, choice) = match attaching {
        Attaching::Workspace(args) => (
            args.client,
            Some((args.listen, args.port, args.redact, args.background)),
            None,
            v3::SessionChoice::SESSION_CHOICE_UNSPECIFIED,
        ),
        Attaching::New(args) => (
            args.client,
            Some((args.listen, args.port, args.redact, args.background)),
            None,
            v3::SessionChoice::SESSION_CHOICE_NEW,
        ),
        Attaching::Open { target, client } => {
            (client, None, target, v3::SessionChoice::SESSION_CHOICE_OPEN)
        }
    };
    let ClientArgs {
        services,
        watch,
        ui,
        json,
    } = client;
    let (listen, port, redact, background) = opening.unwrap_or_default();
    let services = services.unwrap_or_default();
    let mut status = run_status::RunStatus::new(json, background);

    // The TUI both draws and reads keys, so it needs a terminal on each half.
    // `--ui=plain` is the way out for anyone who wants the line-by-line log on
    // a terminal — piping already gets it.
    let is_tty = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    let interactive = (is_tty && !json) || background;
    let use_tui = match ui {
        _ if json || background => false,
        UiMode::Plain => false,
        UiMode::Auto => is_tty,
        UiMode::Tui if is_tty => true,
        UiMode::Tui => {
            eprintln!("encore: --ui=tui needs an interactive terminal; using plain output");
            false
        }
    };

    let result = runtime()?.block_on(async {
        let show_progress = interactive && std::io::stderr().is_terminal();
        // Keep listening while rendering a frame or printing a batch of logs.
        // Re-registering on every select can lose Ctrl+C between iterations.
        let interrupt = encore_os::signal::interrupt();
        tokio::pin!(interrupt);
        let (api, app_root, workspace) = tokio::select! {
            biased;
            Ok(()) = &mut interrupt, if interactive => {
                eprintln!("Cancelled");
                return Ok(0);
            }
            result = async {
                status.start();
                let socket_path = crate::daemon::default_socket_path()?;
                let app_root = run_app_root(target.as_deref(), &services, &listen, &port)?;
                let _connecting = show_progress.then(|| term::Spinner::start("Connecting to Encore"));
                let api = daemon_api(&socket_path).await;
                // Let an interrupt queued during synchronous daemon startup win.
                tokio::task::yield_now().await;
                let api = api?;
                let workspace = match (&target, &app_root) {
                    (Some(target), _) => session_workspace(&api, target).await?,
                    (None, Some(app_root)) => api::workspace_at(app_root),
                    (None, None) => unreachable!("a run names a session or is in a checkout"),
                };
                anyhow::Ok((api, app_root, workspace))
            } => result?,
        };
        // Keep the handshake alive on the first interrupt. Only the daemon
        // knows whether this invocation opened the app, and the reply gives
        // us the exact session to stop, even during startup.
        let mut progress = show_progress.then(|| term::Spinner::start("Parsing app"));
        let mut cancelled = false;
        let attachment = {
            let (phases, mut phase_rx) = tokio::sync::mpsc::unbounded_channel();
            let start = run_client::attach(
                api,
                workspace,
                run_client::Options {
                    services: services.clone(),
                    watch,
                    listen: listen.clone(),
                    port: port.clone(),
                    session: choice,
                    redact,
                    // The daemon renders diagnostics, so it can't see our
                    // terminal; whether to show their ANSI color is ours to say.
                    // The TUI draws text into ratatui cells, where ANSI would
                    // show as literal escapes, so it takes them plain.
                    color: !use_tui && term::colors_enabled_stderr(),
                    interactive,
                },
                phases,
            );
            tokio::pin!(start);
            loop {
                tokio::select! {
                    biased;
                    signal = &mut interrupt, if interactive => {
                        signal?;
                        if cancelled {
                            return Ok(130);
                        }
                        cancelled = true;
                        interrupt.set(encore_os::signal::interrupt());
                        progress.take();
                        progress = show_progress.then(|| term::Spinner::start(
                            "Cancelling · Ctrl+C again to exit immediately"
                        ));
                    }
                    result = &mut start => break result,
                    Some(phase) = phase_rx.recv(), if show_progress && !cancelled => {
                        progress.take();
                        progress = Some(term::Spinner::start(phase));
                    }
                }
            }
        };
        drop(progress);
        let attachment = attachment.map_err(attach_error)?;
        let run = attachment.run;
        if cancelled {
            return run.finish(Exit::Cancel).await;
        }
        if background {
            return run.finish(Exit::Background).await;
        }
        let req_tx = attachment.commands;
        let mut stream = status.follow(attachment.messages);
        // The checkout the session is of, as the daemon says.
        let app_root = match attachment.app_root.as_os_str().is_empty() {
            true => app_root.unwrap_or_default(),
            false => attachment.app_root,
        };
        // The terminal returns the user's choice. Keep the stream open
        // until the daemon has decided what can stop or taken over the run.
        if use_tui {
            let (ev_tx, ev_rx) = tokio::sync::mpsc::channel::<encore_run_tui::Stamped>(256);
            let (cmd_tx, mut cmd_rx) =
                tokio::sync::mpsc::unbounded_channel::<encore_run_tui::TuiCommand>();

            // The TUI draws on the alternate screen, which the terminal discards
            // when it exits — so anything it showed about a failure is gone by
            // the time the user can read it. Keep the run-level diagnostics here
            // and reprint them on the restored screen if the run ends badly.
            let diagnostics = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let reader = {
                let diagnostics = diagnostics.clone();
                // The reader must not keep its own stream alive after we leave.
                let rebuild_tx = req_tx.downgrade();
                let mut changes = crate::run_ui::ChangeFollower::default();
                tokio::spawn(async move {
                    // Whether the last message was a fatal diagnostic: the
                    // notice right after one is its "try `encore explain`"
                    // trailer.
                    let mut after_fatal = false;
                    loop {
                        let msg = match stream.recv().await {
                            Some(Ok(msg)) => msg,
                            None => break,
                            // A transport/status error ends the run and must not
                            // vanish: record it like any other diagnostic.
                            Some(Err(failed)) => {
                                diagnostics
                                    .lock()
                                    .unwrap()
                                    .push(format!("run stream failed: {failed}"));
                                break;
                            }
                        };
                        match &msg.msg {
                            // Run-level output (no unit tag) is the run's own
                            // narration; it says on stderr only what went
                            // wrong, which is where a startup failure is
                            // reported. A service's own logs are its business.
                            Some(run_message::Msg::Output(out))
                                if out.unit.is_empty() && !out.stderr.is_empty() =>
                            {
                                let text = String::from_utf8_lossy(&out.stderr);
                                diagnostics
                                    .lock()
                                    .unwrap()
                                    .extend(text.lines().map(str::to_string));
                            }
                            Some(run_message::Msg::Output(out))
                                if after_fatal && out.unit.is_empty() && out.notice =>
                            {
                                let text = String::from_utf8_lossy(&out.stdout);
                                diagnostics
                                    .lock()
                                    .unwrap()
                                    .extend(text.lines().map(str::to_string));
                            }
                            // The app is served after all: what kept it from
                            // being, an edit has fixed.
                            Some(run_message::Msg::Started(_)) => {
                                diagnostics.lock().unwrap().clear();
                            }
                            // A fatal diagnostic is why nothing ran.
                            Some(run_message::Msg::Diagnostic(d)) if d.fatal => {
                                let text = if d.rendered.is_empty() {
                                    &d.summary
                                } else {
                                    &d.rendered
                                };
                                diagnostics
                                    .lock()
                                    .unwrap()
                                    .extend(text.lines().map(str::to_string));
                            }
                            _ => {}
                        }
                        after_fatal = matches!(
                            &msg.msg,
                            Some(run_message::Msg::Diagnostic(d)) if d.fatal
                        );
                        // The source changed and left something stale: ask for
                        // the rebuild, since nothing else will.
                        if let Some(request) = changes.observe(&msg)
                            && let Some(tx) = rebuild_tx.upgrade()
                        {
                            let _ = tx.send(request).await;
                        }
                        if let Some(ev) = crate::run_ui::to_event(msg) {
                            // Keep draining until FinishRun replies.
                            let _ = ev_tx.send(ev).await;
                        }
                    }
                })
            };
            let commands = req_tx.clone();
            let commander = tokio::spawn(async move {
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        encore_run_tui::TuiCommand::Run(command) => {
                            if commands
                                .send(crate::run_ui::to_request(command))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        encore_run_tui::TuiCommand::OpenUrl(url) => {
                            // Over SSH the browser would open on the wrong
                            // machine: the hyperlink is the way there, on a
                            // modifier-click the terminal handles itself.
                            if !crate::browser::is_ssh_session() {
                                tokio::task::spawn_blocking(move || crate::browser::open(&url));
                            }
                        }
                    }
                }
            });

            let outcome = encore_run_tui::run(ev_rx, cmd_tx, app_root, run.opened)
                .await
                .context("run TUI")?;
            commander.abort();
            let code = run.finish(outcome.exit).await?;
            if let Exit::Ended(code) = outcome.exit {
                status.ended(Some(code));
            }
            reader.abort();
            if code != 0 {
                for line in diagnostics.lock().unwrap().iter() {
                    eprintln!("{line}");
                }
            }
            for problem in outcome.problems.iter().take(3) {
                eprintln!("  ✗ {problem}");
            }
            if outcome.problems.len() > 3 {
                eprintln!("  … and {} more", outcome.problems.len() - 3);
            }
            return Ok(code);
        }

        if interactive {
            let action = if run.opened { "stop" } else { "leave" };
            let state = if run.opened { "Starting" } else { "Joining" };
            eprintln!("{state} {} · Ctrl+C to {action}", run.name);
        }
        let mut changes = crate::run_ui::ChangeFollower::default();
        let mut sender = Some(req_tx);
        let mut started = false;

        // Not drawn, so printed: the same events, put in an order where each
        // request (and startup, and reload) reads as one piece, then written as
        // NDJSON or as text.
        let format = if json {
            crate::run_log::Format::Json
        } else {
            crate::run_log::Format::pretty(term::colors_enabled_stdout())
        };
        let mut renderer = crate::run_log::Renderer::new(format);
        let mut ticker = tokio::time::interval(crate::run_log::TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let print = |lines: Vec<String>| -> std::io::Result<()> {
            if lines.is_empty() {
                return Ok(());
            }
            let mut stdout = std::io::stdout().lock();
            for line in lines {
                writeln!(stdout, "{line}")?;
            }
            stdout.flush()
        };
        let mut code = None;

        loop {
            tokio::select! {
                signal = &mut interrupt => {
                    signal?;
                    if interactive {
                        print(renderer.finish())?;
                        let exit = if !run.opened {
                            Exit::Leave
                        } else if started {
                            Exit::Interrupt
                        } else {
                            Exit::Cancel
                        };
                        return run.finish(exit).await;
                    }
                    // Pipes and JSON keep their existing stream and exit
                    // records. The first interrupt closes our end gracefully.
                    if sender.take().is_none() {
                        return Ok(130);
                    }
                    interrupt.set(encore_os::signal::interrupt());
                }
                msg = stream.recv() => {
                    let msg = match msg {
                        Some(Ok(msg)) => msg,
                        Some(Err(failed)) => return Err(anyhow!("read Run output: {failed}")),
                        None => break,
                    };
                    if let Some(run_message::Msg::Exit(exit)) = &msg.msg {
                        code = Some(exit.code);
                    }
                    started |= matches!(msg.msg, Some(run_message::Msg::Started(_)));
                    // The source changed and left something stale: ask for the
                    // rebuild, since nothing else will.
                    if let Some(request) = changes.observe(&msg)
                        && let Some(tx) = &sender {
                            let _ = tx.send(request).await;
                        }
                    if let Some(event) = crate::run_ui::to_event(msg) {
                        print(renderer.push(&event))?;
                    }
                }
                // Some of what is held back is only waiting for time to pass.
                _ = ticker.tick() => print(renderer.tick())?,
            }
        }
        print(renderer.finish())?;

        status.ended(code);
        anyhow::Ok(code.unwrap_or_default())
    });
    status.finish(&result);
    result
}

/// Runs `encore status`: prints what the app is doing right now.
fn run_status(json: bool) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let (state, mcp_url, session) = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let state = api
            .workspaces
            .get_state(v3::GetStateRequest {
                workspace: workspace(&app_root, None),
                ..Default::default()
            })
            .await
            .map_err(said)?
            .into_owned();
        // Shown by what shows the daemon's own state message, which this is on
        // the wire.
        let shown = api::down::<_, crate::daemon::pb::WorkspaceState>(&state);
        anyhow::Ok((shown, state.mcp_url, state.session))
    })?;
    let mcp_url = Some(mcp_url.as_str()).filter(|url| !url.is_empty());
    let session = Some(session.as_str()).filter(|session| !session.is_empty());
    if json {
        println!("{}", run_ui::state_json(&state, mcp_url, session));
    } else {
        print!("{}", run_ui::state_text(&state, mcp_url, session));
    }
    Ok(())
}

/// Runs `encore run stop`: stops the session `target` names, or this
/// checkout's, if it has one.
fn run_stop(target: Option<String>) -> anyhow::Result<()> {
    match target {
        Some(session) => stop_session(Target::Session(session.clone()))?
            .then_some(())
            .ok_or_else(|| {
                anyhow!(
                    "no session {session:?} found (run `encore run list` to list open sessions)"
                )
            }),
        None => {
            let app_root = find_app_root()?;
            let workspace = workspace(&app_root, None).as_option().cloned();
            if !stop_session(Target::from(workspace.unwrap_or_default()))? {
                println!("nothing to stop: no session is open for this app");
            }
            Ok(())
        }
    }
}

/// The workspace whose session `target` names, for `encore run attach`: a
/// session's id (`s-4f2a9c`), or a workspace's ref (`shop#pr-123`), which
/// the daemon looks up.
async fn session_workspace(
    api: &api::Client,
    target: &str,
) -> anyhow::Result<buffa::MessageField<v3::WorkspaceRef>> {
    let listed = api
        .sessions
        .list(v3::ListSessionsRequest::default())
        .await
        .map_err(said)?
        .into_owned();
    if let Some(session) = listed.sessions.iter().find(|s| s.id == target) {
        let state = session.state.as_option().cloned().unwrap_or_default();
        if session.test {
            anyhow::bail!(
                "{target} is the test session for {} and is reserved for system tests; \
                 `encore run attach` cannot attach to it",
                state.app_root
            );
        }
        return Ok(api::workspace_at(Path::new(&state.app_root)));
    }
    Ok(buffa::MessageField::some(v3::WorkspaceRef {
        by: Some(v3::__buffa::oneof::workspace_ref::By::Ref(
            target.to_string(),
        )),
        ..Default::default()
    }))
}

/// What attaching was refused for, as the CLI reports it: what the daemon
/// said, when it is about the session — none open, or one open where the
/// flags do not say.
fn attach_error(err: connectrpc::ConnectError) -> anyhow::Error {
    use connectrpc::ErrorCode as C;
    match err.code {
        C::NotFound | C::FailedPrecondition | C::InvalidArgument => said(err),
        _ => api_error("Workspaces.Attach", err),
    }
}

fn run_mcp(cmd: Option<McpCommands>) -> anyhow::Result<()> {
    match cmd {
        Some(McpCommands::Login) => mcp_stdio::login(),
        Some(McpCommands::List { json }) => list_mcp_clients(json),
        Some(McpCommands::Stdio { url }) => mcp_stdio::run(&url),
        None => mcp_stdio::unified(),
    }
}

/// Runs `encore mcp list`.
fn list_mcp_clients(json: bool) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let clients = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let listed = api
            .mcp_clients
            .list(v3::ListMcpClientsRequest::default())
            .await
            .map_err(said)?
            .into_owned();
        anyhow::Ok(listed.clients)
    })?;
    if json {
        let clients: Vec<serde_json::Value> = clients.iter().map(mcp_client_json).collect();
        println!("{}", serde_json::to_string_pretty(&clients)?);
        return Ok(());
    }
    if clients.is_empty() {
        println!("no MCP clients have connected to an app on this machine yet");
        return Ok(());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default();
    let ago = |ms: u64| format!("{} ago", age(now.saturating_sub(ms)));
    let rows = clients
        .iter()
        .map(|client| {
            vec![
                client.name.clone(),
                client.version.clone(),
                client.workspace.clone(),
                ago(client.first_seen_unix_ms),
                ago(client.last_seen_unix_ms),
            ]
        })
        .collect();
    print_table(
        &["CLIENT", "VERSION", "WORKSPACE", "FIRST SEEN", "LAST SEEN"],
        rows,
    );
    Ok(())
}

/// A client as `encore mcp list --json` prints it.
fn mcp_client_json(client: &v3::McpClient) -> serde_json::Value {
    serde_json::json!({
        "name": client.name,
        "version": client.version,
        "workspace": client.workspace,
        "first_seen_unix_ms": client.first_seen_unix_ms,
        "last_seen_unix_ms": client.last_seen_unix_ms,
    })
}

/// Runs `encore run list`.
fn list_sessions(json: bool) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let sessions = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let listed = api
            .sessions
            .list(v3::ListSessionsRequest::default())
            .await
            .map_err(said)?
            .into_owned();
        anyhow::Ok(listed.sessions)
    })?;
    if json {
        let sessions: Vec<serde_json::Value> = sessions.iter().map(session_json).collect();
        println!("{}", serde_json::to_string_pretty(&sessions)?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!("no open sessions");
        return Ok(());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default();
    let rows = sessions
        .iter()
        .map(|session| {
            let state = session.state.as_option().cloned().unwrap_or_default();
            let running = state.units.iter().filter(|u| unit_running(u)).count();
            vec![
                session.id.clone(),
                state.app_id.clone(),
                // A workspace's test session is listed beside its own.
                match session.test {
                    true => format!("{} (test)", state.workspace),
                    false => state.workspace.clone(),
                },
                state.namespace.clone(),
                match session.app_url.as_str() {
                    "" => "-".to_string(),
                    url => url.to_string(),
                },
                format!("{running}/{}", state.units.len()),
                state.clients.len().to_string(),
                state.problems.len().to_string(),
                age(now.saturating_sub(session.started_unix_ms)),
            ]
        })
        .collect();
    print_table(
        &[
            "SESSION",
            "APP",
            "WORKSPACE",
            "NAMESPACE",
            "APP PORT",
            "RUNNING",
            "CLIENTS",
            "PROBLEMS",
            "UP",
        ],
        rows,
    );
    Ok(())
}

/// Whether a unit (a service or frontend) is up, or on its way.
fn unit_running(unit: &v3::UnitState) -> bool {
    use v3::UnitStatus as S;
    !matches!(
        unit.state.as_known(),
        Some(S::UNIT_STATUS_INACTIVE | S::UNIT_STATUS_FAILED | S::UNIT_STATUS_UNSPECIFIED) | None
    )
}

/// A unit's status, in a word.
fn unit_status(unit: &v3::UnitState) -> &'static str {
    use v3::UnitStatus as S;
    match unit.state.as_known() {
        Some(S::UNIT_STATUS_INACTIVE) => "inactive",
        Some(S::UNIT_STATUS_STARTING) => "starting",
        Some(S::UNIT_STATUS_ACTIVE) => "active",
        Some(S::UNIT_STATUS_RELOADING) => "reloading",
        Some(S::UNIT_STATUS_STOPPING) => "stopping",
        Some(S::UNIT_STATUS_FAILED) => "failed",
        Some(S::UNIT_STATUS_BUILDING) => "building",
        Some(S::UNIT_STATUS_UNSPECIFIED) | None => "unknown",
    }
}

/// A session as `encore run list --json` prints it.
fn session_json(session: &v3::Session) -> serde_json::Value {
    let state = session.state.as_option().cloned().unwrap_or_default();
    let units: Vec<serde_json::Value> = state
        .units
        .iter()
        .map(|unit| {
            serde_json::json!({
                "name": unit.name,
                "frontend": unit.frontend,
                "state": unit_status(unit),
                "port": unit.port,
            })
        })
        .collect();
    serde_json::json!({
        "id": session.id,
        "started_unix_ms": session.started_unix_ms,
        "app_id": state.app_id,
        "app_root": state.app_root,
        "workspace": state.workspace,
        "test": session.test,
        "ref": state.r#ref,
        "namespace": state.namespace,
        "app_url": session.app_url,
        "units": units,
        "clients": state.clients.len(),
        "problems": state.problems.len(),
        "mcp_url": state.mcp_url,
    })
}

/// How long ago something `ms` milliseconds old began: `45s`, `12m`, `3h`,
/// `2d`.
fn age(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// Stops the session `target` names, and says what was stopped. False when
/// there is no such session.
fn stop_session(target: Target) -> anyhow::Result<bool> {
    let socket_path = crate::daemon::default_socket_path()?;
    let stopped = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let stopped = api
            .sessions
            .stop(v3::StopSessionRequest {
                target: Some(target),
                ..Default::default()
            })
            .await;
        match stopped {
            Ok(stopped) => anyhow::Ok(Some(stopped.into_owned())),
            Err(err) if err.code == connectrpc::ErrorCode::NotFound => Ok(None),
            Err(err) => Err(said(err)),
        }
    })?;
    let Some(stopped) = stopped else {
        return Ok(false);
    };
    use v3::PostgresClusterStop as P;
    // Unset when only what the checkout ran for its tests was stopped.
    if let Some(session) = stopped.session.as_option() {
        let state = session.state.as_option().cloned().unwrap_or_default();
        println!(
            "stopped session {} ({} · workspace {} · namespace {})",
            session.id, state.app_id, state.workspace, state.namespace
        );
    }
    match stopped.postgres_cluster.as_known() {
        Some(P::POSTGRES_CLUSTER_STOP_STOPPED) => {
            println!("stopped Postgres cluster (database data preserved)")
        }
        Some(P::POSTGRES_CLUSTER_STOP_IN_USE) => {
            println!("left Postgres cluster running (active connections remain)")
        }
        Some(P::POSTGRES_CLUSTER_STOP_EXTERNAL) => {
            println!("left external Postgres cluster running (not managed by Encore)")
        }
        _ => {}
    }
    if let Some(session) = stopped.test_session.as_option() {
        println!("stopped its test session {}", session.id);
    }
    match stopped.test_postgres_cluster.as_known() {
        Some(P::POSTGRES_CLUSTER_STOP_DESTROYED) => println!(
            "destroyed its test postgres cluster; the next `encore test` makes its databases again"
        ),
        Some(P::POSTGRES_CLUSTER_STOP_IN_USE) => {
            println!("left its test postgres cluster running: an `encore test` run is using it")
        }
        _ => {}
    }
    Ok(true)
}

/// Reads the events of one of the app's sessions back from the daemon — 0 the
/// latest, 1 the one before it — in the order they happened.
fn stored_session(session: usize) -> anyhow::Result<Vec<encore_run_model::Stamped>> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let mut events = Vec::new();
        let mut after = None;
        loop {
            let page = api
                .telemetry
                .query(v3::QueryEventsRequest {
                    workspace: workspace(&app_root, None),
                    session: Some(session as u32),
                    after,
                    ..Default::default()
                })
                .await
                // The daemon's message says what there is instead.
                .map_err(said)?
                .into_owned();
            after = page.events.last().map(|event| event.seq).or(after);
            events.extend(
                page.events
                    .iter()
                    .map(api::down::<_, crate::daemon::pb::RunMessage>)
                    .filter_map(crate::run_ui::to_event),
            );
            if !page.truncated {
                break;
            }
        }
        anyhow::Ok(events)
    })
}

/// The flattened fields of a `build` subcommand, ready for a `BuildRequest`.
struct BuildArgs {
    services: String,
    concurrency: Option<usize>,
    platform: Option<String>,
    build_config: String,
    group_by_base_image: bool,
    metadata_out: String,
    frontends_out: String,
    frontends: Vec<String>,
    no_frontends: bool,
    build_env: String,
    gateway_urls: GatewayUrlArgs,
    native: bool,
    output: v3::__buffa::oneof::build_request::Output,
    integrations: Vec<String>,
    ui: UiMode,
}

/// Extracts the common build fields (services, concurrency, platform, ui) and
/// builds the output selection from a `build` subcommand, resolving any output
/// directory to an absolute path (the daemon runs elsewhere and defaults relative
/// to the app root).
fn build_output(cmd: BuildCommands) -> anyhow::Result<BuildArgs> {
    use v3::__buffa::oneof::build_request::Output;
    let abs = |output: Option<PathBuf>| -> anyhow::Result<String> {
        Ok(match output {
            Some(path) if path.is_absolute() => path.to_string_lossy().into_owned(),
            Some(path) => std::env::current_dir()
                .context("determine current directory")?
                .join(path)
                .to_string_lossy()
                .into_owned(),
            None => String::new(),
        })
    };
    Ok(match cmd {
        BuildCommands::Dist {
            services,
            output,
            concurrency,
            platform,
            metadata_out,
            frontends_out,
            frontends,
            no_frontends,
            build_env,
            gateway_urls,
            integrations,
            ui,
        } => BuildArgs {
            services: services.unwrap_or_default(),
            concurrency,
            platform,
            build_config: String::new(),
            group_by_base_image: false,
            metadata_out: abs(metadata_out)?,
            frontends_out: abs(frontends_out)?,
            frontends,
            no_frontends,
            build_env: abs(build_env)?,
            gateway_urls,
            native: false,
            output: Output::Dist(Box::new(DistOutput {
                output_dir: abs(output)?,
                ..Default::default()
            })),
            integrations,
            ui,
        },
        BuildCommands::Oci {
            services,
            output,
            tag,
            concurrency,
            platform,
            build_config,
            group_by_base_image,
            metadata_out,
            frontends_out,
            frontends,
            native,
            build_env,
            gateway_urls,
            integrations,
            ui,
        } => BuildArgs {
            services: services.unwrap_or_default(),
            concurrency,
            platform,
            build_config: abs(build_config)?,
            group_by_base_image,
            metadata_out: abs(metadata_out)?,
            frontends_out: abs(frontends_out)?,
            frontends,
            no_frontends: false,
            build_env: abs(build_env)?,
            gateway_urls,
            native,
            output: Output::Oci(Box::new(OciOutput {
                output_dir: abs(output)?,
                tag: tag.unwrap_or_default(),
                ..Default::default()
            })),
            integrations,
            ui,
        },
        BuildCommands::Docker {
            infra_config,
            services,
            tag,
            push,
            concurrency,
            platform,
            build_config,
            group_by_base_image,
            metadata_out,
            native,
            build_env,
            gateway_urls,
            integrations,
            ui,
        } => BuildArgs {
            services: services.unwrap_or_default(),
            concurrency,
            platform,
            build_config: abs(build_config)?,
            group_by_base_image,
            metadata_out: abs(metadata_out)?,
            frontends_out: String::new(),
            frontends: Vec::new(),
            no_frontends: false,
            build_env: abs(build_env)?,
            gateway_urls,
            native,
            output: Output::Docker(Box::new(DockerOutput {
                infra_config: abs(infra_config)?,
                tag,
                push,
                ..Default::default()
            })),
            integrations,
            ui,
        },
        BuildCommands::Infracfg(_) => {
            anyhow::bail!("`encore build infracfg` builds no services")
        }
        BuildCommands::Check(_) => {
            anyhow::bail!("`encore build check` builds no services")
        }
    })
}

/// Builds the selected services via the daemon's structured `Build` stream,
/// rendered by the Build TUI (on a terminal) or as plain lines. The `Build` RPC
/// is a one-way server stream, so dropping it (aborting, or interrupting the CLI)
/// cancels the build — killing the daemon's child processes.
fn run_build(cmd: BuildCommands, status: &mut ProgramStatus) -> anyhow::Result<i32> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;

    let args = build_output(cmd)?;

    // Validate the service-set expression locally so syntax errors fail fast,
    // honoring the app's aliases exactly as the daemon will. An empty string
    // means "build all services".
    if !args.services.is_empty() {
        encore_lib::settings::ResolvedSettings::for_app(&app_root)
            .context("load app settings")?
            .parse_service_set(&args.services)
            .with_context(|| format!("invalid --services expression {:?}", args.services))?;
    }
    // Likewise `--include`; without it the daemon uses the app's setting.
    encore_lib::settings::parse_integrations(&args.integrations).context("invalid --include")?;

    // Resolve the UI mode. The TUI needs both stdout and stdin to be a terminal;
    // `tui` on a non-terminal degrades to plain with a warning rather than a
    // failed `ratatui::init`.
    let is_tty = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    let use_tui = match args.ui {
        UiMode::Plain => false,
        UiMode::Auto => is_tty,
        UiMode::Tui if is_tty => true,
        UiMode::Tui => {
            eprintln!("encore: --ui=tui needs an interactive terminal; using plain output");
            false
        }
    };

    let setup = async {
        let api = daemon_api(&socket_path).await?;

        let mut stream = api
            .builds
            .build(v3::BuildRequest {
                workspace: workspace(&app_root, None),
                services: args.services,
                concurrency: args.concurrency.unwrap_or(0) as u32,
                // In the TUI, the renderer themes diagnostics itself; ANSI would
                // show as literal escapes in a ratatui paragraph. Only ask the
                // daemon for color on the plain path (matching our stderr).
                color: !use_tui && term::colors_enabled_stderr(),
                platform: args.platform.unwrap_or_default(),
                build_config: args.build_config,
                group_by_base_image: args.group_by_base_image,
                metadata_out: args.metadata_out,
                frontends_out: args.frontends_out,
                frontends: args.frontends,
                no_frontends: args.no_frontends,
                build_env: args.build_env,
                gateway_url_template: args.gateway_urls.gateway_url_template.unwrap_or_default(),
                gateway_urls: args.gateway_urls.gateway_urls.into_iter().collect(),
                native: args.native,
                integrations: args.integrations,
                output: Some(args.output),
                // Our environment, for the daemon to build in: toolchains are
                // found on PATH and configured through the environment, so a
                // build must resolve them the same way this shell would.
                environ: std::env::vars().map(|(k, v)| format!("{k}={v}")).collect(),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Builds.Build", err))?;
        Ok(async move || {
            let msg = stream.message().await.ok()??;
            Some(api::down(&msg.to_owned_message()))
        })
    };
    runtime()?.block_on(build_ui::run(
        setup,
        encore_os::signal::interrupt(),
        use_tui,
        status,
    ))
}

/// Runs `encore gen clients`: asks the daemon to regenerate the typed
/// service-to-service clients for the selected consumer services, streaming
/// its output. Returns the process exit code.
fn run_gen_clients(services: Option<String>) -> anyhow::Result<i32> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;

    // Validate the service-set expression locally so syntax errors fail fast,
    // honoring the app's aliases exactly as the daemon will. An empty string
    // means "all services".
    let services = services.unwrap_or_default();
    if !services.is_empty() {
        encore_lib::settings::ResolvedSettings::for_app(&app_root)
            .context("load app settings")?
            .parse_service_set(&services)
            .with_context(|| format!("invalid --services expression {services:?}"))?;
    }

    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;

        let mut stream = api
            .builds
            .gen_clients(v3::GenClientsRequest {
                workspace: workspace(&app_root, None),
                services,
                // The daemon renders diagnostics, so it can't see our terminal;
                // tell it whether to use ANSI color based on ours.
                color: term::colors_enabled_stderr(),
                environ: std::env::vars().map(|(k, v)| format!("{k}={v}")).collect(),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Builds.GenClients", err))?;

        let mut stdout = std::io::stdout();
        let mut stderr = std::io::stderr();
        let mut code = 0;
        loop {
            tokio::select! {
                msg = stream.message() => match msg.context("read GenClients output")? {
                    Some(msg) => match msg.to_owned_message().msg {
                        Some(CommandMsg::Output(out)) => {
                            if !out.stdout.is_empty() {
                                stdout.write_all(&out.stdout)?;
                                stdout.flush()?;
                            }
                            if !out.stderr.is_empty() {
                                stderr.write_all(&out.stderr)?;
                                stderr.flush()?;
                            }
                        }
                        Some(CommandMsg::Exit(exit)) => code = exit.code,
                        None => {}
                    },
                    // Generation ended: the daemon closed the stream after the exit.
                    None => break,
                },
                // Interrupt: returning drops the stream; generation is quick and
                // the daemon's writes are atomic, so there is nothing to unwind.
                _ = encore_os::signal::interrupt() => return anyhow::Ok(130), // 128 + SIGINT
            }
        }

        anyhow::Ok(code)
    })
}

/// Runs `encore gen openapi`: asks the daemon for an OpenAPI document of the
/// selected services' HTTP APIs, and writes it to stdout or `output`. What it
/// leaves out goes to stderr. Returns the process exit code.
fn run_gen_openapi(
    services: Option<String>,
    gateway: Option<String>,
    output: Option<PathBuf>,
    yaml: bool,
) -> anyhow::Result<i32> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;

    let services = services.unwrap_or_default();
    if !services.is_empty() {
        encore_lib::settings::ResolvedSettings::for_app(&app_root)
            .context("load app settings")?
            .parse_service_set(&services)
            .with_context(|| format!("invalid --services expression {services:?}"))?;
    }
    // A file named for YAML is written as YAML.
    let yaml = yaml
        || output.as_deref().is_some_and(|path| {
            matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("yaml" | "yml")
            )
        });

    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;

        let mut stream = api
            .builds
            .gen_open_api(v3::GenOpenApiRequest {
                workspace: workspace(&app_root, None),
                services,
                gateway: gateway.unwrap_or_default(),
                yaml,
                color: term::colors_enabled_stderr(),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Builds.GenOpenApi", err))?;

        // The document, kept for `output` rather than written to stdout.
        let mut document = Vec::new();
        let mut stdout = std::io::stdout();
        let mut stderr = std::io::stderr();
        let mut code = 0;
        loop {
            tokio::select! {
                msg = stream.message() => match msg.context("read GenOpenApi output")? {
                    Some(msg) => match msg.to_owned_message().msg {
                        Some(CommandMsg::Output(out)) => {
                            if !out.stdout.is_empty() {
                                match output {
                                    Some(_) => document.extend_from_slice(&out.stdout),
                                    None => {
                                        stdout.write_all(&out.stdout)?;
                                        stdout.flush()?;
                                    }
                                }
                            }
                            if !out.stderr.is_empty() {
                                stderr.write_all(&out.stderr)?;
                                stderr.flush()?;
                            }
                        }
                        Some(CommandMsg::Exit(exit)) => code = exit.code,
                        None => {}
                    },
                    None => break,
                },
                _ = encore_os::signal::interrupt() => return anyhow::Ok(130), // 128 + SIGINT
            }
        }
        if let Some(path) = output
            && code == 0
        {
            std::fs::write(&path, &document)
                .with_context(|| format!("write {}", path.display()))?;
            eprintln!("wrote the OpenAPI document to {}", path.display());
        }
        anyhow::Ok(code)
    })
}

/// Determines the app root by looking for the `encore.app.json` file, initially in
/// the current directory and then recursively in parent directories. Mirrors
/// the Go CLI's `cmdutil.AppRoot`.
fn find_app_root() -> anyhow::Result<PathBuf> {
    let cwd = std::env::current_dir().context("determine current directory")?;
    find_app_root_from(cwd)
}

/// The app root around `start`.
///
/// A wrapper because most call sites want just the root, not the root and the
/// relative path. The error is [`RootError`](encore_lib::paths::RootError),
/// which is what lets it carry a hint by the time it reaches `main` — see
/// [`crate::report::fail_anyhow`].
fn find_app_root_from(start: PathBuf) -> anyhow::Result<PathBuf> {
    let (root, _rel) = encore_lib::paths::find_app_root(&start)?;
    Ok(root)
}

/// The daemon's API, with the daemon started in the background if it isn't
/// running, and restarted if it isn't the one this CLI would start (see
/// [`daemon_connect`]).
async fn daemon_api(socket_path: &Path) -> anyhow::Result<api::Client> {
    daemon_connect::connect(socket_path).await
}

/// The checkout at `app_root`, as a request names it, with the infra
/// namespace whose data is meant when it is not the checkout's own.
fn workspace(app_root: &Path, namespace: Option<String>) -> buffa::MessageField<v3::WorkspaceRef> {
    let mut workspace = api::workspace_at(app_root);
    if let Some(workspace) = workspace.as_option_mut() {
        workspace.namespace = namespace.unwrap_or_default();
    }
    workspace
}

/// [`workspace`], for a request that reads telemetry: with `test`, that of the
/// checkout's test session, which its system tests run against.
fn telemetry_of(
    app_root: &Path,
    namespace: Option<String>,
    test: bool,
) -> buffa::MessageField<v3::WorkspaceRef> {
    let mut workspace = workspace(app_root, namespace);
    if let Some(workspace) = workspace.as_option_mut() {
        workspace.test_session = test;
    }
    workspace
}

/// What the daemon said went wrong, and nothing else: for a command whose
/// error is the daemon's to word.
fn said(err: connectrpc::ConnectError) -> anyhow::Error {
    if err.code == connectrpc::ErrorCode::Unimplemented {
        return outdated_daemon();
    }
    match &err.message {
        Some(message) => anyhow!("{message}"),
        None => anyhow!("{}", err.code.as_str()),
    }
}

/// What went wrong calling `rpc`, as the CLI reports it.
fn api_error(rpc: &'static str, err: connectrpc::ConnectError) -> anyhow::Error {
    if err.code == connectrpc::ErrorCode::Unimplemented {
        return outdated_daemon();
    }
    anyhow::Error::new(err).context(format!("call {rpc}"))
}

/// A daemon from before the API answers every call to it as not implemented.
fn outdated_daemon() -> anyhow::Error {
    anyhow!(
        "the running Encore daemon was started by an older version of Encore and \
         does not support this command. Restart it with `encore daemon`."
    )
}

/// Spawns `encore daemon -f` in a detached background process and waits for it
/// to start listening on the socket. Mirrors the behaviour of the Go `encore`
/// CLI's `StartDaemonInBackground`.
fn start_daemon_in_background(socket_path: &Path) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("determine location of encore executable")?;

    let mut cmd = Command::new(exe);
    cmd.arg("daemon").arg("-f");
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    encore_os::process::spawn_detached(cmd).context("could not start encore daemon")?;

    // Wait for the daemon to come up.
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if socket_path.exists() {
            return Ok(());
        }
    }
    Err(anyhow!("timed out waiting for daemon to start"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_line_logged_on_a_telemetry_thread_is_not_written_to_stderr() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::layer::SubscriberExt as _;

        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);
        impl Write for Buffer {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let stderr = Buffer::default();
        let writer = stderr.clone();
        let subscriber =
            tracing_subscriber::registry().with(tracing_subscriber::Layer::with_filter(
                tracing_subscriber::fmt::layer().with_writer(move || writer.clone()),
                tracing_subscriber::filter::dynamic_filter_fn(|meta, _| {
                    !super::is_telemetry_line(meta)
                }),
            ));
        let dispatch = tracing::Dispatch::new(subscriber);
        // One line, logged from anywhere: the platform's client, say.
        fn log(from: &str) {
            tracing::warn!("logged on {from}");
        }

        tracing::dispatcher::with_default(&dispatch, || log("a request's thread"));
        let telemetry = dispatch.clone();
        std::thread::Builder::new()
            .name("encore-telemetry".into())
            .spawn(move || tracing::dispatcher::with_default(&telemetry, || log("telemetry's")))
            .unwrap()
            .join()
            .unwrap();

        let written = String::from_utf8(stderr.0.lock().unwrap().clone()).unwrap();
        assert!(
            written.contains("logged on a request's thread"),
            "{written}"
        );
        assert!(!written.contains("logged on telemetry's"), "{written}");
    }

    /// `encore --help` lists every visible command once, under a heading: the
    /// groups are written by hand, so a new command must be added to one.
    #[test]
    fn the_help_lists_every_command_in_one_group() {
        let cmd = super::cli_command();
        let mut listed = super::COMMAND_GROUPS
            .iter()
            .flat_map(|(_, names)| names.iter().copied())
            .collect::<Vec<_>>();
        listed.sort_unstable();
        let mut visible = cmd
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set())
            .map(|sub| sub.get_name())
            .collect::<Vec<_>>();
        visible.sort_unstable();
        assert_eq!(
            listed, visible,
            "COMMAND_GROUPS must list each visible command once"
        );

        let help = cmd.clone().render_help().to_string();
        assert!(help.contains("Infrastructure:\n  postgres "), "{help}");
        assert!(help.contains("Options:\n  -h, --help"), "{help}");
    }

    /// `encore cloud` still works: `platform` was called `cloud` before, and
    /// the kubeconfigs written then run `encore cloud kubernetes
    /// exec-credentials`. Older ones run `encore platform kubernetes
    /// exec-credentials`, the name again.
    #[test]
    fn cloud_is_an_alias_of_platform() {
        use super::{Cli, Commands};
        use clap::Parser;
        for name in ["platform", "cloud"] {
            let argv = ["encore", name, "kubernetes", "exec-credentials"];
            let cli = Cli::try_parse_from(argv).unwrap();
            assert!(matches!(cli.command, Commands::Cloud(_)), "{name}");
        }
    }

    /// `encore v1` takes Encore v1's command line as it is, flags and
    /// `--help` included.
    #[test]
    fn v1_takes_encore_v1_s_command_line() {
        use super::{Cli, Commands};
        use clap::Parser;
        for line in [
            "",
            "--help",
            "-h",
            "-v run --port=4000",
            "--trace /tmp/t run",
            "help run",
            "version update",
            "app clone my-app -- dir",
        ] {
            let argv = ["encore", "v1"].into_iter().chain(line.split_whitespace());
            let cli = Cli::try_parse_from(argv).unwrap_or_else(|err| panic!("{line:?}: {err}"));
            let Commands::V1 { args } = cli.command else {
                panic!("{line:?} is not `encore v1`");
            };
            let want: Vec<std::ffi::OsString> = line.split_whitespace().map(Into::into).collect();
            assert_eq!(args, want, "{line:?}");
        }
    }

    /// `encore kubernetes` still works: the kubeconfigs Encore v1's `encore
    /// kubernetes configure` wrote run `encore kubernetes exec-credentials`.
    #[test]
    fn kubernetes_is_encore_v1_s_name_for_cloud_kubernetes() {
        use super::{Cli, Commands};
        use crate::platform::kubernetes::KubernetesCommands;
        use clap::Parser;
        let argv = ["encore", "kubernetes", "exec-credentials"];
        let cli = Cli::try_parse_from(argv).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Kubernetes(KubernetesCommands::ExecCredentials)
        ));
    }

    /// `encore app create` still works: it is Encore v1's name for `encore
    /// app new`, and what Encore v1's users type.
    #[test]
    fn app_create_is_an_alias_of_app_new() {
        use super::{Cli, Commands};
        use crate::app::AppCommands;
        use clap::Parser;
        let cli = Cli::try_parse_from(["encore", "app", "create", "my-app"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::App(AppCommands::New { name: Some(name), .. }) if name == "my-app"
        ));
    }

    /// `encore db` still works: `postgres` was called `db` before.
    #[test]
    fn db_is_an_alias_of_postgres() {
        use super::{Cli, Commands};
        use clap::Parser;
        let cli = Cli::try_parse_from(["encore", "db", "list"]).unwrap();
        assert!(matches!(cli.command, Commands::Postgres(_)));
    }

    /// `encore logs --env` streams a deployed environment's logs: the one
    /// named, or the primary one when none is. The local filters do not apply
    /// to it, and `encore cloud logs` and `encore cloud deploy` are gone.
    #[test]
    fn logs_env_streams_a_deployed_environment() {
        use super::{Cli, Commands};
        use clap::Parser;
        let env = |args: &[&str]| {
            let argv = ["encore", "logs"].into_iter().chain(args.iter().copied());
            match Cli::try_parse_from(argv).map(|cli| cli.command) {
                Ok(Commands::Logs { env, quiet, .. }) => Ok((env, quiet)),
                Ok(_) => panic!("{args:?} is not `encore logs`"),
                Err(err) => Err(err.kind()),
            }
        };
        assert_eq!(env(&[]), Ok((None, false)));
        assert_eq!(env(&["--env"]), Ok((Some("@primary".into()), false)));
        assert_eq!(
            env(&["--env", "prod", "-q"]),
            Ok((Some("prod".into()), true))
        );
        assert_eq!(
            env(&["--env", "prod", "--errors"]),
            Err(clap::error::ErrorKind::ArgumentConflict)
        );
        assert_eq!(
            env(&["--quiet"]),
            Err(clap::error::ErrorKind::MissingRequiredArgument)
        );
        assert!(Cli::try_parse_from(["encore", "cloud", "logs"]).is_err());
        assert!(Cli::try_parse_from(["encore", "cloud", "deploy", "prod"]).is_err());
    }

    /// `encore postgres shell --env` connects to an Encore Cloud database,
    /// reading only unless one role flag says otherwise, as the Go CLI's
    /// `encore db shell` did. The role flags need `--env`, and the local-only
    /// flags cannot go with it.
    #[test]
    fn postgres_env_picks_a_cloud_environment_and_role() {
        use super::{Cli, Commands, PostgresCommands};
        use clap::Parser;
        use encore_daemon_api::PostgresCloudRole as Role;
        let shell = |args: &[&str]| {
            let argv = ["encore", "postgres", "shell", "-d", "orders"]
                .into_iter()
                .chain(args.iter().copied());
            match Cli::try_parse_from(argv).map(|cli| cli.command) {
                Ok(Commands::Postgres(PostgresCommands::Shell { cloud, .. })) => {
                    Ok(cloud.request())
                }
                Ok(_) => panic!("{args:?} is not `encore postgres shell`"),
                Err(err) => Err(err.kind()),
            }
        };
        assert_eq!(
            shell(&[]),
            Ok((String::new(), Role::POSTGRES_CLOUD_ROLE_UNSPECIFIED))
        );
        assert_eq!(
            shell(&["--env", "prod"]),
            Ok(("prod".into(), Role::POSTGRES_CLOUD_ROLE_UNSPECIFIED))
        );
        assert_eq!(
            shell(&["-e", "prod", "--write"]),
            Ok(("prod".into(), Role::POSTGRES_CLOUD_ROLE_WRITE))
        );
        assert_eq!(
            shell(&["--env", "prod", "--admin"]),
            Ok(("prod".into(), Role::POSTGRES_CLOUD_ROLE_ADMIN))
        );
        assert_eq!(
            shell(&["--env", "prod", "--superuser"]),
            Ok(("prod".into(), Role::POSTGRES_CLOUD_ROLE_SUPERUSER))
        );
        assert_eq!(
            shell(&["--write"]),
            Err(clap::error::ErrorKind::MissingRequiredArgument)
        );
        for conflict in [
            &["--env", "prod", "--write", "--admin"][..],
            &["--env", "prod", "--admin", "--superuser"],
            &["--env", "prod", "--shadow"],
            &["--env", "prod", "--namespace", "feature"],
        ] {
            assert_eq!(
                shell(conflict),
                Err(clap::error::ErrorKind::ArgumentConflict),
                "{conflict:?}"
            );
        }
        for command in [&["conn-uri", "-d", "orders"][..], &["proxy"]] {
            let argv = ["encore", "postgres"]
                .into_iter()
                .chain(command.iter().copied())
                .chain(["--env", "prod", "--superuser"]);
            assert!(Cli::try_parse_from(argv).is_ok(), "{command:?}");
        }
    }

    #[test]
    fn trace_and_object_are_singular() {
        use super::{Cli, Commands, ObjectCommands, TraceCommands};
        use clap::Parser;

        let id = "0123456789abcdef0123456789abcdef";
        for subcommand in ["list", "ls"] {
            let list = Cli::try_parse_from(["encore", "trace", subcommand, "--test"]).unwrap();
            assert!(matches!(
                list.command,
                Commands::Trace(TraceCommands::List { test: true, .. })
            ));
        }
        let get = Cli::try_parse_from(["encore", "trace", "get", id]).unwrap();
        assert!(matches!(
            get.command,
            Commands::Trace(TraceCommands::Get { trace_id, .. }) if trace_id == id
        ));
        let buckets = Cli::try_parse_from(["encore", "object", "list-buckets"]).unwrap();
        assert!(matches!(
            buckets.command,
            Commands::Object(ObjectCommands::ListBuckets { .. })
        ));

        // The plural spellings are gone, not kept as aliases.
        assert!(Cli::try_parse_from(["encore", "traces", "list"]).is_err());
        assert!(Cli::try_parse_from(["encore", "objects", "list-buckets"]).is_err());
    }

    /// Infra configs are generated by `encore build infracfg`, from the
    /// directories `encore build --metadata-out` wrote.
    #[test]
    fn build_infracfg_generates_infra_configs() {
        use super::{BuildCommands, Cli, Commands};
        use clap::Parser;
        let cli = Cli::try_parse_from(["encore", "build", "infracfg", "meta"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Build(BuildCommands::Infracfg(_))
        ));
        assert!(Cli::try_parse_from(["encore", "infra", "config", "generate", "meta"]).is_err());
    }

    #[test]
    fn config_build_and_deploy_check_cli_parsing() {
        use super::{BuildCommands, Cli, Commands};
        use crate::config::ConfigCommands;
        use crate::deploy::DeployCommands;
        use clap::{CommandFactory, Parser};

        // `encore config check` and its hidden `validate` alias both parse to Check.
        for sub in ["check", "validate"] {
            let cli = Cli::try_parse_from([
                "encore",
                "config",
                sub,
                "--env-type",
                "production",
                "--env",
                "prod-eu",
                "--json",
            ])
            .unwrap();
            assert!(matches!(
                cli.command,
                Commands::Config(ConfigCommands::Check { json: true, .. })
            ));
        }
        // `validate` stays hidden from `encore config --help`.
        let cmd = Cli::command();
        let config_cmd = cmd.find_subcommand("config").unwrap();
        let check_sub = config_cmd.find_subcommand("check").unwrap();
        assert_eq!(check_sub.get_name(), "check");
        assert!(check_sub.get_visible_aliases().next().is_none());
        assert!(check_sub.get_all_aliases().any(|a| a == "validate"));

        // `encore build check` supports repeatable/comma-separated `--env-type` and `--env`, `--group-by-base-image`, `--json`.
        let cli = Cli::try_parse_from([
            "encore",
            "build",
            "check",
            "--env-type",
            "production,preview",
            "--env",
            "prod-eu",
            "--env",
            "staging",
            "--group-by-base-image",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Build(BuildCommands::Check(ref args))
                if args.env_types == ["production", "preview"]
                    && args.envs == ["prod-eu", "staging"]
                    && args.group_by_base_image
                    && args.json
        ));

        // `encore deploy check` accepts optional repeatable/comma-separated `--env` and `--env-type`, `--skip-tests`, `--json`, and `--format`.
        let cli = Cli::try_parse_from(["encore", "deploy", "check"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Deploy(DeployCommands::Check(ref args))
                if args.envs.is_empty() && args.env_types.is_empty() && !args.wants_json()
        ));

        let cli = Cli::try_parse_from([
            "encore",
            "deploy",
            "check",
            "--env",
            "production,staging",
            "--env-type",
            "production",
            "--env-type",
            "preview",
            "--skip-tests",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Deploy(DeployCommands::Check(ref args))
                if args.envs == ["production", "staging"]
                    && args.env_types == ["production", "preview"]
                    && args.skip_tests
                    && args.json
                    && args.wants_json()
        ));

        let cli = Cli::try_parse_from([
            "encore",
            "deploy",
            "check",
            "--env",
            "production",
            "--format",
            "json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Deploy(DeployCommands::Check(ref args))
                if args.envs == ["production"]
                    && args.format == Some(crate::deploy::new::Format::Json)
                    && args.wants_json()
        ));

        // `--json` and `--format` cannot be combined.
        assert!(
            Cli::try_parse_from(["encore", "deploy", "check", "--json", "--format", "text"])
                .is_err()
        );
    }

    #[test]
    fn a_command_runs_with_the_dotenv_values_under_its_own_and_encores() {
        use encore_parser::ir::DotEnvVar;
        let var = |service: Option<&str>, name: &str, value: &str| DotEnvVar {
            service: service.map(str::to_string),
            name: name.to_string(),
            value: encore_parser::ir::DotEnvValue(value.into()),
        };
        let read = encore_parser::dotenv::OnDisk {
            vars: vec![
                var(None, "ENCORE_DOTENV_TEST_APP", "app"),
                var(None, "ENCORE_DOTENV_TEST_BOTH", "app"),
                var(None, "GOWORK", "/from/dotenv"),
                var(None, "PATH", "/from/dotenv"),
                var(Some("billing"), "ENCORE_DOTENV_TEST_BOTH", "billing"),
            ],
            ..Default::default()
        };
        let given =
            std::collections::BTreeMap::from([("GOWORK".to_string(), "/from/encore".to_string())]);

        let billing = super::dotenv_under(&read, Some("billing"), given.clone());
        assert_eq!(billing["ENCORE_DOTENV_TEST_APP"], "app");
        assert_eq!(billing["ENCORE_DOTENV_TEST_BOTH"], "billing");
        // What Encore gives the command wins over the files…
        assert_eq!(billing["GOWORK"], "/from/encore");
        // …and so does the CLI's own environment, which it inherits.
        assert!(!billing.contains_key("PATH"));
        let users = super::dotenv_under(&read, Some("users"), given);
        assert_eq!(users["ENCORE_DOTENV_TEST_BOTH"], "app");
    }

    use super::{
        Cli, Commands, ExplainLang, MetricsCommands, Operation, app, auth, find_app_root_from,
        human_bytes, resolve_migrate_op, run_explain, wants_default_sigpipe,
    };
    use clap::Parser;
    use std::time::Duration;

    #[test]
    fn llm_rules_supports_v1_flags_and_language_overrides() {
        let cli = Cli::try_parse_from([
            "encore",
            "llm-rules",
            "init",
            "-r",
            "agentsmd",
            "--llm-rules",
            "cursor",
            "--lang",
            "py",
            "--lang",
            "rs",
            "--force",
        ])
        .unwrap();
        match cli.command {
            Commands::LlmRules(app::llm_rules::Commands::Init {
                llm_rules,
                lang,
                force,
            }) => {
                assert_eq!(llm_rules, ["agentsmd", "cursor"]);
                assert_eq!(
                    lang,
                    [crate::service::Lang::Python, crate::service::Lang::Rust]
                );
                assert!(force);
            }
            _ => panic!("expected llm-rules init"),
        }
        assert!(Cli::try_parse_from(["encore", "llm-rules", "init", "--lang", "ruby"]).is_err());
    }

    fn watch_of(args: &[&str]) -> Result<Option<Duration>, clap::Error> {
        let cli = Cli::try_parse_from(["encore", "metrics"].iter().chain(args))?;
        Ok(match cli.command {
            Commands::Metrics(MetricsCommands::List { watch, .. })
            | Commands::Metrics(MetricsCommands::Get { watch, .. }) => watch,
            _ => unreachable!("a metrics command"),
        })
    }

    #[test]
    fn build_takes_the_frontends_to_build_and_where() {
        let build = |args: &[&str]| {
            Cli::try_parse_from(["encore", "build"].iter().chain(args)).map(|cli| {
                match cli.command {
                    Commands::Build(cmd) => super::build_output(cmd).unwrap(),
                    _ => unreachable!("a build command"),
                }
            })
        };
        let kind = |args: &[&str]| build(args).err().map(|e| e.kind());

        // Comma-separated or repeated; where, resolved against the working
        // directory as the daemon runs elsewhere.
        let args = build(&[
            "dist",
            "--frontends",
            "web,admin",
            "--frontends",
            "docs",
            "--frontends-out",
            "fe",
        ])
        .unwrap();
        assert_eq!(args.frontends, ["web", "admin", "docs"]);
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(args.frontends_out, cwd.join("fe").to_string_lossy());
        assert!(!args.no_frontends);
        // `dist` builds them all by default, or none.
        let args = build(&["dist"]).unwrap();
        assert!(args.frontends.is_empty() && args.frontends_out.is_empty() && !args.no_frontends);
        assert!(build(&["dist", "--no-frontends"]).unwrap().no_frontends);
        for args in [
            &["dist", "--no-frontends", "--frontends", "web"][..],
            &["dist", "--no-frontends", "--frontends-out", "fe"],
        ] {
            assert_eq!(
                kind(args),
                Some(clap::error::ErrorKind::ArgumentConflict),
                "{args:?}"
            );
        }

        // `oci` builds them only when told where. An absolute path is kept
        // as given (`/fe` is not one on Windows: it lacks a drive).
        let absolute = std::env::temp_dir().join("fe");
        let absolute = absolute.to_str().unwrap();
        let args = build(&["oci", "--frontends-out", absolute]).unwrap();
        assert_eq!(args.frontends_out, absolute);
        assert!(build(&["oci"]).unwrap().frontends_out.is_empty());
        assert_eq!(
            kind(&["oci", "--frontends", "web"]),
            Some(clap::error::ErrorKind::MissingRequiredArgument)
        );
        assert_eq!(
            kind(&["oci", "--no-frontends"]),
            Some(clap::error::ErrorKind::UnknownArgument)
        );
    }

    #[test]
    fn every_build_takes_a_build_env_file() {
        let build = |args: &[&str]| {
            let cli = Cli::try_parse_from(["encore", "build"].iter().chain(args)).unwrap();
            match cli.command {
                Commands::Build(cmd) => super::build_output(cmd).unwrap(),
                _ => unreachable!("a build command"),
            }
        };
        // Resolved against the working directory, as the daemon runs
        // elsewhere.
        let cwd = std::env::current_dir().unwrap();
        let relative = cwd.join("env.toml").to_string_lossy().into_owned();
        for args in [
            &["dist", "--build-env", "env.toml"][..],
            &["oci", "--native", "--build-env", "env.toml"],
            &["docker", "--tag", "x", "--build-env", "env.toml"],
        ] {
            assert_eq!(build(args).build_env, relative, "{args:?}");
        }
        // An absolute path is kept as given (`/run/env.toml` is not one on
        // Windows: it lacks a drive).
        let absolute = std::env::temp_dir().join("env.toml");
        let absolute = absolute.to_str().unwrap();
        assert_eq!(build(&["oci", "--build-env", absolute]).build_env, absolute);
        assert!(build(&["oci"]).build_env.is_empty());
    }

    /// Every build takes the gateways' URLs for its static frontends: a
    /// template, and gateways' own, repeated or comma-separated.
    #[test]
    fn every_build_takes_gateway_urls() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(["encore", "build"].iter().chain(args)).map(|cli| {
                match cli.command {
                    Commands::Build(cmd) => super::build_output(cmd).unwrap().gateway_urls,
                    _ => unreachable!("a build command"),
                }
            })
        };
        let urls = [
            "--gateway-url-template",
            "https://{gateway}.example.com",
            "--gateway-url",
            "api=https://api.shop.com,admin=https://admin.shop.com",
            "--gateway-url",
            "web=https://shop.com/api?x=a=b",
        ];
        for sub in [&["dist"][..], &["oci"], &["docker", "--tag", "x"]] {
            let args: Vec<&str> = sub.iter().chain(&urls).copied().collect();
            let got = parse(&args).unwrap();
            assert_eq!(
                got.gateway_url_template.as_deref(),
                Some("https://{gateway}.example.com"),
                "{args:?}"
            );
            assert_eq!(
                got.gateway_urls,
                [
                    ("api".to_string(), "https://api.shop.com".to_string()),
                    ("admin".to_string(), "https://admin.shop.com".to_string()),
                    ("web".to_string(), "https://shop.com/api?x=a=b".to_string()),
                ],
                "{args:?}"
            );
        }
        for bad in ["api", "=https://x.com", "api="] {
            assert!(
                parse(&["oci", "--gateway-url", bad]).is_err(),
                "{bad:?} is not <gateway>=<url>"
            );
        }
    }

    #[test]
    fn test_and_exec_take_redact_before_their_command() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap().command;
        let Commands::Exec { redact, args } =
            parse(&["encore", "exec", "--redact", "node", "x.js"])
        else {
            panic!("exec")
        };
        assert!(redact);
        assert_eq!(args, ["node", "x.js"]);
        // After the command, the flag is the command's.
        let Commands::Exec { redact, args } = parse(&["encore", "exec", "node", "--redact"]) else {
            panic!("exec")
        };
        assert!(!redact);
        assert_eq!(args, ["node", "--redact"]);
        let Commands::Test { redact, .. } = parse(&["encore", "test", "--redact"]) else {
            panic!("test")
        };
        assert!(redact);
        assert!(super::redaction_env(true, Default::default()).contains_key(super::REDACT_ENV));
        assert!(super::redaction_env(false, Default::default()).is_empty());
    }

    #[test]
    fn test_reporting_flags() {
        let Commands::Test {
            report_dir,
            coverage,
            ..
        } = Cli::try_parse_from(["encore", "test", "--report-dir", "out", "--coverage"])
            .unwrap()
            .command
        else {
            panic!("test")
        };
        assert_eq!(report_dir.as_deref(), Some(std::path::Path::new("out")));
        assert!(coverage);
        // Coverage goes in the report directory; an explicit command writes
        // none of the reports.
        let kind = |args: &[&str]| Cli::try_parse_from(args).err().map(|e| e.kind());
        assert_eq!(
            kind(&["encore", "test", "--coverage"]),
            Some(clap::error::ErrorKind::MissingRequiredArgument)
        );
        assert_eq!(
            kind(&["encore", "test", "--report-dir", "out", "pytest"]),
            Some(clap::error::ErrorKind::ArgumentConflict)
        );
    }

    #[test]
    fn test_exit_code_keeps_the_last_failure_even_if_a_success_finishes_last() {
        let results = [("a".into(), 3), ("b".into(), 7), ("c".into(), 0)];
        assert_eq!(super::test_exit_code(&results), 7);
        assert_eq!(super::test_exit_code(&results[2..]), 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_foreground_handoff_preserves_interrupts() {
        use std::os::unix::process::ExitStatusExt;
        const MODE: &str = "ENCORE_TEST_FOREGROUND_MODE";
        if let Ok(mode) = std::env::var(MODE) {
            let wait = mode == "wait";
            let command = [
                "/bin/sh".into(),
                "-c".into(),
                "test \"$ENCORE_TEST\" = app && kill -INT $$".into(),
            ];
            let result = super::interruptible(
                wait,
                super::foreground_test(&command, None, &Default::default(), "app", wait),
            );
            std::process::exit(result.unwrap());
        }
        // A successful exec replaces the test process. Only the interactive
        // wrapper should survive to translate the signal into an exit code.
        let home = tempfile::tempdir().unwrap();
        for mode in ["exec", "wait"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(home.path())
                .env_clear()
                .env("HOME", home.path())
                .env("ENCORE_HOME", home.path())
                .args([
                    "--exact",
                    "tests::test_foreground_handoff_preserves_interrupts",
                ])
                .env(MODE, mode)
                .output()
                .unwrap();
            if mode == "exec" {
                assert_eq!(output.status.signal(), Some(libc::SIGINT), "{output:?}");
            } else {
                assert_eq!(output.status.code(), Some(130), "{output:?}");
            }
        }
    }

    #[tokio::test]
    async fn test_foreground_cancellation_during_preparation_prevents_launch() {
        let (cancel, interrupted) = tokio::sync::oneshot::channel();
        tokio::select! {
            biased;
            _ = interrupted => {}
            result = async {
                // Preparation completes with an interrupt already queued.
                cancel.send(()).unwrap();
                super::foreground_test(&[String::new()], None, &Default::default(), "app", true).await
            } => panic!("attempted to launch the runner: {result:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_exit_code_of_a_signal_is_the_shells() {
        let status = std::process::Command::new("sh")
            .args(["-c", "kill -TERM $$"])
            .status()
            .unwrap();
        assert_eq!(super::exit_code(status), 128 + libc::SIGTERM);
        let status = std::process::Command::new("sh")
            .args(["-c", "exit 3"])
            .status()
            .unwrap();
        assert_eq!(super::exit_code(status), 3);
    }

    #[test]
    fn metrics_watch_takes_an_optional_interval() {
        assert_eq!(watch_of(&["list"]).unwrap(), None);
        assert_eq!(
            watch_of(&["list", "--watch"]).unwrap(),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            watch_of(&["list", "-w", "200ms"]).unwrap(),
            Some(Duration::from_millis(200))
        );
        assert_eq!(
            watch_of(&["get", "greetings.served", "--watch", "1s"]).unwrap(),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            watch_of(&["get", "greetings.served", "--watch"]).unwrap(),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            watch_of(&["get", "--watch=1m", "greetings.served"]).unwrap(),
            Some(Duration::from_secs(60))
        );
        for zero in ["0s", "0ms"] {
            let err = watch_of(&["list", "--watch", zero]).unwrap_err();
            assert!(err.to_string().contains("more than zero"), "{err}");
        }
    }

    #[test]
    fn a_metric_name_after_watch_is_not_taken_for_an_interval() {
        let err = watch_of(&["get", "--watch", "greetings.served"]).unwrap_err();
        let err = err.to_string();
        assert!(
            err.contains("\"greetings.served\" is not an interval"),
            "{err}"
        );
        assert!(err.contains("--watch=<INTERVAL>"), "{err}");
        assert!(err.contains("metric name before --watch"), "{err}");
    }

    #[test]
    fn the_server_commands_keep_sigpipe_ignored() {
        // These write to client sockets, where a vanished peer must arrive as an
        // error to handle and not a signal that takes the process down.
        assert!(!wants_default_sigpipe(&Commands::Daemon {
            foreground: true
        }));
        assert!(!wants_default_sigpipe(&Commands::ServeStub));
    }

    #[test]
    fn the_client_commands_get_the_default_disposition() {
        assert!(wants_default_sigpipe(&Commands::Version { command: None }));
        assert!(wants_default_sigpipe(&Commands::Auth(
            auth::AuthCommands::Whoami
        )));
        assert!(wants_default_sigpipe(&Commands::App(
            app::AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            }
        )));
    }

    #[test]
    fn human_bytes_scales_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn resolve_migrate_op_requires_exactly_one_flag() {
        // Zero flags and more than one flag are both rejected.
        assert!(resolve_migrate_op(None, None, None, None).is_err());
        assert!(resolve_migrate_op(Some(None), Some(None), None, None).is_err());
        assert!(resolve_migrate_op(Some(None), None, Some(1), None).is_err());
    }

    #[test]
    fn resolve_migrate_op_maps_each_flag() {
        // --up / --down carry an optional step count; --up alone means "all".
        assert_eq!(
            resolve_migrate_op(Some(None), None, None, None).unwrap(),
            (Operation::Up, None)
        );
        assert_eq!(
            resolve_migrate_op(Some(Some(3)), None, None, None).unwrap(),
            (Operation::Up, Some(3))
        );
        assert_eq!(
            resolve_migrate_op(None, Some(Some(2)), None, None).unwrap(),
            (Operation::Down, Some(2))
        );
        // --to / --set carry the version.
        assert_eq!(
            resolve_migrate_op(None, None, Some(5), None).unwrap(),
            (Operation::To, Some(5))
        );
        assert_eq!(
            resolve_migrate_op(None, None, None, Some(7)).unwrap(),
            (Operation::Set, Some(7))
        );
    }

    #[test]
    fn explain_accepts_a_known_code() {
        run_explain("ENC0005", ExplainLang::TypeScript).unwrap();
    }

    #[test]
    fn explain_rejects_an_unknown_code() {
        let err = run_explain("ENC9999", ExplainLang::TypeScript).unwrap_err();
        assert!(err.to_string().contains("unknown error code"));
    }

    #[test]
    fn finds_app_root_in_a_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), "{}").unwrap();
        let nested = dir.path().join("svc").join("api");
        std::fs::create_dir_all(&nested).unwrap();

        let root = find_app_root_from(nested).unwrap();
        assert_eq!(root, dir.path());
    }

    #[test]
    fn errors_when_no_encore_app_exists() {
        let dir = tempfile::tempdir().unwrap();
        let err = find_app_root_from(dir.path().to_path_buf()).unwrap_err();
        assert!(err.to_string().contains("no encore.app.json found"));

        // And it reaches the user with the way out attached, not just the
        // diagnosis — this is the most common failure in the whole CLI.
        let rendered = crate::report::render_anyhow(&err);
        assert!(
            rendered.contains("hint: run `encore app init`"),
            "got {rendered:?}"
        );
    }

    /// What every command — `encore run` first among them — says in an
    /// Encore v1 app, or a v2 app from before the manifest was renamed.
    #[test]
    fn errors_with_a_rename_hint_at_a_legacy_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app"), "{}").unwrap();
        let nested = dir.path().join("svc");
        std::fs::create_dir_all(&nested).unwrap();

        let err = find_app_root_from(nested).unwrap_err();
        let rendered = crate::report::render_anyhow(&err);
        assert!(
            rendered.contains("marks an Encore v1 app"),
            "got {rendered:?}"
        );
        assert!(
            rendered.contains(
                "hint: if this is an Encore v2 app, rename encore.app to encore.app.json"
            ),
            "got {rendered:?}"
        );

        // With both files, `encore.app` still wins and the way out is to remove it.
        std::fs::write(dir.path().join("encore.app.json"), "{}").unwrap();
        let err = find_app_root_from(dir.path().to_path_buf()).unwrap_err();
        let rendered = crate::report::render_anyhow(&err);
        assert!(
            rendered.contains("hint: if this is an Encore v2 app, remove encore.app;"),
            "got {rendered:?}"
        );
    }

    #[test]
    fn errors_when_encore_app_is_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("encore.app.json")).unwrap();
        let err = find_app_root_from(dir.path().to_path_buf()).unwrap_err();
        assert!(err.to_string().contains("directory, not a file"));
    }
    #[test]
    fn fish_completion_includes_auth_subcommands_and_options() {
        let Cli {
            command: Commands::Completion(cmd),
        } = Cli::try_parse_from(["encore", "completion", "fish"]).unwrap()
        else {
            panic!("expected completion command");
        };
        let script = String::from_utf8(cmd.script("encore".as_ref())).unwrap();
        assert!(script.lines().any(|line| {
            line.contains("__fish_encore_using_subcommand auth") && line.contains("-a \"login\"")
        }));
        assert!(script.lines().any(|line| {
            line.contains("auth; and __fish_seen_subcommand_from login")
                && line.contains("-l auth-key")
        }));
    }

    #[test]
    fn zsh_completion_includes_auth_subcommands_and_options() {
        let Cli {
            command: Commands::Completion(cmd),
        } = Cli::try_parse_from(["encore", "completion", "zsh"]).unwrap()
        else {
            panic!("expected completion command");
        };
        let script = String::from_utf8(cmd.script("encore".as_ref())).unwrap();
        assert!(script.starts_with("#compdef encore\n"));
        assert!(script.contains("'login:Log in to the Encore Platform'"));
        assert!(script.contains("--auth-key"));
    }

    #[test]
    fn cli_name_recognizes_only_encore_channels() {
        for name in ["encore", "encore-alpha", "encore-beta", "encore-nightly"] {
            assert_eq!(super::cli_name(name.as_ref()), name);
            assert_eq!(super::cli_name(format!("bin/{name}.exe").as_ref()), name);
        }
        assert_eq!(super::cli_name("encore:state=error".as_ref()), "encore");
    }

    #[test]
    fn bash_completion_registers_the_channel_and_includes_auth_options() {
        let Cli {
            command: Commands::Completion(cmd),
        } = Cli::try_parse_from(["encore-beta", "completion", "bash"]).unwrap()
        else {
            panic!("expected completion command");
        };
        let script = String::from_utf8(cmd.script("encore-beta".as_ref())).unwrap();
        assert!(script.contains("complete -F _encore-beta -o bashdefault -o default encore-beta"));
        assert!(script.contains("\n        encore__subcmd__auth__subcmd__login)"));
        assert!(script.contains("--auth-key"));
    }

    #[test]
    fn powershell_completion_registers_encore_and_includes_auth_options() {
        let Cli {
            command: Commands::Completion(cmd),
        } = Cli::try_parse_from(["encore.exe", "completion", "powershell"]).unwrap()
        else {
            panic!("expected completion command");
        };
        let script = String::from_utf8(cmd.script("encore.exe".as_ref())).unwrap();
        assert!(script.contains("Register-ArgumentCompleter -Native -CommandName 'encore'"));
        assert!(script.contains("--auth-key"));
    }

    #[test]
    fn completions_omit_hidden_commands_and_options() {
        for shell in ["bash", "fish", "powershell", "zsh"] {
            let Cli {
                command: Commands::Completion(cmd),
            } = Cli::try_parse_from(["encore", "completion", shell]).unwrap()
            else {
                panic!("expected completion command");
            };
            let script = String::from_utf8(cmd.script("encore".as_ref())).unwrap();
            assert!(!script.contains("serve-stub"), "{shell}");
            let hidden_dev = match shell {
                "fish" => " -l dev ",
                "powershell" => "'--dev'",
                _ => "--dev ",
            };
            assert!(!script.contains(hidden_dev), "{shell}");
        }
    }

    /// Every command that lists things is `list`, with `ls` as its alias, so
    /// that either works everywhere and help shows one name.
    #[test]
    fn listing_commands_are_list_with_an_ls_alias() {
        fn walk(cmd: &clap::Command, path: &str, wrong: &mut Vec<String>) {
            // `help` mirrors the commands beside it, so it is theirs to get right.
            for sub in cmd.get_subcommands().filter(|sub| sub.get_name() != "help") {
                let name = sub.get_name();
                let path = format!("{path} {name}");
                let aliases: Vec<&str> = sub.get_all_aliases().collect();
                let lists = name == "list"
                    || name == "ls"
                    || aliases
                        .iter()
                        .any(|alias| *alias == "list" || *alias == "ls");
                if lists && (name != "list" || !aliases.contains(&"ls")) {
                    wrong.push(format!("{path} (aliases: {aliases:?})"));
                }
                walk(sub, &path, wrong);
            }
        }
        let mut wrong = Vec::new();
        walk(&super::cli_command(), "encore", &mut wrong);
        assert!(
            wrong.is_empty(),
            "not `list` with an `ls` alias:\n{}",
            wrong.join("\n")
        );
    }

    /// `encore run` attaches with its flags, and its subcommands manage the
    /// sessions; `encore session`, `encore stop` and `--reset` are gone.
    #[test]
    fn encore_run_attaches_and_its_subcommands_manage_sessions() {
        use super::{RunCommand, RunSubcommand};
        use clap::CommandFactory;
        Cli::command().debug_assert();

        let run = |args: &[&str]| -> Result<RunCommand, clap::error::ErrorKind> {
            let argv = ["encore", "run"].into_iter().chain(args.iter().copied());
            match Cli::try_parse_from(argv) {
                Ok(Cli {
                    command: Commands::Run(cmd),
                }) => Ok(cmd),
                Ok(_) => panic!("{args:?} is not `encore run`"),
                Err(err) => Err(err.kind()),
            }
        };

        let bare = run(&[]).unwrap();
        assert!(bare.command.is_none());
        assert!(!bare.run.background);
        assert!(run(&["-d"]).unwrap().run.background);
        assert!(run(&["--background"]).unwrap().run.background);
        assert!(matches!(run(&["new", "-d"]).unwrap().command,
            Some(RunSubcommand::New(args)) if args.background));
        assert!(run(&["attach", "-d"]).is_err());
        assert!(run(&["-d", "--json"]).is_err());
        assert!(run(&["-d", "--ui", "tui"]).is_err());
        assert!(bare.run.port.is_empty() && bare.run.listen.is_empty());

        let flags = run(&["--port", "4000", "--services", "users", "--redact"]).unwrap();
        assert!(flags.command.is_none());
        assert_eq!(flags.run.port, ["4000"]);
        assert_eq!(flags.run.client.services.as_deref(), Some("users"));
        assert!(flags.run.redact);
        let listen = run(&["--listen", "0.0.0.0:4000", "--ui", "plain"]).unwrap();
        assert_eq!(listen.run.listen, ["0.0.0.0:4000"]);

        match run(&["new", "--port", "4100", "--json"]).unwrap().command {
            Some(RunSubcommand::New(args)) => {
                assert_eq!(args.port, ["4100"]);
                assert!(args.client.json);
            }
            _ => panic!("expected `encore run new`"),
        }
        match run(&["attach"]).unwrap().command {
            Some(RunSubcommand::Attach { target: None, .. }) => {}
            _ => panic!("expected `encore run attach`"),
        }
        match run(&["attach", "shop#pr-123", "--services", "users"])
            .unwrap()
            .command
        {
            Some(RunSubcommand::Attach {
                target: Some(target),
                client,
            }) => {
                assert_eq!(target, "shop#pr-123");
                assert_eq!(client.services.as_deref(), Some("users"));
            }
            _ => panic!("expected `encore run attach shop#pr-123`"),
        }
        assert!(matches!(
            run(&["ls", "--json"]).unwrap().command,
            Some(RunSubcommand::List { json: true })
        ));
        assert!(matches!(
            run(&["list"]).unwrap().command,
            Some(RunSubcommand::List { json: false })
        ));
        assert!(matches!(
            run(&["stop"]).unwrap().command,
            Some(RunSubcommand::Stop { target: None })
        ));
        match run(&["stop", "s-4f2a9c"]).unwrap().command {
            Some(RunSubcommand::Stop {
                target: Some(target),
            }) => assert_eq!(target, "s-4f2a9c"),
            _ => panic!("expected `encore run stop s-4f2a9c`"),
        }

        // `encore run`'s flags are its own, not a subcommand's; attaching
        // opens nothing, so says nothing of where one listens.
        assert!(run(&["--port", "4000", "new"]).is_err());
        assert!(run(&["attach", "--port", "4000"]).is_err());
        assert!(run(&["--reset"]).is_err());
        for gone in [&["encore", "stop"][..], &["encore", "session", "ls"]] {
            assert!(Cli::try_parse_from(gone).is_err(), "{gone:?}");
        }
    }
}
