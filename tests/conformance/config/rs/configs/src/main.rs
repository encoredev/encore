//! `configs`, the app's one service: a config of its own, `settings`, layered
//! from its files for the environment, and a shared one, `flags`.

use std::sync::Mutex;

use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use encore::config::{Config, ConfigType, Duration};
use encore::secrets::Secret;

/// The service's own config, in `settings.config.toml` and the files over it
/// beside `encore.service.json`.
#[derive(Deserialize, ConfigType)]
struct Settings {
    greeting: String,
    #[config(min = 1, max = 500)]
    max_items: u32,
    tags: Vec<String>,
    timeout: Duration,
    feature: Feature,
    /// No file sets it.
    motto: Option<String>,
    #[config(secret = "ApiKey")]
    api_key: Secret,
}

#[derive(Deserialize, ConfigType)]
struct Feature {
    enabled: bool,
    level: i64,
}

/// The app's config, in `flags.config.toml` beside `encore.app.json`.
#[derive(Deserialize, ConfigType)]
struct Flags {
    new_checkout: bool,
}

/// The service's own config, layered from its files for the environment.
static SETTINGS: Config<Settings> = Config::new("settings");

/// The app's flags, shared: one value for the whole app.
static FLAGS: Config<Flags> = Config::new("flags").shared();

// Belongs to this service: `encore secret set configs.ApiKey` sets it.
// `settings`' secret field reads it by name, so nothing reads the `static`
// itself, but Encore needs it declared.
#[expect(dead_code, reason = "read through `settings`' secret field")]
static API_KEY: Secret = Secret::new("ApiKey");

/// The greeting of the last value `settings`' change listener was called
/// with: `None` until it is.
static CHANGED: Mutex<Option<String>> = Mutex::new(None);

/// `GET /settings` answers `settings`' value now.
async fn settings() -> Json<Value> {
    let settings = SETTINGS.get();
    Json(json!({
        "greeting": settings.greeting,
        "max_items": settings.max_items,
        "tags": settings.tags,
        "timeout_seconds": settings.timeout.as_secs(),
        "feature": {
            "enabled": settings.feature.enabled,
            "level": settings.feature.level,
        },
        "motto": settings.motto,
        "api_key": *settings.api_key.value(),
    }))
}

/// `GET /flags` answers `flags`' value now.
async fn flags() -> Json<Value> {
    Json(json!({ "new_checkout": FLAGS.get().new_checkout }))
}

/// `GET /settings/changed` answers the greeting the change listener was last
/// called with.
async fn changed() -> Json<Value> {
    let greeting = CHANGED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Json(json!({ "greeting": greeting }))
}

#[tokio::main]
async fn main() {
    encore::initialize();

    SETTINGS.on_change(|settings| {
        *CHANGED.lock().unwrap_or_else(|e| e.into_inner()) = Some(settings.greeting.clone());
    });

    let app = Router::new()
        .route("/settings", get(settings))
        .route("/flags", get(flags))
        .route("/settings/changed", get(changed));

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
