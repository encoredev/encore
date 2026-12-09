//! `jobs`, the app's one service: cron jobs, whose endpoints are what Encore
//! requests when each is due, and the runs one of them records.

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;

use encore::cron::{IDEMPOTENCY_KEY_HEADER, Job, Schedule, TRIGGER_HEADER};
use encore::storage::postgres::{self, Database};

static DB: Database = Database::new("jobs").migrations("./migrations");

// Encore reads each job's name, path, schedule and title from the source, so
// each is written out; the routes are declared from the jobs' paths.

/// Records each run, by its id, with what triggered it.
static RECORD_RUN: Job =
    Job::new("record-run", "/jobs/record", Schedule::Every("1h")).title("Record a run");

/// Does nothing: it is declared for its schedule.
static NIGHTLY: Job =
    Job::new("nightly", "/jobs/nightly", Schedule::Cron("0 3 * * *")).title("Nightly");

/// Fails each run.
static FAILING: Job =
    Job::new("failing", "/jobs/fail", Schedule::Every("1h")).title("Always fails");

/// A response that went wrong, as JSON saying what. Boxed, as a `Response`
/// is too large an error to pass back by value.
struct Failure(Box<Response>);

type Result<T = Response> = std::result::Result<T, Failure>;

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        *self.0
    }
}

fn error(status: StatusCode, message: impl std::fmt::Display) -> Failure {
    Failure(Box::new(
        (status, Json(json!({ "error": message.to_string() }))).into_response(),
    ))
}

impl From<postgres::Error> for Failure {
    fn from(e: postgres::Error) -> Self {
        error(StatusCode::INTERNAL_SERVER_ERROR, e)
    }
}

fn ok(body: serde_json::Value) -> Result {
    Ok(Json(body).into_response())
}

/// The value of the header `name`, which Encore sends with every run.
fn header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, format!("no {name} header")))
}

/// `record-run`: records the run's id and why it ran, once however often
/// Encore sends it.
async fn record_run(headers: HeaderMap) -> Result {
    let execution = header(&headers, IDEMPOTENCY_KEY_HEADER)?;
    let trigger = header(&headers, TRIGGER_HEADER)?;
    DB.execute(
        "INSERT INTO runs (execution, trigger) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        &[&execution, &trigger],
    )
    .await?;
    ok(json!({}))
}

/// `nightly`: does nothing, but on its own schedule.
async fn nightly() -> Result {
    ok(json!({}))
}

/// `failing`: fails every run.
async fn fail() -> Result {
    Err(error(StatusCode::INTERNAL_SERVER_ERROR, "failed"))
}

/// `GET /runs` answers every run `record-run` recorded.
async fn runs() -> Result {
    let rows = DB
        .query(
            "SELECT execution, trigger FROM runs ORDER BY execution",
            &[],
        )
        .await?;
    let runs: Vec<_> = rows
        .iter()
        .map(|row| {
            json!({
                "execution": row.get::<_, String>("execution"),
                "trigger": row.get::<_, String>("trigger"),
            })
        })
        .collect();
    ok(json!({ "runs": runs }))
}

#[tokio::main]
async fn main() {
    encore::initialize();

    let app = Router::new()
        .route(RECORD_RUN.path(), post(record_run))
        .route(NIGHTLY.path(), post(nightly))
        .route(FAILING.path(), post(fail))
        .route("/runs", get(runs));

    let addr = std::env::var("ENCORE_LISTEN_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("bind listener");
    axum::serve(listener, app)
        .with_graceful_shutdown(encore::shutdown::signal())
        .await
        .expect("serve");
    std::process::exit(encore::shutdown::drained().await.code());
}
