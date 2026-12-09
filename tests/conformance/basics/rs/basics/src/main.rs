//! `basics`, the app's exposed service: a database, a bucket, a topic and its
//! subscription, a cache, and a call to `greeter`. The topic is declared in
//! [`topics`], and subscribed to and published to here.

mod topics;

use axum::body::Bytes;
use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;

use encore::clients;
use encore::objects::Bucket;
use encore::pubsub::{Message, Subscription};
use encore::storage::postgres::Database;
use encore::storage::redis;

use topics::Event;

static DB: Database = Database::new("basics").migrations("./migrations");

static FILES: Bucket = Bucket::new("files");

static CACHE: redis::Database = redis::Database::new("cache");

static GREETER: clients::ServiceClient = clients::ServiceClient::new("greeter");

#[encore::pubsub::register]
static RECORD_EVENTS: Subscription<Event> =
    Subscription::new(&topics::EVENTS, "record-events", record_event);

/// Records that an event was received.
async fn record_event(msg: Message<Event>) -> Result<(), encore::Error> {
    DB.execute(
        "INSERT INTO events (id) VALUES ($1) ON CONFLICT DO NOTHING",
        &[&msg.data.id],
    )
    .await
    .map_err(|e| encore::Error::internal(e.to_string()))?;
    Ok(())
}

/// A JSON response of `status`, saying what went wrong.
fn error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": message.to_string() }))).into_response()
}

fn internal(e: impl std::fmt::Display) -> Response {
    error(StatusCode::INTERNAL_SERVER_ERROR, e)
}

/// `POST /users/{name}` adds a user.
async fn add_user(Path(name): Path<String>) -> Response {
    match DB
        .execute("INSERT INTO users (name) VALUES ($1)", &[&name])
        .await
    {
        Ok(_) => Json(json!({ "added": name })).into_response(),
        Err(e) => internal(e),
    }
}

/// `GET /users/{name}` reads a user back.
async fn get_user(Path(name): Path<String>) -> Response {
    match DB
        .query_opt("SELECT name FROM users WHERE name = $1", &[&name])
        .await
    {
        Ok(Some(row)) => Json(json!({ "name": row.get::<_, String>("name") })).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "user not found"),
        Err(e) => internal(e),
    }
}

/// `PUT /files/{name}` stores the body as an object.
async fn put_file(Path(name): Path<String>, body: Bytes) -> Response {
    match FILES.upload(&name, body.to_vec()).await {
        Ok(attrs) => Json(json!({ "name": name, "size": attrs.size })).into_response(),
        Err(e) => internal(e),
    }
}

/// `GET /files/{name}` returns the object's contents.
async fn get_file(Path(name): Path<String>) -> Response {
    let download = match FILES.download(&name).await {
        Ok(download) => download,
        Err(e) => return internal(e),
    };
    match download.bytes().await {
        Ok(data) => data.into_response(),
        Err(e) => internal(e),
    }
}

/// `POST /events/{id}` publishes an event.
async fn publish_event(Path(id): Path<String>) -> Response {
    match topics::EVENTS.publish(&Event { id: id.clone() }).await {
        Ok(_) => Json(json!({ "published": id })).into_response(),
        Err(e) => internal(e),
    }
}

/// `GET /events/{id}` says whether the subscription recorded an event.
async fn get_event(Path(id): Path<String>) -> Response {
    match DB
        .query_opt("SELECT id FROM events WHERE id = $1", &[&id])
        .await
    {
        Ok(Some(_)) => Json(json!({ "received": id })).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "event not received"),
        Err(e) => internal(e),
    }
}

/// `POST /counter` increments the counter.
async fn increment() -> Response {
    match CACHE.string().incr("counter", 1).await {
        Ok(count) => Json(json!({ "count": count })).into_response(),
        Err(e) => internal(e),
    }
}

/// `GET /greetings/{name}` answers what `greeter` does.
async fn greeting(Path(name): Path<String>) -> Response {
    let res = match GREETER.get(&format!("/greet/{name}")).send().await {
        Ok(res) => res,
        Err(e) => return internal(e),
    };
    let status = res.status();
    match res.bytes().await {
        Ok(body) => (status, [(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(e) => internal(e),
    }
}

/// `POST /slow/{id}` holds its request until the service is asked to stop:
/// it records in the cache that it began, then answers once the shutdown has
/// begun, or after ten minutes, saying which.
async fn slow(Path(id): Path<String>) -> Response {
    if let Err(e) = CACHE.string().set(format!("slow:{id}"), "started").await {
        return internal(e);
    }
    let stopping = tokio::time::timeout(
        std::time::Duration::from_secs(10 * 60),
        encore::shutdown::signal(),
    )
    .await
    .is_ok();
    Json(json!({ "slow": id, "stopping": stopping })).into_response()
}

/// `GET /slow/{id}` says whether `slow` began the request.
async fn slow_started(Path(id): Path<String>) -> Response {
    let started: Result<Option<String>, _> = CACHE.string().get(format!("slow:{id}")).await;
    match started {
        Ok(Some(_)) => Json(json!({ "started": true })).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "not started"),
        Err(e) => internal(e),
    }
}

#[tokio::main]
async fn main() {
    encore::initialize();

    let app = Router::new()
        .route("/users/{name}", post(add_user).get(get_user))
        .route("/files/{name}", get(get_file).put(put_file))
        .route("/events/{id}", post(publish_event).get(get_event))
        .route("/counter", post(increment))
        .route("/greetings/{name}", get(greeting))
        .route("/slow/{id}", post(slow).get(slow_started));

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
