//! `greeter`, the app's internal service: not exposed on the gateway, it is
//! called only by `basics`, and greets with a secret of its own.

use axum::extract::Path;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use encore::secrets::Secret;

// Belongs to this service: `encore secret set greeter.Greeting` sets it.
static GREETING: Secret = Secret::new("Greeting");

/// `GET /greet/{name}` greets `name`.
async fn greet(Path(name): Path<String>) -> Json<Value> {
    Json(json!({ "greeting": format!("{}, {name}!", *GREETING.value()) }))
}

#[tokio::main]
async fn main() {
    encore::initialize();

    let app = Router::new().route("/greet/{name}", get(greet));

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
