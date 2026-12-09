//! The container's edge, served by the supervisor itself (build ADR 0007):
//! the gateway core, linked in, and the signing service gateway programs
//! sign and verify calls through.
//!
//! [`start`] binds the edge's listeners before any process starts, so a
//! service finds egress listening, and a load balancer the external port
//! taken, from the first moment either is used: they are the container's
//! readiness, as the gateway process's probe was. The edge then serves until
//! [`RunningEdge::stop`], which the supervisor calls once every process has
//! stopped, so services can call out, and the edge answer for them, to the
//! end.
//!
//! The edge records edge spans, as the gateway did, to the destination its
//! slice names, and its log lines join the supervisor's, each in the span of
//! the request it is about. A request the edge fails to handle is pingora's
//! to answer: a panic in its handling ends that request's task, not the
//! supervisor. Should the edge stop serving on its own, the container is
//! taken down ([`RunningEdge::ended`]), rather than left with no way in or
//! out.
//!
//! # The signing service
//!
//! With a gateway program in the container, the supervisor also serves the
//! signing service (`encore_call_signing`) on a socket in the edge's
//! directory, from before the programs start until after they stop. It
//! answers only the programs the supervisor started: each program's process
//! id is registered as it is spawned, every time it is, and unregistered once
//! the process manager lets go of it, having reaped it
//! ([`RunningEdge::register`]).

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use encore_call_signing::{Client, Clients, SigningServer};
use encore_gateway::GatewayError;
use encore_gateway::container::{ContainerGateway, DrainHandle, WorkerHealth};
use encore_gateway::edge::EdgeConfig;
use encore_procmgr::{
    BoxFuture, ExecError, InstanceId, Running, StartContext, Unit, UnitExecutor, UnitName,
    UnitState, UnitStatus,
};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::plan::{self, EDGE_STOP_TIMEOUT};

/// How long the signing service gets to finish the calls in flight once the
/// programs have stopped, out of [`EDGE_STOP_TIMEOUT`]. Its callers are gone,
/// so there are none but a call a program's descendant is still making.
const SIGNING_STOP_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum EdgeError {
    #[error("failed to listen on {0}: {1}")]
    Listen(SocketAddr, io::Error),
    #[error(transparent)]
    Gateway(#[from] GatewayError),
    #[error("failed to listen for signing service on {0}: {1}")]
    Signing(PathBuf, io::Error),
}

/// The edge, serving.
pub struct RunningEdge {
    drain: DrainHandle,
    workers: Workers,
    stop: watch::Sender<bool>,
    /// None once it has ended.
    served: Option<JoinHandle<Result<(), GatewayError>>>,
    /// Whether it takes the external port.
    external: bool,
    signing: Option<RunningSigning>,
}

struct RunningSigning {
    clients: Clients,
    stop: oneshot::Sender<()>,
    served: JoinHandle<Result<(), tonic::transport::Error>>,
}

/// Binds the listeners `edge` plans, starts the signing service if it plans
/// one, and serves the edge.
pub async fn start(
    edge: &plan::Edge,
    resource: encore_telemetry::ResourceConfig,
) -> Result<RunningEdge, EdgeError> {
    let bind = |addr: SocketAddr| {
        std::net::TcpListener::bind(addr).map_err(|err| EdgeError::Listen(addr, err))
    };
    let external = edge.external.map(bind).transpose()?;
    let egress = bind(edge.egress)?;

    let mut config = EdgeConfig::from_runtime_config(&edge.slice);
    config.resource = resource;
    let telemetry = config.start(&tokio::runtime::Handle::current());
    let (gateway, warnings) = ContainerGateway::new(&edge.slice);
    for warning in warnings {
        tracing::warn!("{warning}");
    }
    let workers = WorkerHealth::default();
    for id in &edge.workers {
        workers.expect(id);
    }
    let mut gateway = gateway
        .with_telemetry(telemetry)
        .with_workers(workers.clone());
    for (name, socket) in &edge.programs {
        gateway = gateway.with_program(name, socket)?;
    }
    for name in &edge.missing_programs {
        tracing::warn!(
            gateway = %name,
            "the gateway has code, and its program does not run in this container; its \
             requests are answered 503"
        );
        gateway = gateway.with_missing_program(name)?;
    }

    let signing = match &edge.signing_socket {
        Some(socket) => Some(start_signing(&edge.slice, socket.clone())?),
        None => None,
    };

    tracing::info!(
        external = edge.external.map(|a| a.to_string()),
        egress = %edge.egress,
        gateways = ?gateway.hosted_gateways(),
        programs = ?edge.programs.keys().collect::<Vec<_>>(),
        "serving the edge"
    );
    let drain = gateway.drain_handle();
    let (stop, stopped) = watch::channel(false);
    let served = tokio::spawn(gateway.serve_listeners(external, Some(egress), stopped));
    Ok(RunningEdge {
        drain,
        workers: Workers::new(workers),
        stop,
        served: Some(served),
        external: edge.external.is_some(),
        signing,
    })
}

/// The Workers' health, as the supervisor tells healthz of it: by the state
/// changes it hears of, and by the manager's status, which catches up on any
/// that were dropped.
struct Workers {
    health: WorkerHealth,
    /// Each unit's instance, as the status last said.
    instances: BTreeMap<String, InstanceId>,
}

impl Workers {
    fn new(health: WorkerHealth) -> Self {
        Workers {
            health,
            instances: BTreeMap::new(),
        }
    }

    fn observe(&self, unit: &str, state: UnitState) {
        match state {
            UnitState::Active => self.health.running(unit),
            UnitState::Inactive => self.health.finished(unit),
            _ => self.health.down(unit),
        }
    }

    /// `unit` is in `state`, on `instance`, as the status says. On another
    /// instance than the status last said, it has restarted since, so a
    /// Worker's uptime starts over even when no state change said it went
    /// down.
    fn reconcile(&mut self, unit: &str, state: UnitState, instance: Option<InstanceId>) {
        if let Some(instance) = instance {
            let last = self.instances.insert(unit.to_string(), instance);
            if last.is_some_and(|last| last != instance) {
                self.health.down(unit);
            }
        }
        self.observe(unit, state);
    }
}

/// Serves the signing service at `socket`, signing and verifying with the
/// edge's `slice`, which holds the keys, for the programs registered in its
/// clients.
fn start_signing(
    slice: &encore_runtimecfg::pb::RuntimeConfig,
    socket: PathBuf,
) -> Result<RunningSigning, EdgeError> {
    let clients = Clients::new();
    // What it could make no use of is what the edge could not either, which
    // the edge has warned about: the two read the same methods.
    let (server, _) = SigningServer::new(slice, clients.clone());
    let (stop, stopped) = oneshot::channel::<()>();
    let serving = server
        .bind(socket.clone(), async {
            let _ = stopped.await;
        })
        .map_err(|err| EdgeError::Signing(socket.clone(), err))?;
    tracing::info!(socket = %socket.display(), "serving the signing service");
    Ok(RunningSigning {
        clients,
        stop,
        served: tokio::spawn(serving),
    })
}

impl RunningEdge {
    /// Starts the drain: healthz answers 503, so load balancers stop routing
    /// to the container, while requests are still served.
    pub fn drain(&self) {
        self.drain.start();
    }

    /// Tells healthz that `unit`'s process is in `state`, which it reports a
    /// Worker's health by.
    pub fn observe(&self, unit: &str, state: UnitState) {
        self.workers.observe(unit, state);
    }

    /// Brings healthz up to `units`, the manager's status. The state changes
    /// [`observe`](Self::observe) is told of are sent best effort, and may be
    /// dropped under load; the status is what they would have said.
    pub fn reconcile(&mut self, units: &[UnitStatus]) {
        for unit in units {
            self.workers
                .reconcile(unit.name.as_str(), unit.state, unit.instance);
        }
    }

    /// Whether the edge takes the external port, and so the container's
    /// traffic drains through it.
    pub fn takes_external(&self) -> bool {
        self.external
    }

    /// Has each gateway program among `processes` registered with the
    /// signing service under its unit in `units`, whenever it is spawned, for
    /// as long as its process runs.
    pub fn register(&self, units: &mut BTreeMap<UnitName, Unit>, processes: &[plan::Process]) {
        let Some(signing) = &self.signing else {
            return;
        };
        for process in processes {
            let (Some(gateway), Some(service)) = (&process.gateway, &process.service) else {
                continue;
            };
            let Some(unit) = units.get_mut(&UnitName::new(process.id.clone())) else {
                continue;
            };
            unit.exec = Arc::new(Registering {
                inner: Arc::clone(&unit.exec),
                clients: signing.clients.clone(),
                client: Client {
                    gateway: gateway.clone(),
                    service: service.clone(),
                },
            });
        }
    }

    /// Resolves if the edge stops serving before it is told to, with why;
    /// never otherwise.
    pub async fn ended(&mut self) -> String {
        let Some(served) = self.served.as_mut() else {
            return std::future::pending().await;
        };
        let ended = served.await;
        self.served = None;
        match ended {
            Ok(Ok(())) => "the edge stopped serving".to_string(),
            Ok(Err(err)) => format!("the edge stopped serving: {err}"),
            Err(err) => format!("the edge stopped serving: {err}"),
        }
    }

    /// Stops the signing service, then the edge, within
    /// [`EDGE_STOP_TIMEOUT`]: the edge stops taking connections, finishes the
    /// requests in flight and exports the edge spans it holds. Called once
    /// every process has stopped.
    pub async fn stop(mut self) {
        let deadline = tokio::time::Instant::now() + EDGE_STOP_TIMEOUT;
        if let Some(signing) = self.signing.take() {
            let _ = signing.stop.send(());
            let stopped = tokio::time::timeout(SIGNING_STOP_TIMEOUT, signing.served).await;
            if let Ok(Ok(Err(err))) = stopped {
                tracing::warn!("the signing service: {err}");
            }
        }
        let _ = self.stop.send(true);
        let Some(served) = self.served.take() else {
            return;
        };
        match tokio::time::timeout_at(deadline, served).await {
            Ok(Ok(Ok(()))) => tracing::info!("the edge stopped"),
            Ok(Ok(Err(err))) => tracing::error!("the edge: {err}"),
            Ok(Err(err)) => tracing::error!("the edge: {err}"),
            Err(_) => tracing::warn!(
                seconds = EDGE_STOP_TIMEOUT.as_secs(),
                "the edge did not stop in time; stopping with requests in flight"
            ),
        }
    }
}

/// Runs a gateway program's unit as `inner` does, registering each process
/// it spawns with the signing service as `client`, until the process manager
/// lets go of the process.
#[derive(Debug)]
struct Registering {
    inner: Arc<dyn UnitExecutor>,
    clients: Clients,
    client: Client,
}

#[async_trait]
impl UnitExecutor for Registering {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        let mut running = self.inner.start(cx).await?;
        let Some(pid) = running.pid else {
            return Ok(running);
        };
        self.clients.register(pid, self.client.clone());
        // The manager holds the handle while the process runs, and drops it
        // once the process has exited: once stopped, after its stop, or, having
        // exited on its own, when the exit is reported. The registration goes
        // with it.
        let registration = Registration {
            clients: self.clients.clone(),
            pid,
        };
        let stop = running.stop;
        running.stop = Box::new(move |grace| -> BoxFuture<'static, _> {
            Box::pin(async move {
                let exit = stop(grace).await;
                drop(registration);
                exit
            })
        });
        Ok(running)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A gateway program's process, registered with the signing service until
/// dropped.
struct Registration {
    clients: Clients,
    pid: u32,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.clients.unregister(self.pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_procmgr::{CommandSpec, Manager, ProcessLogs, RestartPolicy};

    /// A unit running `sleep`, restarted at once, registered as the gateway
    /// program of `edge`.
    fn program_units(clients: &Clients) -> BTreeMap<UnitName, Unit> {
        let mut unit = Unit::new("edge", CommandSpec::new("sleep", ["30"]));
        unit.restart = RestartPolicy::Always;
        unit.restart_delay = Duration::from_millis(10);
        unit.exec = Arc::new(Registering {
            inner: Arc::clone(&unit.exec),
            clients: clients.clone(),
            client: Client {
                gateway: "edge".into(),
                service: "service".into(),
            },
        });
        BTreeMap::from([(UnitName::new("edge"), unit)])
    }

    #[test]
    fn the_status_catches_up_on_dropped_state_changes() {
        let health = WorkerHealth::default().with_min_uptime(Duration::from_millis(50));
        health.expect("index");
        let mut workers = Workers::new(health.clone());
        let up = || health.up()["index"];

        // Its start was dropped: the status says it runs.
        workers.reconcile("index", UnitState::Active, Some(InstanceId(1)));
        std::thread::sleep(Duration::from_millis(60));
        assert!(up(), "a Worker the status says runs stays down");

        // It restarted, and both of its state changes were dropped: on a new
        // instance, its uptime starts over.
        workers.reconcile("index", UnitState::Active, Some(InstanceId(2)));
        assert!(!up(), "a restarted Worker kept its old uptime");
        std::thread::sleep(Duration::from_millis(60));
        workers.reconcile("index", UnitState::Active, Some(InstanceId(2)));
        assert!(up(), "the same instance started over again");

        // Restarting, as the status says, though no state change did.
        workers.reconcile("index", UnitState::Starting, Some(InstanceId(3)));
        assert!(!up());
    }

    async fn pid_of(manager: &Manager) -> Option<u32> {
        manager.status().await.ok()?.units.first()?.pid
    }

    #[tokio::test]
    async fn a_program_is_registered_while_its_process_runs() {
        let dir = tempfile::tempdir().unwrap();
        let clients = Clients::new();
        let manager = Manager::new(program_units(&clients), ProcessLogs::new(dir.path()));
        manager.start("edge").await.unwrap();
        let first = pid_of(&manager).await.unwrap();
        let client = clients.get(first).expect("registered as it is spawned");
        assert_eq!(
            (client.gateway.as_str(), client.service.as_str()),
            ("edge", "service")
        );

        // Killed, and restarted: the new process is registered, and the old
        // one no longer.
        // SAFETY: `kill` has no memory-safety preconditions.
        unsafe { libc::kill(first as i32, libc::SIGKILL) };
        let mut second = None;
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(25)).await;
            second = pid_of(&manager).await.filter(|&pid| pid != first);
            if second.is_some() {
                break;
            }
        }
        let second = second.expect("the program was restarted");
        assert!(
            clients.get(first).is_none(),
            "the exited process stays registered"
        );
        assert!(clients.get(second).is_some());

        // Stopped, it is unregistered.
        manager.shutdown().await.unwrap();
        assert!(
            clients.get(second).is_none(),
            "the stopped process stays registered"
        );
    }
}
