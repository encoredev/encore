//! `Builds.Check`: boots a fresh, throwaway instance of the application and
//! runs a spec of commands against it. Backs `encore check`.
//!
//! A check is a [`run`](super::run) with four differences: it follows the
//! checkout's parse (workspace ADR 0010) rather than parsing again, and
//! opens no session to read it; every listener
//! (the app port and the frontends') binds an OS-assigned loopback port, so a check
//! never collides with — or accidentally tests — a concurrently running
//! `encore run` on the app's configured ports; nothing is rebuilt as the
//! source changes, since a check is a one-shot boot rather than a dev loop;
//! and the
//! orchestration here consumes the run's output stream itself, relaying it to
//! the client while it waits for readiness and executes the spec's commands.
//!
//! Readiness is the run's `RunGateways` event (emitted after the first
//! successful parse, with infrastructure, the app port, and all declared
//! gateways wired up) plus a socket probe of the app port (when commands will
//! run) — its port is reserved before it is advertised, but the server binds
//! it asynchronously, so the event alone doesn't mean connections are accepted
//! yet — and then every service of the check's service set up, and every
//! database those use ([`run::RunControl::ready`]). A service or database that
//! fails to start fails the check, naming it, before any command runs.
//! Services outside the set still start on demand when the first request
//! routes to them, exactly as in a run.
//!
//! Each spec command targets a named gateway (`gateway://<name>/...`) or a
//! named service (`service://<name>/...`, bypassing any gateway). Unknown
//! targets fail the check as soon as the app is parsed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at, sleep_until};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};
use tokio_util::sync::CancellationToken;
use tonic::Status;

use encore_lib::settings::listen;

use super::infra::InfraManager;
use super::pb::{
    CheckMessage, CommandOutput, CurlCommand, RunMessage, RunUnitState, SpecCommand,
    SpecCommandResult, SpecComplete, check_message, curl_command, run_message, spec_command,
};
use super::run;
use super::workspace::Registry;

/// What a check streams (`Builds.Check`).
pub type CheckStream = Pin<Box<dyn Stream<Item = Result<CheckMessage, Status>> + Send>>;

/// How long to wait for the app to become ready when the request doesn't say.
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(60);

/// The pause between readiness probes of the app port's socket.
const PROBE_INTERVAL: Duration = Duration::from_millis(50);

/// The inputs to a check, resolved by the handler from the request and the
/// app's config (mirroring what attaching resolves for a run).
pub struct CheckParams {
    /// Where the app is parsed: the check follows its checkout's parse, from
    /// the source as it is when it starts.
    pub workspaces: Arc<Registry>,
    pub infra: InfraManager,
    pub app_root: PathBuf,
    /// The services to start eagerly: the app's default service set, exactly as
    /// a flagless `encore run` would start it.
    pub service_set: Option<encore_lib::svcset::Expr>,
    /// Whether diagnostics are rendered with ANSI color (see `RunRequest.color`).
    pub color: bool,
    /// Resource overrides re-mapping infrastructure to external providers.
    pub resource_bindings: Arc<encore_lib::settings::ResourceBindings>,
    /// The environment the app's processes — and the spec's `curl` — run in.
    /// `None` inherits the daemon's.
    pub env: Option<Arc<BTreeMap<String, String>>>,
    /// The spec's commands, already validated by the handler. May be empty:
    /// a spec-less check is a "does this app boot?" smoke test.
    pub commands: Vec<SpecCommand>,
    /// How long to wait for the app to become ready. `None` means the default.
    pub ready_timeout: Option<Duration>,
    /// Cancelled when the daemon is shutting down.
    pub shutdown: CancellationToken,
    /// Supplies the secret values Encore Cloud shares; the check boots the real
    /// app, so it needs them.
    pub secrets: Arc<crate::daemon::secrets::SecretManager>,
}

/// Starts a check and returns its event stream. Dropping the stream (the
/// client disconnecting) stops the app instance.
pub fn start(params: CheckParams) -> CheckStream {
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(drive(params, tx));
    Box::pin(ReceiverStream::new(rx))
}

/// Runs the whole check: boot, readiness, the spec's commands, teardown.
///
/// Every failure mode ends with a `SpecComplete` carrying an error, so the
/// client always learns *why* nothing ran — except a client disconnect, where
/// there is no one left to tell and the only job is stopping the run.
async fn drive(params: CheckParams, tx: mpsc::Sender<Result<CheckMessage, Status>>) {
    let CheckParams {
        workspaces,
        infra,
        app_root,
        secrets,
        service_set,
        color,
        resource_bindings,
        env,
        commands,
        ready_timeout,
        shutdown,
    } = params;
    let total = commands.len() as i32;
    let ready_timeout = ready_timeout.unwrap_or(DEFAULT_READY_TIMEOUT);
    let mut progress = Progress::new(&tx);

    // The app port binds `127.0.0.1:0` — a check must not collide with the
    // app's configured ports (see the module docs). Frontends likewise get
    // fresh ports rather than their persisted stable ones.
    let listen_plan = match listen::plan("127.0.0.1:0", &[], &[]) {
        Ok(plan) => plan,
        Err(e) => {
            send_complete(
                &tx,
                0,
                total,
                Services::default(),
                format!("failed to plan listen addresses: {e}"),
            )
            .await;
            return;
        }
    };

    // The app as its checkout's parse has it, caught up with the source. The
    // check's run is its own — its own ports and processes, and gone when
    // the check is — but it follows that parse rather than parsing again,
    // and no session is opened for it.
    let parse = workspaces.parse(&app_root);
    let revision = match progress
        .during("parsing the app", workspaces.revision(&app_root))
        .await
    {
        Ok(revision) => revision,
        Err(status) => {
            send_complete(
                &tx,
                0,
                total,
                Services::default(),
                status.message().to_string(),
            )
            .await;
            return;
        }
    };

    // The spec's commands run as a process of the app that is no service's:
    // in the client's environment, over what the app root's `.env` files set.
    let curl_env = crate::daemon::with_dotenv(env.as_deref(), revision.dotenv());
    let declared_services: BTreeSet<String> = revision
        .meta()
        .data
        .resources
        .as_ref()
        .map(|r| r.services.keys().cloned().collect())
        .unwrap_or_default();

    let (mut stream, control) = run::start(run::StartParams {
        infra,
        app_root,
        // A check boots the app as a run does, on the namespace's data.
        mode: run::Mode::Run,
        // An ephemeral check run is not surfaced in the dev dashboard.
        dashboard: None,
        service_set,
        color,
        // The checkout's parse watches the source; the check rebuilds
        // nothing on a change: it is a one-shot boot.
        watch: false,
        listen_plan,
        resource_bindings,
        // A check records and keeps every trace.
        sampling: Default::default(),
        frontend_ports: Arc::new(run::ports::NoopFrontendPorts),
        env: env.clone(),
        secrets,
        // The check is the run's only owner: the run keeps its service set and
        // frontends up itself, for as long as the check lasts, and nothing is
        // stopped for being idle while the commands run.
        frontends: true,
        idle: None,
        parse: Some(parse),
        app_port: None,
    })
    .split();

    let mut obs = RunObserver::new(tx.clone());

    obs.status(format!(
        "check: waiting for the app to become ready (timeout {}s)...",
        ready_timeout.as_secs()
    ))
    .await;

    // Boot: parse the app (which brings up infrastructure, the app port, and
    // any gateways) while relaying its output. The parse is polled concurrently
    // with the stream — the run's output channel is bounded, so awaiting the
    // parse without draining could deadlock a chatty startup.
    let deadline = Instant::now() + ready_timeout;
    let failure = {
        let parse = control.parse();
        tokio::pin!(parse);
        let mut parsed = false;
        loop {
            if obs.exit_code.is_some() {
                break Some("the app failed to start (see the output above)".to_string());
            }
            if obs.gateways_known {
                if let Some(err) =
                    validate_targets(&commands, &obs.gateway_urls, &declared_services)
                {
                    break Some(err);
                }
                if commands.is_empty() {
                    break None;
                }
                let Some(proxy_url) = obs.proxy_url.clone() else {
                    break Some("the app port is not available".to_string());
                };
                // The app port and gateways are advertised; wait for the app
                // port socket to accept connections.
                match wait_for_socket(
                    &proxy_url,
                    deadline,
                    &mut stream,
                    &mut obs,
                    &shutdown,
                    &mut progress,
                )
                .await
                {
                    SocketWait::Ready => break None,
                    SocketWait::Failed(err) => break Some(err),
                    SocketWait::ClientGone => {
                        shutdown_run(&control, &mut stream, &mut obs).await;
                        return;
                    }
                }
            }
            tokio::select! {
                _ = &mut parse, if !parsed => parsed = true,
                _ = progress.timer.tick() => progress.readiness("starting the app", deadline),
                _ = sleep_until(deadline) => {
                    break Some(readiness_timeout("waiting for the app to become ready", ready_timeout));
                }
                _ = shutdown.cancelled() => break Some("the daemon is shutting down".to_string()),
                _ = tx.closed() => {
                    shutdown_run(&control, &mut stream, &mut obs).await;
                    return;
                }
                item = stream.next() => match item {
                    Some(Ok(msg)) => obs.observe(msg).await,
                    Some(Err(e)) => break Some(format!("the run failed: {e}")),
                    None => break Some("the run ended unexpectedly".to_string()),
                },
            }
        }
    };
    if let Some(error) = failure {
        send_complete(&tx, 0, total, Services::default(), error).await;
        shutdown_run(&control, &mut stream, &mut obs).await;
        return;
    }

    // The gateways serve. A command must not race the start of a service it
    // reaches, nor its first query a database's start (locally the SDK does
    // not retry connecting): wait for the services the check started, and the
    // databases they use, before running any.
    obs.status("check: waiting for the services and their databases...")
        .await;
    let readiness = {
        let ready = control.ready();
        tokio::pin!(ready);
        loop {
            if obs.exit_code.is_some() {
                break Err("the app failed to start (see the output above)".to_string());
            }
            tokio::select! {
                readiness = &mut ready => {
                    break readiness.ok_or_else(|| "the run ended unexpectedly".to_string());
                }
                _ = progress.timer.tick() => progress.readiness(&obs.waiting_for(), deadline),
                _ = sleep_until(deadline) => {
                    break Err(readiness_timeout(&obs.waiting_for(), ready_timeout));
                }
                _ = shutdown.cancelled() => break Err("the daemon is shutting down".to_string()),
                _ = tx.closed() => {
                    shutdown_run(&control, &mut stream, &mut obs).await;
                    return;
                }
                item = stream.next() => match item {
                    Some(Ok(msg)) => obs.observe(msg).await,
                    Some(Err(e)) => break Err(format!("the run failed: {e}")),
                    None => break Err("the run ended unexpectedly".to_string()),
                },
            }
        }
    };
    let (services, failures) = match readiness {
        Ok(readiness) => Services::of(&readiness),
        Err(error) => (Services::default(), vec![error]),
    };
    if !failures.is_empty() {
        send_complete(&tx, 0, total, services, failures.join("; ")).await;
        shutdown_run(&control, &mut stream, &mut obs).await;
        return;
    }
    let proxy_url = obs.proxy_url.clone().unwrap_or_default();
    let gateway_urls = obs.gateway_urls.clone();
    obs.status(format!("check: the app is ready ({})", services.describe()))
        .await;

    // Run the spec's commands in order, still relaying the app's output (the
    // services a command touches start — and log — on demand).
    let mut succeeded: i32 = 0;
    let mut error = String::new();
    for (i, cmd) in commands.iter().enumerate() {
        // Validated by the handler and `validate_targets`; nothing else can
        // reach here.
        let Some(spec_command::Cmd::Curl(curl)) = &cmd.cmd else {
            continue;
        };
        let Some(url) = resolve_curl_url(curl, &gateway_urls, &proxy_url) else {
            error = format!("command {}: could not resolve target URL", i + 1);
            break;
        };
        let curl_fut = run_curl(&url, &curl.args, curl_env.as_ref());
        tokio::pin!(curl_fut);
        let result = loop {
            tokio::select! {
                out = &mut curl_fut => break Some(out),
                _ = progress.timer.tick() => progress.command(i + 1, total),
                _ = shutdown.cancelled() => break None,
                _ = tx.closed() => {
                    shutdown_run(&control, &mut stream, &mut obs).await;
                    return;
                }
                item = stream.next() => match item {
                    Some(Ok(msg)) => obs.observe(msg).await,
                    Some(Err(_)) | None => break None,
                },
            }
        };
        let Some((stdout, stderr, exit_code)) = result else {
            error = if obs.exit_code.is_some() {
                "the app exited before all commands finished".to_string()
            } else {
                "the check was interrupted before all commands finished".to_string()
            };
            break;
        };
        if exit_code == 0 {
            succeeded += 1;
        }
        let _ = tx
            .send(Ok(CheckMessage {
                msg: Some(check_message::Msg::Result(SpecCommandResult {
                    index: (i + 1) as i32,
                    total,
                    display: curl_display(curl),
                    stdout,
                    stderr,
                    exit_code,
                })),
            }))
            .await;
    }

    // Tear the instance down before completing, so its shutdown output reaches
    // the client before the final message (the client's cue to exit).
    progress
        .during(
            "stopping the app",
            shutdown_run(&control, &mut stream, &mut obs),
        )
        .await;
    send_complete(&tx, succeeded, total, services, error).await;
}

/// How many of the services the check started came up, and the databases
/// they use.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Services {
    ready: i32,
    total: i32,
    databases: usize,
}

impl Services {
    /// Counts what `readiness` says came up, with why each that didn't
    /// failed: services first, then databases, as the run reports them.
    fn of(readiness: &run::Readiness) -> (Self, Vec<String>) {
        let services = Services {
            ready: readiness.services.iter().filter(|(_, r)| r.is_ok()).count() as i32,
            total: readiness.services.len() as i32,
            databases: readiness.databases.len(),
        };
        let failures = readiness
            .services
            .iter()
            .chain(&readiness.databases)
            .chain(&readiness.workers)
            .filter_map(|(_, r)| r.as_ref().err().cloned())
            .collect();
        (services, failures)
    }

    /// What came up, in words: "3 services and 1 database up".
    fn describe(&self) -> String {
        let plural = |n: usize, what: &str| match n {
            1 => format!("1 {what}"),
            n => format!("{n} {what}s"),
        };
        let services = plural(self.total as usize, "service");
        match self.databases {
            0 => format!("{services} up"),
            n => format!("{services} and {} up", plural(n, "database")),
        }
    }
}

/// The outcome of waiting for the gateway's socket to accept connections.
enum SocketWait {
    Ready,
    Failed(String),
    ClientGone,
}

/// Probes the app port at `url` until it accepts a TCP connection, relaying the
/// run's output the whole time. Accepting is the readiness signal proper: the
/// port was reserved before the URL was advertised and nothing else may bind
/// it, so a successful connect means the app port is serving.
async fn wait_for_socket(
    url: &str,
    deadline: Instant,
    stream: &mut run::RunStream,
    obs: &mut RunObserver,
    shutdown: &CancellationToken,
    progress: &mut Progress<'_>,
) -> SocketWait {
    let addr = match localhost_name(url) {
        Some((_, port)) => format!("127.0.0.1:{port}"),
        None => url.strip_prefix("http://").unwrap_or(url).to_string(),
    };
    loop {
        if obs.exit_code.is_some() {
            return SocketWait::Failed(
                "the app failed to start (see the output above)".to_string(),
            );
        }
        tokio::select! {
            conn = tokio::net::TcpStream::connect(&addr) => match conn {
                Ok(_) => return SocketWait::Ready,
                // Not accepting yet; pause so the retries don't spin.
                Err(_) => tokio::time::sleep(PROBE_INTERVAL).await,
            },
            _ = progress.timer.tick() => progress.readiness("waiting for the app port", deadline),
            _ = sleep_until(deadline) => {
                return SocketWait::Failed(format!(
                    "timed out waiting for the app port at {addr} to accept connections"
                ));
            }
            _ = shutdown.cancelled() => {
                return SocketWait::Failed("the daemon is shutting down".to_string());
            }
            _ = obs.tx.closed() => return SocketWait::ClientGone,
            item = stream.next() => match item {
                Some(Ok(msg)) => obs.observe(msg).await,
                Some(Err(e)) => return SocketWait::Failed(format!("the run failed: {e}")),
                None => return SocketWait::Failed("the run ended unexpectedly".to_string()),
            },
        }
    }
}

/// Stops the run and drains its remaining output (the teardown notices and the
/// exit code) to the client, if it is still there. The stop is requested
/// rather than awaited so the teardown's own output keeps being drained —
/// awaiting it against an unread bounded stream could deadlock, the same way
/// the boot parse could. That holds when the client is gone too: the run's
/// output is still read, to nowhere, until the run has ended.
async fn shutdown_run(
    control: &run::RunControl,
    stream: &mut run::RunStream,
    obs: &mut RunObserver,
) {
    control.request_stop().await;
    while let Some(item) = stream.next().await {
        if let Ok(msg) = item {
            obs.observe(msg).await;
        }
    }
}

/// Sends the check's final message. Best-effort: the client may be gone.
async fn send_complete(
    tx: &mpsc::Sender<Result<CheckMessage, Status>>,
    succeeded: i32,
    total: i32,
    services: Services,
    error: String,
) {
    let _ = tx
        .send(Ok(CheckMessage {
            msg: Some(check_message::Msg::Complete(SpecComplete {
                succeeded,
                total,
                error,
                services_ready: services.ready,
                services_total: services.total,
            })),
        }))
        .await;
}

fn readiness_timeout(phase: &str, timeout: Duration) -> String {
    format!(
        "timed out {phase} ({}s). Use --timeout <seconds> to allow more startup time.",
        timeout.as_secs()
    )
}

/// One clock for the whole check, even across a long series of short commands.
/// The readiness deadline starts later and applies only during startup.
struct Progress<'a> {
    tx: &'a mpsc::Sender<Result<CheckMessage, Status>>,
    started: Instant,
    timer: Interval,
    curl_hint: &'static str,
}

impl<'a> Progress<'a> {
    fn new(tx: &'a mpsc::Sender<Result<CheckMessage, Status>>) -> Self {
        let started = Instant::now();
        let mut timer = interval_at(started + Duration::from_secs(10), Duration::from_secs(20));
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            tx,
            started,
            timer,
            curl_hint: " (add --max-time <seconds> after the curl target to limit a transfer)",
        }
    }

    fn command(&mut self, index: usize, total: i32) {
        self.report(&format!(
            "running command {index}/{total}{}",
            self.curl_hint
        ));
        self.curl_hint = "";
    }

    fn report(&self, phase: &str) {
        let elapsed = self.started.elapsed().as_secs();
        let line = format!("check: {elapsed}s elapsed, {phase}\n");
        // A reminder may be skipped. Never block draining the run or handling
        // cancellation for a client that isn't keeping up.
        let _ = self
            .tx
            .try_send(Ok(output_message(Vec::new(), line.into_bytes())));
    }

    fn readiness(&self, phase: &str, deadline: Instant) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        // Avoid a reminder just as the timeout itself is about to fire.
        if remaining >= Duration::from_secs(1) {
            let seconds = remaining.as_secs_f64().round() as u64;
            self.report(&format!("{phase} ({seconds}s left for readiness)"));
        }
    }

    /// Keep polling the same operation across reminders. Finishing it (or
    /// dropping this future) also stops the reminders.
    async fn during<T>(&mut self, phase: &str, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                result = &mut work => return result,
                _ = self.timer.tick() => self.report(phase),
            }
        }
    }
}

fn output_message(stdout: Vec<u8>, stderr: Vec<u8>) -> CheckMessage {
    CheckMessage {
        msg: Some(check_message::Msg::Output(CommandOutput { stdout, stderr })),
    }
}

/// Relays a run's output stream to the check's client, remembering the events
/// the orchestration turns on: the app port starting, the gateways coming up,
/// and the run ending.
struct RunObserver {
    tx: mpsc::Sender<Result<CheckMessage, Status>>,
    /// The app port's base URL (`http://127.0.0.1:<port>`), once started.
    proxy_url: Option<String>,
    /// Whether the run has said what gateways the app has (it does once,
    /// after the parse, with none for an app that declares none).
    gateways_known: bool,
    /// Every running gateway's base URL, by name.
    gateway_urls: BTreeMap<String, String>,
    /// Services and databases the run last reported building or starting.
    pending: BTreeSet<String>,
    /// The run's exit code, once it has ended.
    exit_code: Option<i32>,
}

impl RunObserver {
    fn new(tx: mpsc::Sender<Result<CheckMessage, Status>>) -> Self {
        Self {
            tx,
            proxy_url: None,
            gateways_known: false,
            gateway_urls: BTreeMap::new(),
            pending: BTreeSet::new(),
            exit_code: None,
        }
    }

    fn unit_state(&mut self, unit: String, state: RunUnitState) {
        if matches!(state, RunUnitState::Building | RunUnitState::Starting) {
            self.pending.insert(unit);
        } else {
            self.pending.remove(&unit);
        }
    }

    fn waiting_for(&self) -> String {
        if self.pending.is_empty() {
            return "waiting for services and their databases to be ready".into();
        }
        let names = self
            .pending
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        match self.pending.len().saturating_sub(3) {
            0 => format!("waiting for {names}"),
            more => format!("waiting for {names} and {more} more"),
        }
    }

    /// Handles one run message, forwarding anything textual to the client.
    async fn observe(&mut self, msg: RunMessage) {
        match msg.msg {
            Some(run_message::Msg::Output(out)) => {
                self.send_output(out.stdout, out.stderr).await;
            }
            Some(run_message::Msg::Log(l)) => {
                // The same plain rendering `encore run` uses off-terminal.
                let level = match l.level {
                    1 => "TRACE",
                    2 => "DEBUG",
                    4 => "WARN",
                    5 => "ERROR",
                    _ => "INFO",
                };
                let mut line = format!("{} {} {level:<5} {}", l.ts, l.service, l.message);
                for f in &l.fields {
                    line.push_str(&format!(" {}={}", f.key, f.value));
                }
                line.push('\n');
                self.send_output(Vec::new(), line.into_bytes()).await;
            }
            Some(run_message::Msg::Diagnostic(d)) => {
                // Errors carry the full rustc-style rendering; warnings only a
                // summary.
                let text = if d.rendered.is_empty() {
                    let tag = if d.warning { "warning" } else { "error" };
                    format!("{tag}: {}\n", d.summary)
                } else if d.rendered.ends_with('\n') {
                    d.rendered
                } else {
                    format!("{}\n", d.rendered)
                };
                self.send_output(Vec::new(), text.into_bytes()).await;
            }
            Some(run_message::Msg::Started(started)) => {
                if !started.proxy_url.is_empty() {
                    self.proxy_url = Some(started.proxy_url);
                }
            }
            Some(run_message::Msg::Gateways(gw)) => {
                self.gateways_known = true;
                self.gateway_urls = gw.urls.into_iter().collect();
            }
            Some(run_message::Msg::Exit(exit)) => self.exit_code = Some(exit.code),
            Some(run_message::Msg::ServiceState(s)) if !s.frontend => {
                // The run reports a worker as <service>.<worker>.
                let kind = if s.name.contains('.') {
                    "worker"
                } else {
                    "service"
                };
                self.unit_state(format!("{kind} {}", s.name), s.state());
            }
            Some(run_message::Msg::DatabaseState(db)) => {
                self.unit_state(format!("database {}", db.name), db.state());
            }
            _ => {}
        }
    }

    /// Sends daemon/app output to the client. The stdout/stderr split is kept,
    /// but the CLI routes both to its own stderr — its stdout carries only
    /// command results.
    async fn send_output(&self, stdout: Vec<u8>, stderr: Vec<u8>) {
        if stdout.is_empty() && stderr.is_empty() {
            return;
        }
        let _ = self.tx.send(Ok(output_message(stdout, stderr))).await;
    }

    /// Sends a check status line (boot/readiness progress) to the client.
    async fn status(&self, line: impl Into<String>) {
        let mut text = line.into();
        text.push('\n');
        self.send_output(Vec::new(), text.into_bytes()).await;
    }
}

/// Checks that every gateway and service named by `commands` exists in the
/// parsed app, returning a human-readable error for the first unknown target.
fn validate_targets(
    commands: &[SpecCommand],
    gateways: &BTreeMap<String, String>,
    services: &BTreeSet<String>,
) -> Option<String> {
    for cmd in commands {
        let Some(spec_command::Cmd::Curl(curl)) = &cmd.cmd else {
            continue;
        };
        match &curl.target {
            Some(curl_command::Target::Gateway(name)) => {
                if !gateways.contains_key(name) {
                    return Some(if gateways.is_empty() {
                        format!(
                            "gateway {name:?} not found: the app declares no gateways \
                             (use service://<name>/... to call a service directly, or add an encore.gateway.json)"
                        )
                    } else {
                        let available: Vec<&str> = gateways.keys().map(String::as_str).collect();
                        format!(
                            "gateway {name:?} not found (available: {})",
                            available.join(", ")
                        )
                    });
                }
            }
            Some(curl_command::Target::Service(name)) => {
                if !services.contains(name) {
                    return Some(if services.is_empty() {
                        format!("service {name:?} not found: the app declares no services")
                    } else {
                        let available: Vec<&str> = services.iter().map(String::as_str).collect();
                        format!(
                            "service {name:?} not found (available: {})",
                            available.join(", ")
                        )
                    });
                }
            }
            None => {
                return Some("curl command has no gateway or service target".to_string());
            }
        }
    }
    None
}

/// Builds the full request URL for `curl` from its target, the running
/// gateways, and the app port's base URL.
fn resolve_curl_url(
    curl: &CurlCommand,
    gateways: &BTreeMap<String, String>,
    proxy_url: &str,
) -> Option<String> {
    match curl.target.as_ref()? {
        curl_command::Target::Gateway(name) => {
            let base = gateways.get(name)?;
            Some(format!("{base}{}", curl.path))
        }
        curl_command::Target::Service(name) => {
            if proxy_url.is_empty() {
                return None;
            }
            // Path-prefix routing on the app port reaches the service directly
            // and wins over any gateway hosted by that service of the same name.
            Some(format!("{proxy_url}/{name}{}", curl.path))
        }
    }
}

/// The host and port of `url` when it is a name on the app port
/// (`http://api.localhost:4000/ping` → `("api.localhost", 4000)`).
fn localhost_name(url: &str) -> Option<(&str, u16)> {
    let authority = url.strip_prefix("http://")?.split('/').next()?;
    let (host, port) = authority.rsplit_once(':')?;
    host.ends_with(".localhost")
        .then_some(())
        .and(port.parse().ok().map(|port| (host, port)))
}

/// Runs one curl command against `url` and returns its stdout, stderr, and
/// exit code (-1 when curl could not be run at all). `-s` silences the
/// progress meter; the URL is appended after the user-supplied args so they
/// cannot redirect the request with a positional URL of their own.
///
/// An HTTP status of 400 or above fails the command, as curl's
/// `--fail-with-body` has it (exit 22, the response's body still shown, and
/// with `-S` the status curl failed on): curl alone exits 0 on any response,
/// so a check would pass on a broken endpoint. Unless the command picks how
/// curl fails itself ([`chooses_failure`]): `--no-fail` expects an error
/// status, and `-f -s --retry 30` polls quietly until the endpoint answers.
async fn run_curl(
    url: &str,
    args: &[String],
    env: Option<&BTreeMap<String, String>>,
) -> (Vec<u8>, Vec<u8>, i32) {
    if chooses_failure(args) {
        return run_curl_with(url, args, None, env).await;
    }
    let out = run_curl_with(url, args, Some("--fail-with-body"), env).await;
    // A curl older than 7.76 has no `--fail-with-body`, and refuses it before
    // making the request: `--fail` fails it the same, without the body.
    if out.2 == 2 && String::from_utf8_lossy(&out.1).contains("--fail-with-body") {
        return run_curl_with(url, args, Some("--fail"), env).await;
    }
    out
}

/// Runs curl as [`run_curl`] says, passing it `fail`, how it fails on an
/// error status, if any.
async fn run_curl_with(
    url: &str,
    args: &[String],
    fail: Option<&str>,
    env: Option<&BTreeMap<String, String>>,
) -> (Vec<u8>, Vec<u8>, i32) {
    let mut cmd = tokio::process::Command::new("curl");
    // `-S` says which status the check's own `fail` failed on. A command that
    // picks how curl fails picks whether it says so too: with `-S`, every
    // attempt of `--retry` that fails would print its error.
    cmd.arg(if fail.is_some() { "-sS" } else { "-s" });
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    cmd.args(with_null_device(args, null));
    // The check's own options go after the args, right before the URL: curl's
    // options are per transfer, and the args may start another one (a config
    // file naming a URL and then `next`), which these must apply to.
    if let Some(fail) = fail {
        cmd.arg(fail);
    }
    // A name on the app port is on loopback, whether or not the system
    // resolves `*.localhost` for curl.
    if let Some((host, port)) = localhost_name(url) {
        cmd.arg("--resolve").arg(format!("{host}:{port}:127.0.0.1"));
    }
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // An interrupted check (client disconnect, daemon shutdown) must not
        // leave a curl hanging on a request the app will never answer.
        .kill_on_drop(true);
    // Resolve curl from the client's environment, like every process the app
    // starts — the daemon's own PATH may be arbitrarily stale.
    if let Some(env) = env {
        cmd.env_clear().envs(env);
    }
    match cmd.output().await {
        Ok(out) => (out.stdout, out.stderr, out.status.code().unwrap_or(-1)),
        // curl could not be started at all (e.g. not installed).
        Err(e) => (
            Vec::new(),
            format!("could not run curl: {e}\n").into_bytes(),
            -1,
        ),
    }
}

/// The curl options that pick how curl fails on an HTTP status of 400 or
/// above, besides `-f` in a group of short options.
const FAILURE_OPTIONS: &[&str] = &[
    "--fail",
    "--fail-with-body",
    "--no-fail",
    "--no-fail-with-body",
];

/// Whether a check's curl `args` pick how curl fails on an error status
/// (`-f`, `-sSf`, `--fail`, `--fail-with-body`, `--no-fail`), so the check
/// leaves it to them.
fn chooses_failure(args: &[String]) -> bool {
    options(args).any(|option| option == "-f" || FAILURE_OPTIONS.contains(&option.as_str()))
}

/// Whether a check's curl `args` start another transfer (`--next`, `-:`),
/// which a check refuses: a command is one request, and curl resets the
/// options the check passes it, `--fail-with-body` among them, for the
/// transfer after one.
pub fn starts_another_transfer(args: &[String]) -> bool {
    options(args).any(|option| option == "--next" || option == "-:")
}

/// curl's long options that take an argument, as `curl --help all` lists them
/// (curl 8.7), so that an argument that reads like an option
/// (`--data-binary --fail`, `--stderr --fail`) is not taken for one. Not
/// `--help`, whose argument is optional. An option a later curl adds is
/// missing: its argument is read as an option, which only matters where it
/// is literally one of the options a check looks for.
const LONG_OPTIONS_WITH_ARGUMENT: &[&str] = &[
    "--abstract-unix-socket",
    "--alt-svc",
    "--aws-sigv4",
    "--cacert",
    "--capath",
    "--cert",
    "--cert-type",
    "--ciphers",
    "--config",
    "--connect-timeout",
    "--connect-to",
    "--continue-at",
    "--cookie",
    "--cookie-jar",
    "--create-file-mode",
    "--crlfile",
    "--curves",
    "--data",
    "--data-ascii",
    "--data-binary",
    "--data-raw",
    "--data-urlencode",
    "--delegation",
    "--dns-interface",
    "--dns-ipv4-addr",
    "--dns-ipv6-addr",
    "--dns-servers",
    "--doh-url",
    "--dump-header",
    "--egd-file",
    "--engine",
    "--etag-compare",
    "--etag-save",
    "--expect100-timeout",
    "--form",
    "--form-string",
    "--ftp-account",
    "--ftp-alternative-to-user",
    "--ftp-method",
    "--ftp-port",
    "--ftp-ssl-ccc-mode",
    "--happy-eyeballs-timeout-ms",
    "--haproxy-clientip",
    "--header",
    "--hostpubmd5",
    "--hostpubsha256",
    "--hsts",
    "--interface",
    "--ipfs-gateway",
    "--json",
    "--keepalive-time",
    "--key",
    "--key-type",
    "--krb",
    "--libcurl",
    "--limit-rate",
    "--local-port",
    "--login-options",
    "--mail-auth",
    "--mail-from",
    "--mail-rcpt",
    "--max-filesize",
    "--max-redirs",
    "--max-time",
    "--netrc-file",
    "--noproxy",
    "--oauth2-bearer",
    "--output",
    "--output-dir",
    "--parallel-max",
    "--pass",
    "--pinnedpubkey",
    "--preproxy",
    "--proto",
    "--proto-default",
    "--proto-redir",
    "--proxy",
    "--proxy-cacert",
    "--proxy-capath",
    "--proxy-cert",
    "--proxy-cert-type",
    "--proxy-ciphers",
    "--proxy-crlfile",
    "--proxy-header",
    "--proxy-key",
    "--proxy-key-type",
    "--proxy-pass",
    "--proxy-pinnedpubkey",
    "--proxy-service-name",
    "--proxy-tls13-ciphers",
    "--proxy-tlsauthtype",
    "--proxy-tlspassword",
    "--proxy-tlsuser",
    "--proxy-user",
    "--proxy1.0",
    "--pubkey",
    "--quote",
    "--random-file",
    "--range",
    "--rate",
    "--referer",
    "--request",
    "--request-target",
    "--resolve",
    "--retry",
    "--retry-delay",
    "--retry-max-time",
    "--sasl-authzid",
    "--service-name",
    "--socks4",
    "--socks4a",
    "--socks5",
    "--socks5-gssapi-service",
    "--socks5-hostname",
    "--speed-limit",
    "--speed-time",
    "--stderr",
    "--telnet-option",
    "--tftp-blksize",
    "--time-cond",
    "--tls-max",
    "--tls13-ciphers",
    "--tlsauthtype",
    "--tlspassword",
    "--tlsuser",
    "--trace",
    "--trace-ascii",
    "--trace-config",
    "--unix-socket",
    "--upload-file",
    "--url",
    "--url-query",
    "--user",
    "--user-agent",
    "--variable",
    "--write-out",
];

/// The options curl `args` name: long ones as they are, each of a group of
/// short ones on its own (`-sSf` is `-s`, `-S` and `-f`). An option's
/// argument is not one (`-H -f`, `-Hf`, `--data-binary --fail`).
fn options(args: &[String]) -> impl Iterator<Item = String> + '_ {
    let mut argument = false;
    args.iter().flat_map(move |arg| {
        if std::mem::take(&mut argument) {
            return Vec::new();
        }
        if arg.starts_with("--") {
            argument = LONG_OPTIONS_WITH_ARGUMENT.contains(&arg.as_str());
            return vec![arg.clone()];
        }
        let Some(group) = arg.strip_prefix('-') else {
            return Vec::new();
        };
        // The options of the group up to and with the first that takes an
        // argument: the rest of the group is its argument, or the next one is.
        let options = match short_option_with_argument(arg) {
            Some((_, rest)) => {
                argument = rest.is_empty();
                &group[..group.len() - rest.len()]
            }
            None => group,
        };
        options.chars().map(|c| format!("-{c}")).collect()
    })
}

/// The curl options that name a file curl writes to, short ones first.
const WRITTEN_FILE_OPTIONS: &[&str] = &[
    "-o",
    "-D",
    "-c",
    "--output",
    "--dump-header",
    "--cookie-jar",
    "--stderr",
    "--trace",
    "--trace-ascii",
];

/// curl's short options that take an argument. In a group of short options
/// (`-sSfo`), the first of them takes the rest of the group as its argument,
/// or the next one when it ends the group.
const SHORT_OPTIONS_WITH_ARGUMENT: &str = "AbcCdDeEFHKmoPQrtTuUwxXyYz";

/// A check's curl `args`, with `/dev/null` as a file curl writes to (`-o
/// /dev/null`, `-o/dev/null`, `-sSfo /dev/null`), where a check discards what
/// curl writes, named `null`, this system's null device: on Windows, where no
/// `/dev/null` is, curl fails writing to it (exit 23). So a check reads the
/// same on every system. Anything else, `/dev/null` as a request's data, say,
/// is passed as written.
fn with_null_device(args: &[String], null: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut writes = false;
    for arg in args {
        let (arg, next_writes) = if writes && arg == "/dev/null" {
            (null.to_string(), false)
        } else if let Some((option, value)) = short_option_with_argument(arg) {
            let file = WRITTEN_FILE_OPTIONS.contains(&option.as_str());
            if file && value == "/dev/null" {
                // The file attached to the option.
                let group = &arg[..arg.len() - value.len()];
                (format!("{group}{null}"), false)
            } else {
                (arg.clone(), file && value.is_empty())
            }
        } else {
            (arg.clone(), WRITTEN_FILE_OPTIONS.contains(&arg.as_str()))
        };
        writes = next_writes;
        out.push(arg);
    }
    out
}

/// The option of a group of short options (`-o`, `-sSfo`, `-sSfo/dev/null`)
/// that takes an argument, and what follows it in the group: its argument,
/// or nothing when the next argument is.
fn short_option_with_argument(arg: &str) -> Option<(String, &str)> {
    let group = arg
        .strip_prefix('-')
        .filter(|group| !group.starts_with('-'))?;
    let at = group.find(|c| SHORT_OPTIONS_WITH_ARGUMENT.contains(c))?;
    // An ASCII option, so one byte.
    Some((format!("-{}", &group[at..=at]), &group[at + 1..]))
}

/// The human-readable rendering of a curl command, framing its result.
fn curl_display(curl: &CurlCommand) -> String {
    let target = match &curl.target {
        Some(curl_command::Target::Gateway(name)) => format!("gateway://{name}{}", curl.path),
        Some(curl_command::Target::Service(name)) => format!("service://{name}{}", curl.path),
        None => curl.path.clone(),
    };
    let mut parts = vec!["curl".to_string(), target];
    parts.extend(curl.args.iter().cloned());
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pb::{RunDatabaseState, RunServiceState};
    use tokio::time::{advance, sleep};

    fn reminder(rx: &mut mpsc::Receiver<Result<CheckMessage, Status>>) -> String {
        let Some(check_message::Msg::Output(out)) = rx.try_recv().unwrap().unwrap().msg else {
            panic!("expected check output");
        };
        assert!(out.stdout.is_empty());
        String::from_utf8(out.stderr).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn progress_is_quiet_for_fast_checks_and_stops_with_the_work() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut progress = Progress::new(&tx);
        progress
            .during("parsing the app", sleep(Duration::from_secs(9)))
            .await;
        assert!(rx.is_empty());

        // A phase change doesn't reset the clock. Finishing exactly when the
        // next reminder is due takes precedence over that reminder.
        progress
            .during("stopping the app", sleep(Duration::from_secs(21)))
            .await;
        assert_eq!(reminder(&mut rx), "check: 10s elapsed, stopping the app\n");
        advance(Duration::from_secs(60)).await;
        assert!(rx.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn progress_tracks_pending_units_and_only_counts_down_during_readiness() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut obs = RunObserver::new(tx.clone());
        let mut progress = Progress::new(&tx);
        let service = |state: RunUnitState| RunMessage {
            msg: Some(run_message::Msg::ServiceState(RunServiceState {
                name: "notes".into(),
                state: state as i32,
                command: "secret".into(),
                ..Default::default()
            })),
            ..Default::default()
        };
        obs.observe(service(RunUnitState::Building)).await;
        obs.observe(RunMessage {
            msg: Some(run_message::Msg::DatabaseState(RunDatabaseState {
                name: "store".into(),
                state: RunUnitState::Starting as i32,
                ..Default::default()
            })),
            ..Default::default()
        })
        .await;
        assert_eq!(
            obs.waiting_for(),
            "waiting for database store, service notes"
        );
        obs.observe(service(RunUnitState::Active)).await;

        // The workspace parse consumed two seconds before readiness began.
        advance(Duration::from_secs(2)).await;
        let deadline = Instant::now() + Duration::from_secs(15);
        progress.timer.tick().await;
        progress.readiness(&obs.waiting_for(), deadline);
        assert_eq!(
            reminder(&mut rx),
            "check: 10s elapsed, waiting for database store (7s left for readiness)\n"
        );

        progress.timer.tick().await;
        progress.command(2, 3);
        let line = reminder(&mut rx);
        assert!(
            line.starts_with("check: 30s elapsed, running command 2/3"),
            "{line}"
        );
        assert!(
            line.contains("--max-time") && !line.contains("readiness"),
            "{line}"
        );
        progress.timer.tick().await;
        progress.command(2, 3);
        assert_eq!(
            reminder(&mut rx),
            "check: 50s elapsed, running command 2/3\n"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn progress_skips_a_full_stream_and_a_readiness_timeout() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut progress = Progress::new(&tx);
        let deadline = Instant::now() + Duration::from_secs(10);
        progress.timer.tick().await;
        progress.readiness("starting the app", deadline);
        assert!(rx.is_empty());

        // Output that fills the stream must not block the operation or
        // leave stale reminders queued for the client to catch up on.
        RunObserver::new(tx.clone()).status("app output").await;
        progress
            .during("stopping the app", sleep(Duration::from_secs(45)))
            .await;
        assert_eq!(reminder(&mut rx), "app output\n");
        assert!(rx.is_empty());
    }

    #[test]
    fn a_check_leaves_failing_to_a_command_that_picks_how() {
        let args = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        for chosen in [
            &["-f"][..],
            &["-sSf"],
            &["-fsS"],
            &["-sfo", "/dev/null"],
            &["-X", "POST", "--fail"],
            &["--fail-with-body"],
            &["--no-fail"],
            &["--no-fail-with-body"],
            &["--header", "Accept: */*", "--fail"],
            &["--compressed", "--fail"],
        ] {
            assert!(chooses_failure(&args(chosen)), "{chosen:?}");
        }
        for not in [
            &[][..],
            &["-s", "-i"],
            &["-X", "POST", "-d", "x"],
            // An option's argument, separate or attached.
            &["-H", "-f"],
            &["-d", "--fail"],
            &["--data-binary", "--fail"],
            &["--header", "-f"],
            &["--stderr", "--fail"],
            &["--proxy", "--no-fail"],
            &["--proxy1.0", "--fail"],
            &["-sH", "-f"],
            &["-Hf"],
            &["-sof"],
            &["--fail-early"],
        ] {
            assert!(!chooses_failure(&args(not)), "{not:?}");
        }
    }

    #[test]
    fn a_check_finds_another_transfer_where_curl_would() {
        let args = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        for next in [&["--next"][..], &["-s", "-:"], &["-s:"], &["-:", "-w", "x"]] {
            assert!(starts_another_transfer(&args(next)), "{next:?}");
        }
        for not in [
            &[][..],
            &["-s", "-i"],
            &["-H", "-:"],
            &["-H:"],
            &["-d", "--next"],
            &["--json", "--next"],
        ] {
            assert!(!starts_another_transfer(&args(not)), "{not:?}");
        }
    }

    #[test]
    fn a_check_discards_output_to_the_system_s_null_device() {
        let args = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        // Where curl writes, separate or attached.
        assert_eq!(
            with_null_device(&args(&["-f", "-o", "/dev/null", "-s"]), "NUL"),
            args(&["-f", "-o", "NUL", "-s"])
        );
        assert_eq!(
            with_null_device(&args(&["--output", "/dev/null"]), "NUL"),
            args(&["--output", "NUL"])
        );
        assert_eq!(
            with_null_device(&args(&["-o/dev/null", "-D/dev/null"]), "NUL"),
            args(&["-oNUL", "-DNUL"])
        );
        // Ending a group of short options, separate or attached.
        assert_eq!(
            with_null_device(&args(&["-so", "/dev/null", "-sSfo", "/dev/null"]), "NUL"),
            args(&["-so", "NUL", "-sSfo", "NUL"])
        );
        assert_eq!(
            with_null_device(&args(&["-sSfo/dev/null", "-sD/dev/null"]), "NUL"),
            args(&["-sSfoNUL", "-sDNUL"])
        );
        // Not data, nor anything else that isn't a file curl writes.
        let kept = args(&[
            "-d",
            "/dev/null",
            "-H",
            "/dev/null",
            "/dev/nullx",
            "-o",
            "out",
            "-sd",
            "/dev/null",
            "-Ho",
            "/dev/null",
            "-sHo/dev/null",
        ]);
        assert_eq!(with_null_device(&kept, "NUL"), kept);
        // Where /dev/null is the null device, nothing changes.
        let unix = args(&["-o", "/dev/null"]);
        assert_eq!(with_null_device(&unix, "/dev/null"), unix);
    }

    /// A check that fails curl on an error status says which status it was; a
    /// command that picks how curl fails, as one polling an endpoint until it
    /// answers does, decides whether curl says so, on each retry too.
    #[tokio::test]
    async fn a_check_leaves_a_command_that_picks_how_curl_fails_quiet() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let app = axum::Router::new()
                .fallback(|| async { (axum::http::StatusCode::NOT_FOUND, "missing") });
            axum::serve(listener, app).await.unwrap();
        });
        let url = format!("{base_url}/events/e1");
        let args = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();

        let (stdout, stderr, code) = run_curl(&url, &args(&[]), None).await;
        assert_eq!(code, 22);
        assert_eq!(String::from_utf8_lossy(&stdout), "missing");
        assert!(
            String::from_utf8_lossy(&stderr).contains("404"),
            "{stderr:?}"
        );

        let polling = [
            "-f",
            "-s",
            "--retry",
            "2",
            "--retry-delay",
            "0",
            "--retry-all-errors",
        ];
        let (stdout, stderr, code) = run_curl(&url, &args(&polling), None).await;
        assert_eq!(code, 22);
        assert!(stdout.is_empty(), "{stdout:?}");
        assert!(stderr.is_empty(), "{:?}", String::from_utf8_lossy(&stderr));
    }

    #[test]
    fn resolves_and_validates_gateway_and_service_targets() {
        let gateways = BTreeMap::from([
            ("api".to_string(), "http://api.localhost:4000".to_string()),
            (
                "admin".to_string(),
                "http://admin.localhost:4000".to_string(),
            ),
        ]);
        let services = BTreeSet::from(["users".to_string(), "billing".to_string()]);
        let proxy_url = "http://127.0.0.1:4000";

        let gw_cmd = CurlCommand {
            path: "/users".into(),
            args: vec![],
            target: Some(curl_command::Target::Gateway("api".into())),
        };
        let svc_cmd = CurlCommand {
            path: "/internal/health".into(),
            args: vec!["-i".into()],
            target: Some(curl_command::Target::Service("users".into())),
        };
        assert_eq!(
            resolve_curl_url(&gw_cmd, &gateways, proxy_url).as_deref(),
            Some("http://api.localhost:4000/users")
        );
        assert_eq!(
            resolve_curl_url(&svc_cmd, &gateways, proxy_url).as_deref(),
            Some("http://127.0.0.1:4000/users/internal/health")
        );
        assert_eq!(curl_display(&gw_cmd), "curl gateway://api/users");
        assert_eq!(
            curl_display(&svc_cmd),
            "curl service://users/internal/health -i"
        );

        let wrap = |c: CurlCommand| SpecCommand {
            cmd: Some(spec_command::Cmd::Curl(c)),
        };
        assert_eq!(
            validate_targets(
                &[wrap(gw_cmd.clone()), wrap(svc_cmd.clone())],
                &gateways,
                &services
            ),
            None
        );

        let bad_gw = wrap(CurlCommand {
            path: "/".into(),
            args: vec![],
            target: Some(curl_command::Target::Gateway("missing".into())),
        });
        assert_eq!(
            validate_targets(std::slice::from_ref(&bad_gw), &gateways, &services).as_deref(),
            Some("gateway \"missing\" not found (available: admin, api)")
        );
        assert!(
            validate_targets(&[bad_gw], &BTreeMap::new(), &services)
                .unwrap()
                .contains("the app declares no gateways")
        );

        let bad_svc = wrap(CurlCommand {
            path: "/".into(),
            args: vec![],
            target: Some(curl_command::Target::Service("missing".into())),
        });
        assert_eq!(
            validate_targets(&[bad_svc], &gateways, &services).as_deref(),
            Some("service \"missing\" not found (available: billing, users)")
        );
    }

    /// A check reads the app from its checkout's parse, and opens no session
    /// to do so: a source that does not parse fails it, with the errors, and
    /// leaves nothing listed.
    #[tokio::test]
    async fn a_check_reads_the_parse_and_opens_no_session() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::write(root.join("encore.app.json"), "{}").unwrap();
        // The same bucket twice: an error the parser reports.
        std::fs::write(
            root.join("a.ts"),
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"uploads\");\n\
             export const b = new Bucket(\"uploads\");\n",
        )
        .unwrap();
        let workspaces = Registry::for_tests();
        let mut stream = start(CheckParams {
            workspaces: workspaces.clone(),
            infra: InfraManager::new(Arc::new(
                crate::daemon::infra::postgres::ExternalDriver::new("localhost:5432"),
            )),
            app_root: root.clone(),
            service_set: None,
            color: false,
            resource_bindings: Default::default(),
            env: None,
            commands: Vec::new(),
            ready_timeout: Some(Duration::from_secs(20)),
            shutdown: CancellationToken::new(),
            secrets: Arc::new(crate::daemon::secrets::SecretManager::offline()),
        });
        let mut output = String::new();
        let mut complete = None;
        while let Some(msg) = stream.next().await {
            match msg.unwrap().msg {
                Some(check_message::Msg::Output(out)) => {
                    output.push_str(&String::from_utf8_lossy(&out.stdout));
                    output.push_str(&String::from_utf8_lossy(&out.stderr));
                }
                Some(check_message::Msg::Complete(done)) => complete = Some(done),
                _ => {}
            }
        }
        let complete = complete.expect("the check completes");
        assert!(!complete.error.is_empty(), "{complete:?}");
        assert!(
            output.contains("the application has 1 error(s)"),
            "{output}"
        );
        assert!(
            workspaces.sessions().is_empty(),
            "the check opened a session"
        );
        let parse = workspaces
            .parse_if_any(&root)
            .expect("the checkout's parse");
        assert!(parse.current().unwrap().error_message().is_some());
    }
}
