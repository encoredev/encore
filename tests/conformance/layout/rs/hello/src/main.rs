//! `hello`, the app's one service: it greets by name, in the words of the
//! app's shared crate.

use axum::extract::Path;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

/// `GET /hello/{name}` greets `name`.
async fn hello(Path(name): Path<String>) -> Json<Value> {
    Json(json!({ "message": words::greet(&name) }))
}

#[tokio::main]
async fn main() {
    encore::initialize();

    let app = Router::new().route("/hello/{name}", get(hello));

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
