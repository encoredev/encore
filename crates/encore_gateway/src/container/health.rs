//! `/__encore/healthz`: whether this container is ready for traffic, and
//! which deployment it is running.
//!
//! Services have no health route of their own, so the gateway checks each
//! local one the way the supervisor's readiness probe does: by connecting to
//! it. A Worker serves nothing to connect to, so it is checked by what the
//! supervisor reports of its process ([`WorkerHealth`]): up once it has kept
//! running for [`WORKER_MIN_UPTIME`]. A draining gateway reports unavailable,
//! so load balancers stop sending traffic before the container goes away.
//!
//! Where the runtime config asks for it (`Deployment.egress_readiness`), the
//! container is also not ready until it can reach the network outside it
//! ([`EgressCheck`]): on a network whose egress works only some time after an
//! instance starts, a request arriving before then would fail on its first
//! outbound call.
//!
//! Every answer names the app, environment, deployment and revision, which
//! the platform checks a rollout against and the toolbar detects the app and
//! environment from.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use encore_runtimecfg::pb;
use serde_json::{Map, Value};

use super::tables::Tables;

/// How long one service gets to accept a connection.
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// The prefix the platform names rollouts with. Healthz reports the deploy id
/// without it, and the platform adds it back.
const ROLLOUT_PREFIX: &str = "roll_";

/// Which deployment this container is running.
#[derive(Debug)]
pub(super) struct Identity {
    app_slug: String,
    env_name: String,
    app_revision: String,
    deploy_id: String,
}

impl Identity {
    pub(super) fn from_config(cfg: &pb::RuntimeConfig) -> Self {
        let env = cfg.environment.as_ref();
        let deployment = cfg.deployment.as_ref();
        let deploy_id = deployment.map(|d| d.deploy_id.as_str()).unwrap_or_default();
        Identity {
            app_slug: env.map(|e| e.app_slug.clone()).unwrap_or_default(),
            env_name: env.map(|e| e.env_name.clone()).unwrap_or_default(),
            app_revision: deployment.map(|d| d.revision.clone()).unwrap_or_default(),
            deploy_id: deploy_id
                .strip_prefix(ROLLOUT_PREFIX)
                .unwrap_or(deploy_id)
                .to_string(),
        }
    }

    fn details(&self) -> Map<String, Value> {
        [
            ("app_slug", &self.app_slug),
            ("env_name", &self.env_name),
            ("app_revision", &self.app_revision),
            ("deploy_id", &self.deploy_id),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), Value::from(value.as_str())))
        .collect()
    }
}

/// How long a Worker has to keep running before healthz counts it as up. One
/// that exits as it starts is restarted, and would otherwise look up between
/// its restarts: a deploy's startup probe would pass, and the crash loop go
/// unnoticed.
pub const WORKER_MIN_UPTIME: Duration = Duration::from_secs(5);

/// The Workers in the container, as healthz sees them: a handle the
/// supervisor reports their processes' states to. Workers it was not told to
/// [`expect`](Self::expect) are ignored.
#[derive(Clone, Debug)]
pub struct WorkerHealth {
    states: Arc<Mutex<BTreeMap<String, WorkerState>>>,
    min_uptime: Duration,
}

#[derive(Clone, Copy, Debug)]
enum WorkerState {
    /// Not running: not started yet, restarting, or stopped.
    Down,
    /// Running since then.
    Running(Instant),
    /// Exited, and not to be run again: done, as a Worker may be.
    Finished,
}

impl Default for WorkerHealth {
    fn default() -> Self {
        WorkerHealth {
            states: Arc::default(),
            min_uptime: WORKER_MIN_UPTIME,
        }
    }
}

impl WorkerHealth {
    /// Counts a Worker as up once it has run for `min_uptime` rather than
    /// [`WORKER_MIN_UPTIME`].
    pub fn with_min_uptime(mut self, min_uptime: Duration) -> Self {
        self.min_uptime = min_uptime;
        self
    }

    /// Checks the Worker whose process is `id`, down until it runs.
    pub fn expect(&self, id: &str) {
        self.set(id, WorkerState::Down, true);
    }

    /// `id`'s process is running.
    pub fn running(&self, id: &str) {
        let mut states = self.states.lock().unwrap();
        if let Some(state) = states.get_mut(id)
            && !matches!(state, WorkerState::Running(_))
        {
            *state = WorkerState::Running(Instant::now());
        }
    }

    /// `id`'s process is not running: starting, restarting, stopping or
    /// failed.
    pub fn down(&self, id: &str) {
        self.set(id, WorkerState::Down, false);
    }

    /// `id`'s process has exited, and is not to be run again.
    pub fn finished(&self, id: &str) {
        self.set(id, WorkerState::Finished, false);
    }

    fn set(&self, id: &str, to: WorkerState, insert: bool) {
        let mut states = self.states.lock().unwrap();
        match states.get_mut(id) {
            Some(state) => *state = to,
            None if insert => {
                states.insert(id.to_string(), to);
            }
            None => {}
        }
    }

    /// Whether each Worker is up, by its process.
    pub fn up(&self) -> BTreeMap<String, bool> {
        let states = self.states.lock().unwrap();
        states
            .iter()
            .map(|(id, state)| {
                let up = match state {
                    WorkerState::Down => false,
                    WorkerState::Running(since) => since.elapsed() >= self.min_uptime,
                    WorkerState::Finished => true,
                };
                (id.clone(), up)
            })
            .collect()
    }
}

/// How long one attempt to connect to an egress target may take.
const EGRESS_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long to wait between attempts to reach the egress targets.
const EGRESS_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// How often a check still waiting for egress says so, so a slow start explains itself.
const EGRESS_PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// How long to wait for egress when the runtime config sets no limit.
const DEFAULT_EGRESS_GIVE_UP_AFTER: Duration = Duration::from_secs(90);

const EGRESS_PENDING: u8 = 0;
const EGRESS_REACHABLE: u8 = 1;
const EGRESS_GAVE_UP: u8 = 2;

/// Whether the container can reach the network outside it, as checked once
/// as it starts (`Deployment.egress_readiness`): by connecting to one of the
/// configured targets until one accepts, or until the configured time has
/// passed since the container started. Either ends the check for good: it
/// only ever holds back the container's readiness, and an outage of a target
/// later on never makes a running container unhealthy, nor does an
/// unreachable one keep a container from starting.
#[derive(Clone, Debug)]
pub struct EgressCheck {
    targets: Arc<[String]>,
    give_up_after: Duration,
    started: Instant,
    state: Arc<AtomicU8>,
}

impl EgressCheck {
    /// The check `cfg` asks for, timed from now, if any. One with no targets
    /// would never pass, and is none.
    pub(super) fn from_config(cfg: &pb::RuntimeConfig) -> Option<Self> {
        let readiness = cfg.deployment.as_ref()?.egress_readiness.as_ref()?;
        if readiness.targets.is_empty() {
            return None;
        }
        let give_up_after = readiness
            .give_up_after
            .and_then(|d| Duration::try_from(d).ok())
            .unwrap_or(DEFAULT_EGRESS_GIVE_UP_AFTER);
        Some(EgressCheck {
            targets: readiness.targets.clone().into(),
            give_up_after,
            started: Instant::now(),
            state: Arc::new(AtomicU8::new(EGRESS_PENDING)),
        })
    }

    /// Checks until a target is reached or the time is up, and records which.
    pub(super) async fn run(self) {
        self.log(
            EGRESS_PENDING,
            0,
            None,
            "waiting for egress before reporting ready",
        );
        let mut next_progress_log = EGRESS_PROGRESS_LOG_INTERVAL;
        for attempt in 1u32.. {
            let mut dials = tokio::task::JoinSet::new();
            for target in self.targets.iter().cloned() {
                dials.spawn(async move {
                    tokio::time::timeout(
                        EGRESS_ATTEMPT_TIMEOUT,
                        tokio::net::TcpStream::connect(target),
                    )
                    .await
                });
            }
            let mut reached = false;
            let mut last_error = None;
            while let Some(dial) = dials.join_next().await {
                match dial {
                    Ok(Ok(Ok(_))) => {
                        reached = true;
                        break;
                    }
                    Ok(Ok(Err(err))) => last_error = Some(err.to_string()),
                    Ok(Err(_)) => last_error = Some("timed out".to_string()),
                    Err(_) => {}
                }
            }
            let waited = self.started.elapsed();
            if reached {
                self.state.store(EGRESS_REACHABLE, Ordering::Relaxed);
                self.log(EGRESS_REACHABLE, attempt, None, "egress is reachable");
                return;
            }
            if waited >= self.give_up_after {
                self.state.store(EGRESS_GAVE_UP, Ordering::Relaxed);
                self.log(
                    EGRESS_GAVE_UP,
                    attempt,
                    last_error.as_deref(),
                    "could not reach any egress target; reporting ready without egress",
                );
                return;
            }
            if waited >= next_progress_log {
                self.log(
                    EGRESS_PENDING,
                    attempt,
                    last_error.as_deref(),
                    "still waiting for egress: no target is reachable from this container yet, \
                     so it is not reporting ready and takes no requests",
                );
                next_progress_log = waited + EGRESS_PROGRESS_LOG_INTERVAL;
            }
            tokio::time::sleep(EGRESS_RETRY_INTERVAL).await;
        }
    }

    /// Logs where the check stands. Every line carries the same `egress_*`
    /// fields, whatever its message, so that a tool can follow a container's
    /// wait for egress from its logs: `egress_state` is what healthz reports
    /// as `details.egress`, `egress_targets` the targets as configured
    /// (comma-separated), and the rest are numbers, in milliseconds where
    /// they are times. `egress_last_error` is empty when there is none.
    fn log(&self, state: u8, attempts: u32, last_error: Option<&str>, message: &str) {
        let egress_state = state_name(state);
        let egress_targets = self.targets.join(",");
        let egress_waited_ms = self.started.elapsed().as_millis() as u64;
        let egress_give_up_after_ms = self.give_up_after.as_millis() as u64;
        let egress_last_error = last_error.unwrap_or_default();
        macro_rules! emit {
            ($level:ident) => {
                tracing::$level!(
                    egress_state,
                    egress_targets,
                    egress_attempts = attempts,
                    egress_waited_ms,
                    egress_give_up_after_ms,
                    egress_last_error,
                    "{message}"
                )
            };
        }
        if state == EGRESS_GAVE_UP {
            emit!(warn)
        } else {
            emit!(info)
        }
    }

    /// Whether the check holds back the container's readiness still, and how
    /// healthz names where it stands.
    fn status(&self) -> (bool, &'static str) {
        let state = self.state.load(Ordering::Relaxed);
        (state != EGRESS_PENDING, state_name(state))
    }
}

/// How healthz and the logs name an egress check's state.
fn state_name(state: u8) -> &'static str {
    match state {
        EGRESS_REACHABLE => "reachable",
        EGRESS_GAVE_UP => "gave_up",
        _ => "pending",
    }
}

/// The status and JSON body healthz answers with.
pub(super) async fn check(
    identity: &Identity,
    tables: &Tables,
    workers: &WorkerHealth,
    egress: Option<&EgressCheck>,
    draining: bool,
) -> (u16, Vec<u8>) {
    let mut details = identity.details();
    if draining {
        let body = serde_json::json!({
            "code": "unavailable",
            "message": "the container is shutting down",
            "details": details,
        });
        return (503, body.to_string().into_bytes());
    }

    let mut probes = tokio::task::JoinSet::new();
    // A gateway program's own service is the process answering.
    for name in tables
        .local
        .iter()
        .filter(|n| Some(*n) != tables.own.as_ref())
    {
        let authority = tables.services.get(name).map(|t| t.authority());
        let name = name.clone();
        probes.spawn(async move {
            let up = match authority {
                Some(authority) => matches!(
                    tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect(authority))
                        .await,
                    Ok(Ok(_))
                ),
                None => false,
            };
            (name, up)
        });
    }
    let mut services = BTreeMap::new();
    while let Some(probe) = probes.join_next().await {
        if let Ok((name, up)) = probe {
            services.insert(name, up);
        }
    }

    let workers = workers.up();
    let services_up = services.values().all(|up| *up);
    let workers_up = workers.values().all(|up| *up);
    let (egress_up, egress_status) = egress.map_or((true, None), |e| {
        let (up, status) = e.status();
        (up, Some(status))
    });
    let healthy = services_up && workers_up && egress_up;
    details.insert("services".to_string(), serde_json::json!(services));
    if !workers.is_empty() {
        details.insert("workers".to_string(), serde_json::json!(workers));
    }
    if let Some(status) = egress_status {
        details.insert("egress".to_string(), Value::from(status));
    }
    let body = serde_json::json!({
        "code": if healthy { "ok" } else { "unavailable" },
        "message": if !services_up {
            "a service in this container is not accepting connections"
        } else if !workers_up {
            "a Worker in this container has not kept running"
        } else if !egress_up {
            "this container cannot reach the network outside it yet"
        } else {
            "every service in this container is up"
        },
        "details": details,
    });
    (
        if healthy { 200 } else { 503 },
        body.to_string().into_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What healthz answers for a container running only `workers`.
    async fn healthz(workers: &WorkerHealth) -> (u16, Value) {
        let cfg = pb::RuntimeConfig::default();
        let (tables, _) = Tables::build(&cfg);
        let (status, body) =
            check(&Identity::from_config(&cfg), &tables, workers, None, false).await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// A config asking for an egress check of `targets`, giving up after
    /// `give_up_after`.
    fn egress_config(targets: &[String], give_up_after: Duration) -> pb::RuntimeConfig {
        pb::RuntimeConfig {
            deployment: Some(pb::Deployment {
                egress_readiness: Some(pb::EgressReadiness {
                    targets: targets.to_vec(),
                    give_up_after: Some(give_up_after.try_into().unwrap()),
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// What healthz answers for a container with nothing but `egress`.
    async fn healthz_egress(egress: &EgressCheck) -> (u16, Value) {
        let cfg = pb::RuntimeConfig::default();
        let (tables, _) = Tables::build(&cfg);
        let workers = WorkerHealth::default();
        let (status, body) = check(
            &Identity::from_config(&cfg),
            &tables,
            &workers,
            Some(egress),
            false,
        )
        .await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[test]
    fn no_egress_check_unless_configured_with_a_target() {
        assert!(EgressCheck::from_config(&pb::RuntimeConfig::default()).is_none());
        assert!(EgressCheck::from_config(&egress_config(&[], Duration::from_secs(1))).is_none());
    }

    #[tokio::test]
    async fn egress_holds_back_readiness_until_a_target_accepts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reachable = listener.local_addr().unwrap().to_string();
        // A port nothing listens on: refused, so the check moves on to the next.
        let refused = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        let egress = EgressCheck::from_config(&egress_config(
            &[refused, reachable],
            Duration::from_secs(60),
        ))
        .unwrap();

        let (status, body) = healthz_egress(&egress).await;
        assert_eq!(status, 503);
        assert_eq!(body["details"]["egress"], "pending");
        assert_eq!(
            body["message"],
            "this container cannot reach the network outside it yet"
        );

        egress.clone().run().await;
        let (status, body) = healthz_egress(&egress).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["details"]["egress"], "reachable");
        drop(listener);

        // Latched: a target going away later does not make the container
        // unhealthy.
        let (status, _) = healthz_egress(&egress).await;
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn egress_gives_up_and_reports_ready() {
        let refused = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        let egress =
            EgressCheck::from_config(&egress_config(&[refused], Duration::from_millis(10)))
                .unwrap();
        egress.clone().run().await;
        let (status, body) = healthz_egress(&egress).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["details"]["egress"], "gave_up");
    }

    /// Every line about the check carries the `egress_*` fields a tool
    /// following a container's wait for egress reads, with their types.
    #[test]
    fn egress_logs_are_structured() {
        use encore_telemetry::console::testing::Shared;
        use encore_telemetry::console::{ConsoleWriter, Delivery, Encoder};
        use tracing_subscriber::layer::SubscriberExt;

        let refused = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        let out = Shared::default();
        let writer = Arc::new(
            ConsoleWriter::new(Encoder::Json)
                .with_output(out.clone())
                .with_delivery(Delivery::Direct),
        );
        let subscriber = tracing_subscriber::registry()
            .with(encore_telemetry::console::tracing::Layer::new(writer));
        let egress = EgressCheck::from_config(&egress_config(
            std::slice::from_ref(&refused),
            Duration::ZERO,
        ))
        .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(egress.run())
        });

        let lines: Vec<Value> = out
            .lines()
            .into_iter()
            .filter(|l| l.get("egress_state").is_some())
            .collect();
        let [start, gave_up] = lines.try_into().unwrap();
        assert_eq!(start["level"], "info");
        assert_eq!(start["egress_state"], "pending");
        assert_eq!(start["egress_attempts"], 0);
        assert_eq!(start["egress_last_error"], "");

        assert_eq!(gave_up["level"], "warn");
        assert_eq!(gave_up["egress_state"], "gave_up");
        assert_eq!(gave_up["egress_targets"], refused.as_str());
        assert_eq!(gave_up["egress_attempts"], 1);
        assert_eq!(gave_up["egress_give_up_after_ms"], 0);
        assert!(gave_up["egress_waited_ms"].is_u64(), "{gave_up}");
        assert!(
            !gave_up["egress_last_error"].as_str().unwrap().is_empty(),
            "{gave_up}"
        );
    }

    #[tokio::test]
    async fn a_worker_is_up_once_it_has_kept_running() {
        let workers = WorkerHealth::default().with_min_uptime(Duration::from_millis(50));
        workers.expect("orders.mailer");

        // Not started yet.
        let (status, body) = healthz(&workers).await;
        assert_eq!(status, 503);
        assert_eq!(
            body["details"]["workers"],
            serde_json::json!({"orders.mailer": false})
        );
        assert_eq!(
            body["message"],
            "a Worker in this container has not kept running"
        );

        // Just started: not yet.
        workers.running("orders.mailer");
        assert_eq!(healthz(&workers).await.0, 503);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let (status, body) = healthz(&workers).await;
        assert_eq!(status, 200);
        assert_eq!(
            body["details"]["workers"],
            serde_json::json!({"orders.mailer": true})
        );

        // Restarted, as one in a crash loop is: down again until it keeps
        // running anew.
        workers.down("orders.mailer");
        workers.running("orders.mailer");
        assert_eq!(healthz(&workers).await.0, 503);

        // A Worker that is done is not missed.
        workers.finished("orders.mailer");
        assert_eq!(healthz(&workers).await.0, 200);
    }

    #[tokio::test]
    async fn only_the_expected_workers_are_checked() {
        let workers = WorkerHealth::default();
        workers.down("ghost");
        let (status, body) = healthz(&workers).await;
        assert_eq!(status, 200);
        assert!(body["details"].get("workers").is_none(), "{body}");
    }
}
