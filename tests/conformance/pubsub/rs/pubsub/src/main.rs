//! `pubsub`, the app's one service: attributes, retries, ordered delivery and
//! publishing from a subscription, beyond the publish and delivery `basics`
//! covers.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;

use encore::pubsub::{Message, OrderedTopic, PublishOptions, Subscription, Topic};
use encore::storage::postgres::{self, Database};

static DB: Database = Database::new("pubsub").migrations("./migrations");

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Event {
    id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Numbered {
    n: i32,
}

/// Its field is `id` in Rust and `order_id` on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Order {
    #[serde(rename = "order_id")]
    id: String,
}

/// Its text and tags are what a message's strings may hold beyond plain
/// ASCII: see [`NOTE_TEXT`] and [`note_tags`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Note {
    id: String,
    text: String,
    tags: BTreeMap<String, String>,
}

/// Non-ASCII letters, a character outside the Basic Multilingual Plane,
/// quotes, a backslash, a newline, a tab and a line separator (U+2028), each
/// of which JSON escapes or a language may.
const NOTE_TEXT: &str = "ünïcödé 中文 🎉 \"quoted\" back\\slash\nnew line\ttab\u{2028}end";

/// Keys that are the names of JavaScript's `Object.prototype` and two of its
/// members.
fn note_tags() -> BTreeMap<String, String> {
    [("__proto__", "p"), ("constructor", "c"), ("toString", "t")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The ordering key every message of `ordered` is published with.
const KEY: &str = "k";

static EVENTS: Topic<Event> = Topic::new("events");

static FLAKY: Topic<Event> = Topic::new("flaky");

static ORDERED: OrderedTopic<Numbered> = OrderedTopic::new("ordered");

static CHAIN: Topic<Event> = Topic::new("chain");

static ORDERS: Topic<Order> = Topic::new("orders");

static NOTES: Topic<Note> = Topic::new("notes");

#[encore::pubsub::register]
static RECORD_EVENTS: Subscription<Event> =
    Subscription::new(&EVENTS, "record-events", record_event);

// The subscriptions that are retried back off for a second, so that the spec's
// retries finish quickly. Encore reads the options from the source, so each is
// written out.

#[encore::pubsub::register]
static FLAKY_HANDLER: Subscription<Event> = Subscription::new(&FLAKY, "flaky-handler", flaky)
    .min_backoff(Duration::from_secs(1))
    .max_backoff(Duration::from_secs(1))
    .max_attempts(5);

#[encore::pubsub::register]
static RECORD_ORDERED: Subscription<Numbered> =
    Subscription::new(&ORDERED, "record-ordered", record_ordered)
        .min_backoff(Duration::from_secs(1))
        .max_backoff(Duration::from_secs(1))
        .max_attempts(5);

#[encore::pubsub::register]
static FORWARD: Subscription<Event> = Subscription::new(&CHAIN, "forward", forward);

#[encore::pubsub::register]
static RECORD_ORDERS: Subscription<Order> =
    Subscription::new(&ORDERS, "record-orders", record_order);

#[encore::pubsub::register]
static RECORD_NOTES: Subscription<Note> = Subscription::new(&NOTES, "record-notes", record_note);

/// What a subscription's handler answers: an error has the message delivered
/// again.
type Handled = std::result::Result<(), encore::Error>;

/// A subscription's failure, saying what went wrong.
fn failed(e: impl std::fmt::Display) -> encore::Error {
    encore::Error::internal(e.to_string())
}

/// Records an event, with its `kind` attribute.
async fn record_event(msg: Message<Event>) -> Handled {
    DB.execute(
        "INSERT INTO events (id, kind) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        &[&msg.data.id, &msg.attributes.get("kind")],
    )
    .await
    .map_err(failed)?;
    Ok(())
}

/// Fails the first two deliveries, and records the attempt of the third.
async fn flaky(msg: Message<Event>) -> Handled {
    if msg.delivery_attempt < 3 {
        return Err(failed(format!("attempt {} fails", msg.delivery_attempt)));
    }
    let attempt = msg.delivery_attempt as i32;
    DB.execute(
        "INSERT INTO flaky (id, attempt) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        &[&msg.data.id, &attempt],
    )
    .await
    .map_err(failed)?;
    Ok(())
}

/// Records `n`, failing the first delivery of 2.
async fn record_ordered(msg: Message<Numbered>) -> Handled {
    if msg.data.n == 2 && msg.delivery_attempt == 1 {
        return Err(failed("the first delivery of 2 fails"));
    }
    DB.execute(
        "INSERT INTO ordered (n) VALUES ($1) ON CONFLICT DO NOTHING",
        &[&msg.data.n],
    )
    .await
    .map_err(failed)?;
    Ok(())
}

/// Publishes the event on to `events`, of the kind `forwarded`.
async fn forward(msg: Message<Event>) -> Handled {
    let event = Event {
        id: format!("{}-forwarded", msg.data.id),
    };
    EVENTS
        .publish_with(&event, PublishOptions::new().attribute("kind", "forwarded"))
        .await?;
    Ok(())
}

/// Records an order by its ID.
async fn record_order(msg: Message<Order>) -> Handled {
    DB.execute(
        "INSERT INTO orders (id) VALUES ($1) ON CONFLICT DO NOTHING",
        &[&msg.data.id],
    )
    .await
    .map_err(failed)?;
    Ok(())
}

/// Records a note as it was delivered.
async fn record_note(msg: Message<Note>) -> Handled {
    let tags = serde_json::to_string(&msg.data.tags).map_err(failed)?;
    DB.execute(
        "INSERT INTO notes (id, text, tags) VALUES ($1, $2, $3::text::jsonb) ON CONFLICT DO NOTHING",
        &[&msg.data.id, &msg.data.text, &tags],
    )
    .await
    .map_err(failed)?;
    Ok(())
}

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

fn internal(e: impl std::fmt::Display) -> Failure {
    error(StatusCode::INTERNAL_SERVER_ERROR, e)
}

fn not_received() -> Failure {
    error(StatusCode::NOT_FOUND, "not received")
}

impl From<postgres::Error> for Failure {
    fn from(e: postgres::Error) -> Self {
        internal(e)
    }
}

impl From<encore::Error> for Failure {
    fn from(e: encore::Error) -> Self {
        internal(e)
    }
}

fn ok(body: serde_json::Value) -> Result {
    Ok(Json(body).into_response())
}

#[derive(Deserialize)]
struct PublishParams {
    kind: Option<String>,
}

/// `POST /events/{id}?kind={kind}` publishes an event, with the attribute
/// `kind` when given.
async fn publish_event(Path(id): Path<String>, Query(params): Query<PublishParams>) -> Result {
    let mut options = PublishOptions::new();
    if let Some(kind) = params.kind {
        options = options.attribute("kind", kind);
    }
    let message_id = EVENTS
        .publish_with(&Event { id: id.clone() }, options)
        .await?;
    ok(json!({ "published": id, "has_message_id": !message_id.is_empty() }))
}

/// `GET /events/{id}` reads an event back once `record-events` recorded it.
async fn get_event(Path(id): Path<String>) -> Result {
    match DB
        .query_opt("SELECT id, kind FROM events WHERE id = $1", &[&id])
        .await?
    {
        Some(row) => ok(json!({
            "id": row.get::<_, String>("id"),
            "kind": row.get::<_, Option<String>>("kind"),
        })),
        None => Err(not_received()),
    }
}

/// `POST /flaky/{id}` publishes to `flaky`.
async fn publish_flaky(Path(id): Path<String>) -> Result {
    FLAKY.publish(&Event { id: id.clone() }).await?;
    ok(json!({ "published": id }))
}

/// `GET /flaky/{id}` reads back the attempt `flaky-handler` recorded.
async fn get_flaky(Path(id): Path<String>) -> Result {
    match DB
        .query_opt("SELECT id, attempt FROM flaky WHERE id = $1", &[&id])
        .await?
    {
        Some(row) => ok(json!({
            "id": row.get::<_, String>("id"),
            "attempt": row.get::<_, i32>("attempt"),
        })),
        None => Err(not_received()),
    }
}

/// `POST /ordered` publishes 1 to 5, in order, with the same ordering key.
async fn publish_ordered() -> Result {
    for n in 1..=5 {
        ORDERED.publish(&Numbered { n }, KEY).await?;
    }
    ok(json!({ "published": 5 }))
}

/// `GET /ordered` reads back the order `record-ordered` recorded, once all
/// five are.
async fn get_ordered() -> Result {
    let rows = DB.query("SELECT n FROM ordered ORDER BY seq", &[]).await?;
    if rows.len() < 5 {
        return Err(not_received());
    }
    let order: Vec<i32> = rows.iter().map(|row| row.get("n")).collect();
    ok(json!({ "order": order }))
}

/// `POST /chain/{id}` publishes to `chain`, which `forward` passes on.
async fn publish_chain(Path(id): Path<String>) -> Result {
    CHAIN.publish(&Event { id: id.clone() }).await?;
    ok(json!({ "published": id }))
}

/// `POST /orders/{id}` publishes to `orders`.
async fn publish_order(Path(id): Path<String>) -> Result {
    ORDERS.publish(&Order { id: id.clone() }).await?;
    ok(json!({ "published": id }))
}

/// `GET /orders/{id}` reads an order back once `record-orders` recorded it.
async fn get_order(Path(id): Path<String>) -> Result {
    match DB
        .query_opt("SELECT id FROM orders WHERE id = $1", &[&id])
        .await?
    {
        Some(row) => ok(json!({ "order_id": row.get::<_, String>("id") })),
        None => Err(not_received()),
    }
}

/// `POST /notes/{id}` publishes a note to `notes`.
async fn publish_note(Path(id): Path<String>) -> Result {
    NOTES
        .publish(&Note {
            id: id.clone(),
            text: NOTE_TEXT.to_string(),
            tags: note_tags(),
        })
        .await?;
    ok(json!({ "published": id }))
}

/// `GET /notes/{id}` reads a note back once `record-notes` recorded it.
async fn get_note(Path(id): Path<String>) -> Result {
    match DB
        .query_opt(
            "SELECT id, text, tags::text AS tags FROM notes WHERE id = $1",
            &[&id],
        )
        .await?
    {
        Some(row) => {
            let tags: BTreeMap<String, String> =
                serde_json::from_str(&row.get::<_, String>("tags")).map_err(internal)?;
            ok(json!({
                "id": row.get::<_, String>("id"),
                "text": row.get::<_, String>("text"),
                "tags": tags,
            }))
        }
        None => Err(not_received()),
    }
}

#[tokio::main]
async fn main() {
    encore::initialize();

    let app = Router::new()
        .route("/events/{id}", post(publish_event).get(get_event))
        .route("/flaky/{id}", post(publish_flaky).get(get_flaky))
        .route("/ordered", post(publish_ordered).get(get_ordered))
        .route("/chain/{id}", post(publish_chain))
        .route("/orders/{id}", post(publish_order).get(get_order))
        .route("/notes/{id}", post(publish_note).get(get_note));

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
