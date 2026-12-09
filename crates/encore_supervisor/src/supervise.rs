//! Running the plan: start every process, keep them up, and drain them.
//!
//! The container ends in one of three ways:
//!
//! - **SIGTERM or SIGINT**: the services keep serving for the plan's
//!   [`drain_delay`](Plan::drain_delay), then every process is stopped in
//!   reverse dependency order, each wave at once, and the supervisor exits 0.
//!   A second signal exits at once, and the kernel kills whatever is left with
//!   PID 1.
//! - **A process gives up** — its unit fails, whether by exhausting its
//!   restarts or by a failure its policy does not restart: everything is
//!   stopped and the supervisor exits 1, so the orchestrator reschedules the
//!   container rather than leaving it half up.
//! - **Every process has exited on its own**: the supervisor exits 0, or 1 if
//!   any of them failed. A container with no processes at all, the stock
//!   gateway image's, runs until it is signalled.
//! - **The edge stops serving on its own**: everything is stopped and the
//!   supervisor exits 1, as when a process gives up.
//!
//! Whichever it is, the edge starts draining first — its healthz fails while
//! it keeps serving — or, where a gateway program owns the external port, the
//! program is told to, and the services stop behind it. The program stops
//! after them, and the edge, serving egress to the end, last
//! ([`crate::edge`]). Only a signal waits the drain delay first: a container
//! going down for any other reason is better rescheduled soon.
//!
//! Once every process has stopped, their output is written to the process log
//! files, the last lifecycle events are logged, within
//! [`LIFECYCLE_DRAIN_TIMEOUT`], then the log collector reads every process log
//! file to its end and its sinks flush; the files get half of
//! [`LOG_DRAIN_TIMEOUT`], the collector the rest
//! ([`LogCollectorHandle::drain`](encore_log_collector::LogCollectorHandle::drain)).
//! Then the supervisor exits, logging what was lost. A second signal skips
//! that too.
//!
//! While they run, every process's CPU time and memory are exported to the
//! runtime config's metrics destination, under a resource naming the
//! process (`encore_telemetry::metrics::ProcessMetrics`); a last collection,
//! read before the processes are stopped, is exported while the logs drain.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use encore_log_collector::{Drained, LogCollector, LogCollectorConfig};
use encore_procmgr::{Manager, ManagerError, ProcessLogs, SupervisorConfig, UnitState};
use encore_runtimecfg::pb;
use encore_telemetry::console::{ConsoleWriter, Encoder};
use encore_telemetry::metrics::ProcessMetrics;
use encore_telemetry::semconv::attr;
use encore_telemetry::{
    ExportConfig, MeterProvider, MetricsConfig, MetricsExporter, OtlpMetricsExporter, Resource,
    ResourceConfig,
};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc;

use crate::edge::{self, EdgeError, RunningEdge};
use crate::lifecycle::{self, Notice};
use crate::log::{self, LOG_DIR_ENV, LogDir};
use crate::plan::{self, Plan, PlanError};
use crate::secrets::{self, SecretsError};
use crate::spec::{self, SpecError};

/// How often the unit states are checked, in case a state change event was
/// dropped on a full buffer.
const STATUS_INTERVAL: Duration = Duration::from_secs(1);

/// How long the last lifecycle events get to be logged once every process
/// has stopped.
pub const LIFECYCLE_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// How long the stopped processes' output gets to be written to the process
/// log files, and the log collector, after the lifecycle events, to read every
/// file to its end and flush to stdout, stderr and the telemetry
/// destinations.
pub const LOG_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the supervisor's own last lines get to reach stderr on exit, and
/// before a panic is reported.
pub const LOG_FLUSH: Duration = Duration::from_millis(500);

/// What shutting down takes once every process has stopped. Kubernetes' grace
/// period keeps it free ([`Plan::drain_delay`]): a container killed before
/// the logs are drained loses what is left.
pub const SHUTDOWN_TAIL: Duration = LIFECYCLE_DRAIN_TIMEOUT
    .saturating_add(LOG_DRAIN_TIMEOUT)
    .saturating_add(LOG_FLUSH);

/// Lifecycle events buffered between the process manager and the loop.
const EVENT_BUFFER: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Spec(#[from] SpecError),
    #[error("failed to load runtime config: {0}")]
    Config(#[from] encore_runtimecfg::LoadError),
    #[error(
        "no runtime config provided: set {} or {}",
        encore_runtimecfg::RUNTIME_CONFIG_ENV,
        encore_runtimecfg::RUNTIME_CONFIG_PATH_ENV
    )]
    NoConfig,
    #[error(transparent)]
    Secrets(#[from] SecretsError),
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error("failed to create process log directory (set {LOG_DIR_ENV} to override): {0}")]
    LogDir(std::io::Error),
    #[error("failed to create Pub/Sub push socket directory: {0}")]
    PushDir(std::io::Error),
    #[error("failed to create edge socket directory: {0}")]
    EdgeDir(std::io::Error),
    #[error("failed to start edge: {0}")]
    Edge(#[from] EdgeError),
    #[error("failed to install signal handlers: {0}")]
    Signals(std::io::Error),
}

/// Why supervision ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ending {
    Signalled(&'static str),
    StartFailed { unit: String },
    GaveUp { unit: String },
    AllExited { failed: bool },
    EdgeEnded(String),
}

/// Read the spec and the runtime config from the environment, and run the
/// container, routing the supervisor's own records through `logs`. Returns
/// the exit code.
pub async fn run(logs: Arc<ConsoleWriter>) -> u8 {
    match load_and_supervise(&logs).await {
        Ok(code) => code,
        Err(err) => {
            tracing::error!("{err}");
            1
        }
    }
}

async fn load_and_supervise(logs: &ConsoleWriter) -> Result<u8, Error> {
    let spec = spec::load(&spec::path_from_env())?;
    let mut runtime = encore_runtimecfg::load_from_env()?.ok_or(Error::NoConfig)?;
    spec::fill_gateway_cors(&spec, &mut runtime);
    spec::fill_gateway_paths(&spec, &mut runtime);
    spec::fill_gateway_csrf(&spec, &mut runtime);
    // Before planning: the env vars the plan gives a service are resolved
    // with the values of its secrets.
    secrets::resolve(&spec, &mut runtime).await?;
    let env: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let var = |key: &str| env.get(key).cloned();

    let cloud = runtime
        .environment
        .as_ref()
        .map_or(pb::environment::Cloud::Unspecified, |e| e.cloud());
    // The collector converts every record for the deploy target.
    let encoder = Encoder::for_cloud(cloud).with_env(var);

    let push_dir = private_dir("encore-push-").map_err(Error::PushDir)?;
    let edge_dir = private_dir("encore-edge-").map_err(Error::EdgeDir)?;
    let plan = plan::plan(
        &spec,
        &runtime,
        &env,
        push_dir.path(),
        edge_dir.path(),
        probe_port,
    )?;
    let left_out = encore_runtimecfg::env_vars::left_out(&runtime);
    if !left_out.is_empty() {
        tracing::warn!(
            names = ?left_out,
            "the runtime config gives environment variables Encore sets itself (names starting \
             with ENCORE_, and PORT), which no process is given"
        );
    }
    let image_has_services = spec
        .processes
        .iter()
        .any(|p| spec::hosted_service(p).is_some());
    if image_has_services && plan.processes.iter().all(|p| p.service.is_none()) {
        tracing::warn!(
            "the runtime config's hosted_services names none of the image's services, so \
             none of them run"
        );
    }
    for gateway in spec
        .processes
        .iter()
        .filter(|p| p.role == pb::process::Role::Gateway as i32)
    {
        tracing::warn!(
            process = %gateway.id,
            "the container spec lists a gateway process, which is not run: the supervisor \
             serves the container's edge itself"
        );
    }
    for process in &plan.processes {
        tracing::info!(
            process = %process.id,
            service = process.service.as_deref(),
            listen = process.listen.map(|a| a.to_string()),
            socket = process.socket.as_ref().map(|p| p.display().to_string()),
            push_socket = process.push_socket.as_ref().map(|p| p.display().to_string()),
            "planned"
        );
    }
    let dir = LogDir::create(var).map_err(Error::LogDir)?;
    let destinations = runtime
        .deployment
        .as_ref()
        .and_then(|d| d.observability.as_ref())
        .map_or(&[][..], |o| &o.logs);
    let identity = resource_config(&runtime);
    let resource = Resource::new(&identity);
    let collector = LogCollectorConfig {
        resource: resource.to_otlp().attributes,
        // A Worker's records are its service's, naming the Worker.
        workers: plan
            .processes
            .iter()
            .filter(|p| p.role == pb::process::Role::Worker)
            .filter_map(|p| {
                let worker = p.env.get(crate::plan::WORKER_ENV)?;
                Some((p.id.clone(), (p.service.clone()?, worker.clone())))
            })
            .collect(),
        ..LogCollectorConfig::from_proto(dir.path(), encoder, destinations, |err| {
            tracing::error!("logs are not exported to a destination: {err}")
        })
    };
    let metrics = process_metrics(&runtime, resource, &plan.processes);
    // Listening before anything starts, until everything has stopped.
    let edge = edge::start(&plan.edge, identity).await?;
    let code = supervise(plan, edge, collector, metrics, logs).await;
    // Removes the run's directories.
    drop(dir);
    drop(push_dir);
    drop(edge_dir);
    code
}

/// A directory for sockets: fresh, under the temporary directory, `0700`
/// and so the supervisor's user's alone, and removed on exit. Every process
/// runs as that user, so the edge and the processes can connect to each
/// other's sockets there, and no other user can. The push sockets go in one,
/// which services bind; the signing service's and gateway programs' in
/// another, `edge_dir`, whose names cannot meet a service's.
fn private_dir(prefix: &str) -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
}

/// What the processes' CPU time and memory are recorded with: a meter
/// provider per process exporting to the runtime config's usable metrics
/// destinations, if there is one.
fn process_metrics(
    runtime: &pb::RuntimeConfig,
    resource: Resource,
    processes: &[crate::plan::Process],
) -> Option<ProcessMetrics> {
    let (metrics, config) = metrics_config(runtime, |k| std::env::var(k).ok())?;
    let handle = tokio::runtime::Handle::current();
    let exporter = OtlpMetricsExporter::from_proto(
        metrics,
        &config,
        ExportConfig::default(),
        &handle,
        |err| tracing::error!("process metrics are not exported to a destination: {err}"),
    )?;
    let exporter = Arc::new(exporter) as Arc<dyn MetricsExporter>;
    let owners: std::collections::HashMap<_, _> = processes
        .iter()
        .filter_map(|p| {
            let service = p.service.clone()?;
            let worker = p.env.get(crate::plan::WORKER_ENV).cloned();
            Some((p.id.clone(), (service, worker)))
        })
        .collect();
    Some(ProcessMetrics::new_for_instances(move |name, instance| {
        let owner = owners.get(name);
        let service = owner.map_or(name, |(service, _)| service.as_str());
        let mut resource = resource
            .clone()
            .with_attribute(attr::SERVICE_NAME, service.to_owned())
            .with_attribute(attr::SERVICE_INSTANCE_ID, instance.to_owned());
        if let Some((_, Some(worker))) = owner {
            resource = resource.with_attribute(attr::ENCORE_WORKER_NAME, worker.clone());
        }
        MeterProvider::start(config, resource, exporter.clone(), &handle)
    }))
}

/// The runtime config's metrics destinations and settings, overridden by
/// the OpenTelemetry metric variables read through `get`.
fn metrics_config(
    runtime: &pb::RuntimeConfig,
    get: impl Fn(&str) -> Option<String>,
) -> Option<(&[pb::MetricsProvider], MetricsConfig)> {
    let deployment = runtime.deployment.as_ref()?;
    let metrics = &deployment.observability.as_ref()?.metrics;
    Some((metrics, MetricsConfig::default().with_env(get)))
}

/// The supervisor's process identity and deployment metadata.
fn resource_config(runtime: &pb::RuntimeConfig) -> ResourceConfig {
    use encore_telemetry::semconv::value::encore_env_type;
    use pb::environment::Type;
    let environment = runtime.environment.clone().unwrap_or_default();
    let deployment = runtime.deployment.clone().unwrap_or_default();
    let env_type = match environment.env_type() {
        Type::Unspecified => "",
        Type::Development => encore_env_type::DEVELOPMENT,
        Type::Production => encore_env_type::PRODUCTION,
        Type::Ephemeral => encore_env_type::EPHEMERAL,
        Type::Test => encore_env_type::TEST,
    };
    ResourceConfig {
        service_name: crate::log::SERVICE.to_owned(),
        service_version: deployment.revision,
        app_slug: environment.app_slug,
        env_name: environment.env_name,
        env_type: env_type.to_string(),
        deploy_id: deployment.deploy_id,
        instance_id: encore_telemetry::resource::process_instance_id().to_owned(),
        process_mode: None,
    }
}

/// What `addr` can be listened on as right now: itself, or, for port 0, with
/// the ephemeral port the OS picks.
fn probe_port(addr: SocketAddr) -> Option<SocketAddr> {
    std::net::TcpListener::bind(addr).ok()?.local_addr().ok()
}

/// Run `plan` until it ends, beside the running `edge`, its output collected
/// by a log collector configured with `collector`, its processes' CPU time
/// and memory recorded with `metrics` when given, and return the exit code.
/// The supervisor's own records go through the collector while it runs.
pub async fn supervise(
    plan: Plan,
    mut edge: RunningEdge,
    collector: LogCollectorConfig,
    metrics: Option<ProcessMetrics>,
    logs: &ConsoleWriter,
) -> Result<u8, Error> {
    let mut signals = Signals::install()?;
    let order = plan.start_order();
    let owner = plan.port_owner().map(|p| p.id.clone());
    let drain_delay = plan.drain_delay;
    let mut units = plan.units();
    edge.register(&mut units, &plan.processes);

    let process_logs = ProcessLogs::new(&collector.dir);
    let (collector, records) = LogCollector::spawn(collector, Vec::new());
    log::attach(logs, records);

    let (manager, events) = Manager::with_events(
        units,
        SupervisorConfig {
            event_buffer: EVENT_BUFFER,
            ..SupervisorConfig::new(process_logs)
        },
    );
    let (notices_tx, mut notices) = mpsc::unbounded_channel();
    let lifecycle = tokio::spawn(lifecycle::forward(events, notices_tx, collector.syncer()));
    let metrics = metrics.map(Arc::new);
    let observing = metrics
        .clone()
        .map(|metrics| tokio::spawn(observe(manager.clone(), metrics)));

    let ending = match start_all(&manager, &order, &mut notices, &mut signals, &mut edge).await {
        Some(ending) => ending,
        None => watch(&manager, &mut notices, &mut signals, &mut edge).await,
    };
    match &ending {
        Ending::Signalled(signal) => tracing::info!("received {signal}; stopping"),
        Ending::StartFailed { unit } => tracing::error!(unit, "could not start; stopping"),
        Ending::GaveUp { unit } => tracing::error!(unit, "gave up; stopping the container"),
        Ending::AllExited { .. } => tracing::info!("every process has exited"),
        Ending::EdgeEnded(why) => tracing::error!("{why}; stopping the container"),
    }

    let hold = match ending {
        Ending::Signalled(_) => drain_delay,
        _ => Duration::ZERO,
    };
    let drained = tokio::select! {
        _ = stop(&manager, edge, owner.as_deref(), hold, metrics.as_deref()) => true,
        signal = signals.next() => {
            tracing::warn!("received {signal} while stopping; exiting without waiting");
            false
        }
    };
    if let Some(observing) = observing {
        observing.abort();
    }
    if !drained {
        logs.detach();
        return Ok(1);
    }
    let flushed = async {
        if let Some(metrics) = &metrics {
            let flush = tokio::time::timeout(LOG_DRAIN_TIMEOUT, metrics.shutdown());
            if flush.await.is_err() {
                tracing::warn!("stopped before the last process metrics were exported");
            }
        }
    };
    let drain = collector.drain(LOG_DRAIN_TIMEOUT, |share| async move {
        let _ = manager.drain_logs(share).await;
        let process_lines = manager.status().await.map_or(0, |s| s.dropped_log_lines);
        drop(manager);
        // The stream ends with the manager's actor.
        let _ = tokio::time::timeout(LIFECYCLE_DRAIN_TIMEOUT, lifecycle).await;
        logs.detach();
        process_lines
    });
    let (drained, ()) = tokio::join!(drain, flushed);
    report_losses(&drained, logs.dropped());

    Ok(match ending {
        Ending::Signalled(_) | Ending::AllExited { failed: false } => 0,
        Ending::StartFailed { .. }
        | Ending::GaveUp { .. }
        | Ending::AllExited { failed: true }
        | Ending::EdgeEnded(_) => 1,
    })
}

/// Log what was lost on the way out, now that records print on stderr:
/// draining the process log files (`drained`), and on the supervisor's own
/// stderr queue (`console_lines`).
fn report_losses(drained: &Drained, console_lines: u64) {
    for loss in drained.losses() {
        tracing::warn!("{loss}");
    }
    if console_lines > 0 {
        tracing::warn!(
            lines = console_lines,
            "dropped the supervisor's own lines while stderr was not read"
        );
    }
}

/// Keeps `metrics` observing each process's current pid, as the manager
/// reports them every [`STATUS_INTERVAL`], until the manager stops.
async fn observe(manager: Manager, metrics: Arc<ProcessMetrics>) {
    let mut tick = tokio::time::interval(STATUS_INTERVAL);
    loop {
        tick.tick().await;
        let Ok(processes) = manager.measured_processes().await else {
            return;
        };
        metrics.set_instances(
            processes
                .iter()
                .map(|p| (p.unit.as_str(), p.pid, p.service_instance_id.as_str())),
        );
    }
}

/// Start every process in `order`. Returns early with how supervision ended
/// if a start fails, a process gives up or a signal arrives first.
///
/// The starts are asked for in order, so each process is spawned after the
/// ones it runs after, but awaited together: a start resolves only once its
/// process is ready, and one process's readiness does not hold up the rest.
async fn start_all(
    manager: &Manager,
    order: &[String],
    notices: &mut mpsc::UnboundedReceiver<Notice>,
    signals: &mut Signals,
    edge: &mut RunningEdge,
) -> Option<Ending> {
    let mut starts: Vec<_> = order
        .iter()
        .map(|id| (id, Box::pin(manager.start(id.as_str()))))
        .collect();
    while !starts.is_empty() {
        // Polled in order, which is what asks for the starts in order.
        let next = std::future::poll_fn(|cx| {
            for i in 0..starts.len() {
                if let Poll::Ready(started) = starts[i].1.as_mut().poll(cx) {
                    return Poll::Ready((starts.remove(i).0, started));
                }
            }
            Poll::Pending
        });
        tokio::select! {
            (id, started) = next => match started {
                Ok(()) => {}
                // The process ran, and ended before it was ready. Its unit's
                // state says how, as it does for one that ends later.
                Err(ManagerError::NotReady { .. } | ManagerError::ExitedBeforeReady { .. }) => {}
                Err(err) => {
                    tracing::error!(unit = %id, "{}", describe(&err));
                    return Some(Ending::StartFailed { unit: id.clone() });
                }
            },
            Some(Notice::State { unit, state }) = notices.recv() => {
                edge.observe(&unit, state);
                if state == UnitState::Failed {
                    return Some(Ending::GaveUp { unit });
                }
            }
            signal = signals.next() => return Some(Ending::Signalled(signal)),
            why = edge.ended() => return Some(Ending::EdgeEnded(why)),
        }
    }
    None
}

/// Stop every process, then the edge. However supervision ended, the edge
/// drains while the services stop, and so does a gateway program that owns
/// the external port, whose stop is then its second signal, not its first.
/// The services keep serving for `hold` after the drain begins, while load
/// balancers see healthz fail and stop routing to the container. Right
/// before they are stopped, `metrics` read the processes for their last
/// collection.
async fn stop(
    manager: &Manager,
    edge: RunningEdge,
    owner: Option<&str>,
    hold: Duration,
    metrics: Option<&ProcessMetrics>,
) {
    edge.drain();
    let told = match owner {
        Some(owner) => tell_to_drain(manager, owner).await,
        None => false,
    };
    let draining = edge.takes_external() || told;
    if edge.takes_external() {
        tracing::info!("the edge is draining: healthz reports unavailable");
    }
    if draining && !hold.is_zero() {
        tracing::info!(
            seconds = hold.as_secs_f64(),
            "the services keep serving while load balancers stop routing here"
        );
        tokio::time::sleep(hold).await;
    }
    if let Some(metrics) = metrics {
        if let Ok(processes) = manager.measured_processes().await {
            metrics.set_instances(
                processes
                    .iter()
                    .map(|p| (p.unit.as_str(), p.pid, p.service_instance_id.as_str())),
            );
        }
        metrics.hold();
    }
    let _ = manager.shutdown().await;
    edge.stop().await;
}

/// Watch the running processes until something ends supervision.
async fn watch(
    manager: &Manager,
    notices: &mut mpsc::UnboundedReceiver<Notice>,
    signals: &mut Signals,
    edge: &mut RunningEdge,
) -> Ending {
    let mut tick = tokio::time::interval(STATUS_INTERVAL);
    loop {
        tokio::select! {
            signal = signals.next() => return Ending::Signalled(signal),
            why = edge.ended() => return Ending::EdgeEnded(why),
            Some(Notice::State { unit, state }) = notices.recv() => {
                edge.observe(&unit, state);
                if state == UnitState::Failed {
                    return Ending::GaveUp { unit };
                }
            }
            _ = tick.tick() => {
                // A signal is still heard while the manager is busy.
                let status = tokio::select! {
                    status = manager.status() => status,
                    signal = signals.next() => return Ending::Signalled(signal),
                };
                let Ok(status) = status else {
                    return Ending::AllExited { failed: true };
                };
                if let Some(failed) = status.units.iter().find(|u| u.state == UnitState::Failed) {
                    return Ending::GaveUp { unit: failed.name.0.clone() };
                }
                edge.reconcile(&status.units);
                // A unit stopping on its own, having failed its readiness
                // probe, may yet be restarted. A container with no units is
                // the edge alone, until it is signalled.
                if !status.units.is_empty()
                    && status.units.iter().all(|u| u.state == UnitState::Inactive)
                {
                    return Ending::AllExited { failed: false };
                }
            }
        }
    }
}

/// Sends the gateway program that owns the external port a SIGTERM of its
/// own, ahead of the one that stops it: the first starts its drain, so load
/// balancers see healthz fail while the services still serve behind it.
/// Returns whether the program was told.
async fn tell_to_drain(manager: &Manager, gateway: &str) -> bool {
    let pid = manager.status().await.ok().and_then(|status| {
        status
            .units
            .into_iter()
            .find(|u| u.name.as_str() == gateway)
            .and_then(|u| u.pid)
    });
    let Some(pid) = pid.and_then(|pid| i32::try_from(pid).ok()) else {
        return false;
    };
    // SAFETY: `kill` has no memory-safety preconditions; at worst the pid is
    // gone and it fails with ESRCH, which leaves nothing to drain.
    let sent = unsafe { libc::kill(pid, libc::SIGTERM) } == 0;
    if sent {
        tracing::info!(unit = gateway, "told the gateway program to start draining");
    }
    sent
}

/// A manager error with its causes, as one line. Most layers already print
/// their cause, so only the ones that do not are appended.
fn describe(err: &ManagerError) -> String {
    let mut message = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message = format!("{message}: {text}");
        }
        source = cause.source();
    }
    message
}

/// The signals that stop the container.
struct Signals {
    term: Signal,
    int: Signal,
}

impl Signals {
    fn install() -> Result<Self, Error> {
        Ok(Signals {
            term: signal(SignalKind::terminate()).map_err(Error::Signals)?,
            int: signal(SignalKind::interrupt()).map_err(Error::Signals)?,
        })
    }

    /// The next stop signal, by name.
    async fn next(&mut self) -> &'static str {
        tokio::select! {
            _ = self.term.recv() => "SIGTERM",
            _ = self.int.recv() => "SIGINT",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_log_collector::{SinkStats, Stats};
    use encore_telemetry::console::Delivery;
    use encore_telemetry::console::testing::Shared;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn a_port_probe_finds_an_ephemeral_port_and_not_a_taken_one() {
        let any = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
        let picked = probe_port(any).unwrap();
        assert_ne!(picked.port(), 0);
        assert_eq!(picked.ip(), any.ip());

        let held = std::net::TcpListener::bind(any).unwrap();
        assert_eq!(probe_port(held.local_addr().unwrap()), None);
    }

    #[test]
    fn every_loss_is_reported() {
        let out = Shared::default();
        let writer = Arc::new(
            ConsoleWriter::new(Encoder::Json)
                .with_output(out.clone())
                .with_delivery(Delivery::Direct),
        );
        let drained = Drained {
            stats: Stats {
                cri_errors: 1,
                sinks: vec![SinkStats {
                    name: "console".into(),
                    dropped: 5,
                }],
                ..Default::default()
            },
            process_lines: 6,
        };
        let subscriber = tracing_subscriber::registry().with(
            encore_telemetry::console::tracing::Layer::new(writer.clone()),
        );
        tracing::subscriber::with_default(subscriber, || {
            report_losses(&drained, 7);
            report_losses(&Drained::default(), 0);
        });

        let messages: Vec<String> = out
            .lines()
            .into_iter()
            .map(|l| {
                assert_eq!(l["level"], "warn", "{l}");
                l["message"].as_str().unwrap().to_owned()
            })
            .collect();
        let mut want = drained.losses();
        want.push("dropped the supervisor's own lines while stderr was not read".into());
        assert_eq!(messages, want);
    }

    #[test]
    fn process_metrics_take_the_otel_metric_variables() {
        let runtime = pb::RuntimeConfig {
            deployment: Some(pb::Deployment {
                observability: Some(pb::Observability {
                    metrics: Vec::new(),

                    telemetry: Some(pb::Telemetry {
                        ..Default::default()
                    }),

                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let env = |k: &str| match k {
            "OTEL_METRIC_EXPORT_INTERVAL" => Some("5000".into()),
            "OTEL_METRIC_EXPORT_TIMEOUT" => Some("2000".into()),
            "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE" => Some("delta".into()),
            _ => None,
        };
        let (_, config) = metrics_config(&runtime, env).unwrap();
        assert_eq!(
            config,
            MetricsConfig {
                temporality: Some(encore_telemetry::metrics::TemporalityPreference::Delta),
                interval: Duration::from_secs(5),
                interval_override: Some(Duration::from_secs(5)),
                export_timeout: Duration::from_secs(2),
            }
        );
    }
}
