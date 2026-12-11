use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::Request;
use axum::response::{IntoResponse, Json};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct Handler {
    pub app_revision: String,
    pub deploy_id: String,
    pub app_slug: String,
    pub env_name: String,
    pub shutting_down: Arc<AtomicBool>,
    /// The check of the container's egress, if the runtime config asks for one.
    pub egress: Option<EgressCheck>,
}

impl Handler {
    pub fn health_check(self) -> (axum::http::StatusCode, Json<Response>) {
        let egress = self.egress.as_ref().map(EgressCheck::status);
        let details = Details {
            app_slug: self.app_slug,
            env_name: self.env_name,
            app_revision: self.app_revision,
            encore_compiler: "".into(),
            deploy_id: self.deploy_id,
            checks: egress
                .map(|(passed, status)| CheckResult {
                    name: "egress".into(),
                    passed,
                    error: (!passed).then(|| status.to_string()),
                })
                .into_iter()
                .collect(),
            enabled_experiments: vec![],
        };

        if self.shutting_down.load(Ordering::Relaxed) {
            log::trace!(code = "shutting_down"; "handling incoming health check request during shutdown");
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                Json(Response {
                    code: "shutting_down".into(),
                    message: "Service is shutting down".into(),
                    details,
                }),
            );
        }

        if let Some((false, _)) = egress {
            log::trace!(code = "egress_not_ready"; "handling incoming health check request before egress is reachable");
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                Json(Response {
                    code: "egress_not_ready".into(),
                    message: "The container cannot reach the network outside it yet".into(),
                    details,
                }),
            );
        }

        log::trace!(code = "ok"; "handling incoming health check request");
        (
            axum::http::StatusCode::OK,
            Json(Response {
                code: "ok".into(),
                message: "Your Encore app is up and running!".into(),
                details,
            }),
        )
    }
}

impl axum::handler::Handler<(), ()> for Handler {
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = axum::response::Response<axum::body::Body>> + Send>,
    >;

    fn call(self, _req: Request, _state: ()) -> Self::Future {
        let resp = self.health_check();
        Box::pin(async move { resp.into_response() })
    }
}

#[derive(Serialize, Deserialize)]
pub struct Response {
    pub code: String,
    pub message: String,
    pub details: Details,
}

#[derive(Serialize, Deserialize)]
pub struct Details {
    pub app_slug: String,
    pub env_name: String,
    pub app_revision: String,
    pub encore_compiler: String,
    pub deploy_id: String,
    pub checks: Vec<CheckResult>,
    pub enabled_experiments: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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

/// Whether the container can reach the network outside it, as checked once as
/// it starts (`Deployment.egress_readiness`): by connecting to one of the
/// configured targets until one accepts, or until the configured time has
/// passed since the runtime started. Either ends the check for good: it only
/// ever holds back the container's readiness, so an outage of a target later
/// on never makes a running container unhealthy, nor does an unreachable one
/// keep a container from starting.
#[derive(Debug, Clone)]
pub struct EgressCheck {
    targets: Arc<[String]>,
    give_up_after: Duration,
    started: Instant,
    state: Arc<AtomicU8>,
}

impl EgressCheck {
    /// The check `cfg` asks for, timed from now, if any. One with no targets
    /// would never pass, and is none.
    pub fn from_config(cfg: Option<&crate::encore::runtime::v1::EgressReadiness>) -> Option<Self> {
        let cfg = cfg?;
        if cfg.targets.is_empty() {
            return None;
        }
        let give_up_after = cfg
            .give_up_after
            .clone()
            .and_then(|d| Duration::try_from(d).ok())
            .unwrap_or(DEFAULT_EGRESS_GIVE_UP_AFTER);
        Some(EgressCheck {
            targets: cfg.targets.clone().into(),
            give_up_after,
            started: Instant::now(),
            state: Arc::new(AtomicU8::new(EGRESS_PENDING)),
        })
    }

    /// Checks until a target is reached or the time is up, and records which.
    pub async fn run(self) {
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
        let level = if state == EGRESS_GAVE_UP {
            log::Level::Warn
        } else {
            log::Level::Info
        };
        log::log!(
            level,
            egress_state = egress_state,
            egress_targets = egress_targets.as_str(),
            egress_attempts = attempts,
            egress_waited_ms = egress_waited_ms,
            egress_give_up_after_ms = egress_give_up_after_ms,
            egress_last_error = egress_last_error;
            "{message}"
        );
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encore::runtime::v1::EgressReadiness;

    fn handler(egress: Option<EgressCheck>) -> Handler {
        Handler {
            app_revision: String::new(),
            deploy_id: String::new(),
            app_slug: String::new(),
            env_name: String::new(),
            shutting_down: Arc::new(AtomicBool::new(false)),
            egress,
        }
    }

    fn refused() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    }

    fn check(targets: Vec<String>, give_up_after: Duration) -> Option<EgressCheck> {
        EgressCheck::from_config(Some(&EgressReadiness {
            targets,
            give_up_after: Some(give_up_after.try_into().unwrap()),
        }))
    }

    #[test]
    fn no_egress_check_unless_configured_with_a_target() {
        assert!(EgressCheck::from_config(None).is_none());
        assert!(check(vec![], Duration::from_secs(1)).is_none());
        assert_eq!(handler(None).health_check().0, axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn egress_holds_back_readiness_until_a_target_accepts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reachable = listener.local_addr().unwrap().to_string();
        let egress = check(vec![refused(), reachable], Duration::from_secs(60)).unwrap();

        let (status, Json(resp)) = handler(Some(egress.clone())).health_check();
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.code, "egress_not_ready");
        assert!(!resp.details.checks[0].passed);

        egress.clone().run().await;
        drop(listener);
        // Latched: the target going away later changes nothing.
        let (status, Json(resp)) = handler(Some(egress)).health_check();
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(resp.details.checks[0].name, "egress");
        assert!(resp.details.checks[0].passed);
    }

    #[tokio::test]
    async fn egress_gives_up_and_reports_ready() {
        let egress = check(vec![refused()], Duration::from_millis(10)).unwrap();
        egress.clone().run().await;
        let (status, Json(resp)) = handler(Some(egress)).health_check();
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(resp.details.checks[0].passed);
    }
}
