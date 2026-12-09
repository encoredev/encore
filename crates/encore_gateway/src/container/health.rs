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
//! Every answer names the app, environment, deployment and revision, which
//! the platform checks a rollout against and the toolbar detects the app and
//! environment from.

use std::collections::BTreeMap;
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

/// The status and JSON body healthz answers with.
pub(super) async fn check(
    identity: &Identity,
    tables: &Tables,
    workers: &WorkerHealth,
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
    let healthy = services_up && workers_up;
    details.insert("services".to_string(), serde_json::json!(services));
    if !workers.is_empty() {
        details.insert("workers".to_string(), serde_json::json!(workers));
    }
    let body = serde_json::json!({
        "code": if healthy { "ok" } else { "unavailable" },
        "message": if !services_up {
            "a service in this container is not accepting connections"
        } else if !workers_up {
            "a Worker in this container has not kept running"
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
        let (status, body) = check(&Identity::from_config(&cfg), &tables, workers, false).await;
        (status, serde_json::from_slice(&body).unwrap())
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
