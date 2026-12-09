//! The axum service in the multi-language Encore app.

use axum::Router;
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use encore::log;
use encore::metrics::{CounterGroup, Labels};
use encore::opentelemetry::trace::{FutureExt, Status, TraceContextExt, Tracer as _};
use encore::opentelemetry::{Context, KeyValue};
use encore::storage::postgres::Database;
use encore::telemetry;

// `DB` is this service's database. Encore's static analysis discovers the
// declaration, provisions the database, and applies the migrations in
// ./migrations before the service starts. Each service in this app owns a
// distinctly-named database so the four run side by side without colliding.
static DB: Database = Database::new("rust_db").migrations("./migrations");

/// A greeting served.
#[derive(Labels)]
struct Greeting {
    /// Whether it was read from the database, rather than the default.
    seeded: bool,
}

/// Greetings served, by whether they were seeded.
static GREETINGS: CounterGroup<Greeting> = CounterGroup::new("greetings").unit("{greeting}");

/// A greeting served by any service.
#[derive(Labels)]
struct Served {
    /// "database" or "default".
    source: &'static str,
}

/// The shared metric the TypeScript service declares, bound by name: its
/// unit is the declaration's.
static SERVED: CounterGroup<Served> = CounterGroup::named("greetings.served");

/// `GET /` returns the greeting seeded into this service's database.
async fn greeting() -> String {
    let span = telemetry::tracer("multi-service-rust").start("load greeting");
    let cx = Context::current().with_span(span);
    let greeting = latest_greeting().with_context(cx.clone()).await;
    cx.span().end();
    log::info!("greeting loaded");
    GREETINGS
        .with(&Greeting {
            seeded: greeting.is_some(),
        })
        .increment();
    let source = if greeting.is_some() {
        "database"
    } else {
        "default"
    };
    SERVED.with(&Served { source }).increment();
    let msg = greeting.unwrap_or_else(|| "Hello from the Rust service!".to_string());
    format!("{msg}\n")
}

/// The most recently inserted greeting, if any.
async fn latest_greeting() -> Option<String> {
    let row = DB
        .query_opt(
            "SELECT message FROM greetings ORDER BY id DESC LIMIT 1",
            &[],
        )
        .await
        .ok()??;
    row.try_get("message").ok()
}

/// `GET /whoami` reports which service answered, without touching infrastructure
/// — a liveness probe that works as soon as the process is up.
async fn whoami() -> String {
    let svc = std::env::var("ENCORE_SERVICE").unwrap_or_else(|_| "rust".to_string());
    format!("service={svc} lang=rust\n")
}

#[tokio::main]
async fn main() {
    // Fail fast if the runtime isn't configured. The app installs its own
    // telemetry below: Encore starts without any.
    encore::builder()
        .without_logging()
        .without_tracing()
        .start()
        .expect("start Encore");

    log::set_logger(telemetry::log::logger()).expect("install Encore logger");
    // Let Encore filter application and runtime records.
    log::set_max_level(log::LevelFilter::Trace);

    let app = Router::new()
        .route("/", get(greeting))
        .route("/whoami", get(whoami))
        .layer(middleware::from_fn(trace_request));

    let addr = listen_addr();
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("bind listener");
    println!("rust service listening on {addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(encore::shutdown::signal())
        .await
        .expect("serve");
    std::process::exit(encore::shutdown::drained().await.code());
}

async fn trace_request(request: Request, next: Next) -> Response {
    let cx = telemetry::http::start_span(&request);
    let response = next.run(request).with_context(cx.clone()).await;
    let span = cx.span();
    let status = response.status();
    span.set_attribute(KeyValue::new(
        "http.response.status_code",
        i64::from(status.as_u16()),
    ));
    if status.is_server_error() {
        span.set_status(Status::error(""));
        span.set_attribute(KeyValue::new("error.type", status.as_str().to_owned()));
    }
    span.end();
    response
}

/// Encore's local run sets `ENCORE_LISTEN_ADDR` to the `host:port` to bind;
/// standalone it falls back to `PORT` (or 8080).
fn listen_addr() -> String {
    if let Ok(addr) = std::env::var("ENCORE_LISTEN_ADDR") {
        return addr;
    }
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_string());
    format!("0.0.0.0:{port}")
}
