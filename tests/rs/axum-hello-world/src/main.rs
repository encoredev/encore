//! An Encore Rust service built on axum with SQL, Redis, Pub/Sub, and object storage.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, Request};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use encore::cron;
use encore::log;
use encore::metrics::{Counter, CounterGroup, Histogram, Labels};
use encore::objects::Bucket;
use encore::opentelemetry::trace::{FutureExt, Status, TraceContextExt, Tracer as _};
use encore::opentelemetry::{Context, KeyValue};
use encore::pubsub::{Message, OrderedTopic, Subscription, Topic};
use encore::secrets::Secret;
use encore::storage::postgres::Database;
use encore::storage::redis;
use encore::telemetry;
use serde::{Deserialize, Serialize};

// `db` is the hello-world database. Encore's static analysis discovers this
// declaration, provisions the database, and applies the migrations in
// ./migrations before the service starts.
static DB: Database = Database::new("helloworld").migrations("./migrations");

// `uploads` is the object-storage bucket. Encore's static analysis discovers
// this package-level declaration, provisions the bucket (locally, via the GCS
// emulator), and wires its endpoint into the service's runtime config.
static UPLOADS: Bucket = Bucket::new("uploads");

// Secrets, one of each scope. Locally their values come from the app's
// user secrets, in `secrets.user.toml`; a test gives them its own.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Used by the app integration tests.")
)]
static GREETING: Secret = Secret::new("Greeting").shared();
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Used by the app integration tests.")
)]
static SIGNING_KEY: Secret = Secret::new("SigningKey");
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Used by the app integration tests.")
)]
static LICENSE: Secret = Secret::new("License").global();

// Redis databases: a cache of counters, and a persistent one that is never
// evicted from. Each test gets its own, empty.
static VISITS: redis::Database = redis::Database::new("visits");
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Used by the app integration tests.")
)]
static LEDGER: redis::Database = redis::Database::new("ledger").persistent();

/// Forgets the front page's visits, so its count is of the day.
static RESET_VISITS: cron::Job = cron::Job::new(
    "reset-visits",
    "/internal/reset-visits",
    cron::Schedule::Cron("0 0 * * *"),
)
.title("Reset the visit count");

// Moves an amount between two accounts, unless the first cannot cover it.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Used by the app integration tests.")
)]
static TRANSFER: redis::Script = redis::Script::new(
    r#"
    local balance = tonumber(redis.call("get", KEYS[1]) or "0")
    local amount = tonumber(ARGV[1])
    if balance < amount then
        return 0
    end
    redis.call("decrby", KEYS[1], amount)
    redis.call("incrby", KEYS[2], amount)
    return 1
    "#,
);

/// Published when a user is added.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct UserAdded {
    name: String,
}

static USER_ADDED: Topic<UserAdded> = Topic::new("user-added");

// The same events, in order per user, for whoever keeps an audit trail.
static AUDIT: OrderedTopic<UserAdded> = OrderedTopic::new("audit");

// Started with the app; under `encore test` nothing is, and a test delivers
// what it published to it with `encore::testing::deliver`.
#[encore::pubsub::register]
static GREET: Subscription<UserAdded> = Subscription::new(&USER_ADDED, "greet", greet);

/// Records that a new user was greeted.
async fn greet(msg: Message<UserAdded>) -> Result<(), encore::Error> {
    let greeting = format!("greeted {}", msg.data.name);
    DB.execute("INSERT INTO users (name) VALUES ($1)", &[&greeting])
        .await
        .map_err(|e| encore::Error::internal(e.to_string()))?;
    Ok(())
}

/// Tells subscribers a user was added.
async fn announce(name: &str) -> Result<(), encore::Error> {
    let event = UserAdded {
        name: name.to_string(),
    };
    USER_ADDED.publish(&event).await?;
    AUDIT.publish(&event, name).await?;
    Ok(())
}

/// Greets the most recently added user — or the world if there are none.
async fn hello() -> String {
    let span = telemetry::tracer("axum-hello-world").start("load greeting");
    let cx = Context::current().with_span(span);
    let name = latest_user().with_context(cx.clone()).await;
    cx.span().end();
    let name = name.unwrap_or_else(|| "World".to_string());
    format!("Hello, {name}!\n")
}

/// `GET /visits/{page}` counts a visit to a page, and says how many there
/// have been.
async fn visit(Path(page): Path<String>) -> impl IntoResponse {
    match VISITS.string().incr(format!("page:{page}"), 1).await {
        Ok(visits) => (StatusCode::OK, format!("{visits}\n")),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// What [`RESET_VISITS`] requests, each midnight.
async fn reset_visits() -> impl IntoResponse {
    match VISITS.generic().del("page:front").await {
        Ok(_) => (StatusCode::OK, "reset\n".to_string()),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Moves `amount` from one account to another, in one step on the server.
/// `false` if the first account cannot cover it.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Used by the app integration tests.")
)]
async fn transfer(from: &str, to: &str, amount: i64) -> Result<bool, encore::Error> {
    LEDGER
        .script(&TRANSFER)
        .key(format!("account:{from}"))
        .key(format!("account:{to}"))
        .arg(amount)
        .invoke()
        .await
}

/// Users added.
static USERS_ADDED: Counter = Counter::new("users_added").unit("{user}");

/// How an attempt to add a user went.
#[derive(Labels)]
struct Attempt {
    ok: bool,
}

/// Attempts to add a user, by how they went. Shared: another service could
/// record to it too, and this one is recorded as doing so.
static ADD_ATTEMPTS: CounterGroup<Attempt> = CounterGroup::new("add_user_attempts").shared();

/// How long adding a user takes. Global: anything may record to it.
static ADD_DURATION: Histogram = Histogram::new("add_user_duration")
    .global()
    .unit("s")
    .buckets(&[0.001, 0.01, 0.1, 1.0]);

/// `POST /users/{name}` inserts a user.
async fn add_user(Path(name): Path<String>) -> impl IntoResponse {
    log::info!(user = name.as_str(); "adding user");
    let started = std::time::Instant::now();
    let inserted = DB
        .execute("INSERT INTO users (name) VALUES ($1)", &[&name])
        .await;
    ADD_DURATION.record(started.elapsed().as_secs_f64());
    ADD_ATTEMPTS
        .with(&Attempt {
            ok: inserted.is_ok(),
        })
        .increment();
    match inserted {
        Ok(_) => {
            USERS_ADDED.increment();
            // Best effort: the user is added whether or not anyone hears of it.
            if let Err(e) = announce(&name).await {
                eprintln!("could not announce {name}: {e}");
            }
            (StatusCode::CREATED, format!("added {name}\n"))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("insert failed: {e}\n"),
        ),
    }
}

/// The name of the most recently inserted user, if any.
async fn latest_user() -> Option<String> {
    let row = DB
        .query_opt("SELECT name FROM users ORDER BY id DESC LIMIT 1", &[])
        .await
        .ok()??;
    row.try_get("name").ok()
}

/// `PUT /files/{name}` stores the request body as an object.
async fn upload(Path(name): Path<String>, body: Bytes) -> impl IntoResponse {
    match UPLOADS.upload(&name, body.to_vec()).await {
        Ok(attrs) => (
            StatusCode::CREATED,
            format!("stored {name} ({} bytes)\n", attrs.size),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("upload failed: {e}\n"),
        ),
    }
}

/// Query params for [`download`]: `?offset=N` (with an optional `&length=N`)
/// reads only that byte range instead of the whole object.
#[derive(serde::Deserialize, Default)]
struct DownloadParams {
    offset: Option<u64>,
    length: Option<u64>,
}

/// `GET /files/{name}` returns the object's contents.
async fn download(
    Path(name): Path<String>,
    Query(params): Query<DownloadParams>,
) -> impl IntoResponse {
    let mut request = UPLOADS.download(&name);
    if let Some(offset) = params.offset {
        request = match params.length {
            Some(length) => request.range(offset..offset.saturating_add(length)),
            None => request.range(offset..),
        };
    }

    // The provider answers before the contents arrive, so a missing object
    // is known at the first await.
    let data = match request.await {
        Ok(download) => download.bytes().await,
        Err(e) => Err(e),
    };
    match data {
        Ok(data) => (StatusCode::OK, data),
        Err(e) => (
            StatusCode::NOT_FOUND,
            format!("not found: {e}\n").into_bytes(),
        ),
    }
}

/// `DELETE /files/{name}` removes the object.
async fn remove(Path(name): Path<String>) -> impl IntoResponse {
    match UPLOADS.remove(&name).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(_) => StatusCode::NOT_FOUND,
    }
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
        .route("/", get(hello))
        .route("/visits/{page}", get(visit))
        .route(RESET_VISITS.path(), post(reset_visits))
        .route("/users/{name}", post(add_user))
        .route("/files/{name}", put(upload).get(download).delete(remove))
        .layer(middleware::from_fn(trace_request));

    let addr = listen_addr();
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("bind listener");
    println!("axum-hello-world listening on {addr}");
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

/// Run with `encore test`: every test gets a database of its own, cloned from
/// the migrated template, so none sees another's rows however they are run.
#[cfg(test)]
mod tests {
    use super::*;

    async fn add(name: &str) {
        DB.execute("INSERT INTO users (name) VALUES ($1)", &[&name])
            .await
            .unwrap();
    }

    async fn count() -> i64 {
        let row = DB
            .query_one("SELECT count(*) FROM users", &[])
            .await
            .unwrap();
        row.get(0)
    }

    /// The names of the objects in the uploads bucket, in order.
    async fn files() -> Vec<String> {
        let mut entries = UPLOADS.list().await.unwrap();
        let mut names = Vec::new();
        while let Some(entry) = entries.next().await {
            names.push(entry.unwrap().name);
        }
        names.sort();
        names
    }

    async fn put(name: &str, contents: &str) {
        UPLOADS
            .upload(name, contents.as_bytes().to_vec())
            .await
            .unwrap();
    }

    async fn contents(name: &str) -> String {
        let download = UPLOADS.download(name).await.unwrap();
        String::from_utf8(download.bytes().await.unwrap()).unwrap()
    }

    /// Starts with an empty bucket, and puts the only object any test has.
    async fn puts_the_only_file(name: &str) {
        assert_eq!(files().await, Vec::<String>::new());
        put(name, name).await;
        assert_eq!(files().await, vec![name.to_string()]);
        assert_eq!(contents(name).await, name);
    }

    macro_rules! own_bucket {
        ($($test:ident)*) => {$(
            #[tokio::test]
            async fn $test() {
                puts_the_only_file(stringify!($test)).await;
            }
        )*};
    }

    own_bucket!(bucket_01 bucket_02 bucket_03 bucket_04);

    #[tokio::test]
    async fn objects_stream_both_ways() {
        use encore::objects::UploadBody;
        use futures_util::StreamExt;
        use tokio::io::AsyncReadExt;

        // Up, from a stream of chunks.
        let chunks = futures_util::stream::iter([
            Ok::<_, std::io::Error>("hello, ".to_string()),
            Ok("world".to_string()),
        ]);
        let attrs = UPLOADS
            .upload("greeting.txt", UploadBody::chunks(chunks))
            .await
            .unwrap();
        assert_eq!(attrs.size, 12);

        // Down: the download knows what it reads before it has read it…
        let download = UPLOADS.download("greeting.txt").await.unwrap();
        assert_eq!(download.size(), 12);
        assert_eq!(download.revision(), attrs.revision());
        // …chunk by chunk…
        let mut chunks = download.bytes_stream();
        let mut read = Vec::new();
        while let Some(chunk) = chunks.next().await {
            read.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(read, b"hello, world");

        // …the end of it alone…
        let tail = UPLOADS.download("greeting.txt").last(5).await.unwrap();
        assert_eq!(tail.bytes().await.unwrap(), b"world");

        // …and as a reader.
        let mut text = String::new();
        UPLOADS
            .download("greeting.txt")
            .await
            .unwrap()
            .into_async_read()
            .read_to_string(&mut text)
            .await
            .unwrap();
        assert_eq!(text, "hello, world");

        // A listing is a stream.
        let names: Vec<String> = UPLOADS
            .list()
            .await
            .unwrap()
            .map(|entry| entry.unwrap().name)
            .collect()
            .await;
        assert_eq!(names, vec!["greeting.txt".to_string()]);

        // An upload whose stream fails stores nothing.
        let failing = futures_util::stream::iter([
            Ok("partial".to_string()),
            Err(std::io::Error::other("connection lost")),
        ]);
        assert!(
            UPLOADS
                .upload("broken.txt", UploadBody::chunks(failing))
                .await
                .is_err()
        );
        assert!(!UPLOADS.exists("broken.txt").await.unwrap());
    }

    #[tokio::test]
    async fn a_test_reads_back_what_it_published() {
        // Nothing yet: what other tests publish is theirs.
        assert!(encore::testing::published(&USER_ADDED).unwrap().is_empty());
        announce("ada").await.unwrap();
        announce("grace").await.unwrap();

        let published = encore::testing::published(&USER_ADDED).unwrap();
        let names: Vec<&str> = published.iter().map(|m| m.data.name.as_str()).collect();
        assert_eq!(names, ["ada", "grace"]);
        assert!(!published[0].id.is_empty());
        assert_eq!(published[0].raw_data, br#"{"name":"ada"}"#);
        assert_eq!(published[0].delivery_attempt, 1);
        assert_eq!(published[0].ordering_key, None);

        // An ordered topic's messages carry their key.
        let audit = encore::testing::published(&AUDIT).unwrap();
        let keys: Vec<Option<&str>> = audit.iter().map(|m| m.ordering_key.as_deref()).collect();
        assert_eq!(keys, [Some("ada"), Some("grace")]);
    }

    #[tokio::test]
    async fn nothing_handles_a_message_until_the_test_delivers_it() {
        announce("ada").await.unwrap();
        // The subscription is not running: its handler has done nothing.
        assert_eq!(count().await, SEEDED);

        // The test hands it what was published.
        assert_eq!(encore::testing::deliver(&GREET).await.unwrap(), 1);
        assert_eq!(count().await, SEEDED + 1);
        assert_eq!(latest_user().await.as_deref(), Some("greeted ada"));

        // Each message once: there is nothing left to deliver, and what is
        // published next is.
        assert_eq!(encore::testing::deliver(&GREET).await.unwrap(), 0);
        announce("grace").await.unwrap();
        assert_eq!(encore::testing::deliver(&GREET).await.unwrap(), 1);
        assert_eq!(latest_user().await.as_deref(), Some("greeted grace"));
    }

    // Many tests counting the same page: each has a database of its own, so
    // each is the first to visit.
    macro_rules! own_redis {
        ($($test:ident)*) => {$(
            #[tokio::test]
            async fn $test() {
                assert_eq!(VISITS.string().incr("page:home", 1).await.unwrap(), 1);
                let visits: Option<u64> = VISITS.string().get("page:home").await.unwrap();
                assert_eq!(visits, Some(1));
            }
        )*};
    }

    own_redis!(redis_01 redis_02 redis_03 redis_04);

    #[tokio::test]
    async fn a_redis_scan_sees_only_the_tests_own_keys() {
        VISITS
            .string()
            .mset(&[("page:a", 1), ("page:b", 2), ("other", 3)])
            .await
            .unwrap();
        let mut scan = VISITS
            .generic()
            .scan::<String>(redis::ScanOptions::default().pattern("page:*"));
        let mut pages = Vec::new();
        while let Some(page) = scan.next().await {
            pages.push(page.unwrap());
        }
        pages.sort();
        assert_eq!(pages, ["page:a", "page:b"]);
    }

    #[tokio::test]
    async fn a_redis_transaction_runs_together() {
        let mut tx = LEDGER.transaction();
        tx.string().set("account:ada", 100);
        tx.hash().hset("owners", "ada", "Ada Lovelace");
        tx.string().get("account:ada");
        let ((), added, balance): ((), u64, i64) = tx.exec().await.unwrap();
        assert_eq!((added, balance), (1, 100));
    }

    #[tokio::test]
    async fn a_redis_script_moves_what_the_account_can_cover() {
        LEDGER.string().set("account:ada", 100).await.unwrap();

        assert!(transfer("ada", "bob", 60).await.unwrap());
        assert!(!transfer("ada", "bob", 60).await.unwrap());

        let balances: Vec<i64> = LEDGER
            .string()
            .mget(&["account:ada", "account:bob"])
            .await
            .unwrap();
        assert_eq!(balances, [40, 60]);
    }

    #[tokio::test]
    async fn a_redis_watch_retries_past_a_change() {
        LEDGER.string().set("account:ada", 100).await.unwrap();
        let mut attempts = 0;
        let left: i64 = LEDGER
            .watch("account:ada", async |conn, tx| {
                attempts += 1;
                let balance: i64 = conn.string().get("account:ada").await?;
                if attempts == 1 {
                    LEDGER.string().incr("account:ada", 5).await?;
                }
                tx.string().set("account:ada", balance - 10);
                Ok(balance - 10)
            })
            .await
            .unwrap();
        assert_eq!((attempts, left), (2, 95));
    }

    #[tokio::test]
    async fn a_redis_subscription_hears_what_the_test_publishes() {
        let mut room = VISITS.read().pubsub().subscribe("room").await.unwrap();
        assert_eq!(VISITS.pubsub().publish("room", "hello").await.unwrap(), 1);
        let message = room.next().await.expect("a message");
        assert_eq!(message.channel, "room");
        assert_eq!(message.payload::<String>().unwrap(), "hello");
    }

    macro_rules! own_topic {
        ($($test:ident)*) => {$(
            #[tokio::test]
            async fn $test() {
                announce(stringify!($test)).await.unwrap();
                let published = encore::testing::published(&USER_ADDED).unwrap();
                assert_eq!(published.len(), 1);
                assert_eq!(published[0].data.name, stringify!($test));
            }
        )*};
    }

    own_topic!(topic_01 topic_02 topic_03 topic_04);

    #[tokio::test]
    async fn a_test_gives_a_secret_a_value_of_its_own() {
        encore::testing::set_secret(&GREETING, "Hello").unwrap();
        let before = GREETING.value();
        encore::testing::set_secret(&GREETING, "Howdy").unwrap();
        encore::testing::set_secret(&SIGNING_KEY, "k3y").unwrap();
        encore::testing::set_secret(&LICENSE, "ACME-2026").unwrap();
        assert_eq!(*GREETING.value(), "Howdy");
        assert_eq!(*SIGNING_KEY.value(), "k3y");
        assert_eq!(*LICENSE.value(), "ACME-2026");
        // A handle taken earlier keeps the value it was made with.
        assert_eq!(*before, "Hello");

        // On the test's other threads too.
        let spawned = tokio::task::spawn_blocking(|| GREETING.value().to_string())
            .await
            .unwrap();
        assert_eq!(spawned, "Howdy");

        // A value that is not a string panics where it is read, naming the
        // secret and not what it holds.
        encore::testing::set_secret(&LICENSE, [0xff, 0xfe]).unwrap();
        let panic = std::panic::catch_unwind(|| LICENSE.value()).unwrap_err();
        assert_eq!(
            panic.downcast_ref::<String>().map(String::as_str),
            Some(r#"secret "License" is not valid UTF-8"#)
        );
    }

    /// The users a freshly migrated database has: the one the migration seeds.
    const SEEDED: i64 = 1;

    /// Starts on the migrated database, and adds the only user any test has.
    async fn adds_the_only_user(name: &str) {
        assert_eq!(count().await, SEEDED);
        add(name).await;
        assert_eq!(count().await, SEEDED + 1);
        assert_eq!(latest_user().await.as_deref(), Some(name));
    }

    macro_rules! isolated {
        ($($test:ident)*) => {$(
            #[tokio::test]
            async fn $test() {
                adds_the_only_user(stringify!($test)).await;
            }
        )*};
    }

    // More tests than the daemon keeps warm clones for.
    isolated!(alone_01 alone_02 alone_03 alone_04 alone_05 alone_06 alone_07 alone_08 alone_09 alone_10 alone_11 alone_12);

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawned_tasks_are_part_of_the_test() {
        // A worker thread gets to the database before the test's own does.
        tokio::spawn(add("ada")).await.unwrap();
        assert_eq!(count().await, SEEDED + 1);
        tokio::task::spawn_blocking(|| tokio::runtime::Handle::current().block_on(add("grace")))
            .await
            .unwrap();
        assert_eq!(count().await, SEEDED + 2);
    }

    #[tokio::test]
    async fn other_threads_join_through_the_scope() {
        add("ada").await;
        let scope = encore::testing::current().unwrap();
        assert!(
            scope
                .name()
                .unwrap()
                .ends_with("other_threads_join_through_the_scope")
        );

        // Counts the users on a thread with a runtime of its own, without
        // blocking this test's: its connections are driven by it.
        let on_thread = |scope: Option<encore::testing::TestScope>| async move {
            let thread = std::thread::spawn(move || {
                let _guard = scope.as_ref().map(|scope| scope.enter());
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(DB.query_one("SELECT count(*) FROM users", &[]))
                    .map(|row| row.get::<_, i64>(0))
            });
            tokio::task::spawn_blocking(move || thread.join().unwrap())
                .await
                .unwrap()
        };
        // A thread of the test's own making is not part of it…
        let err = on_thread(None).await.unwrap_err();
        assert!(
            err.to_string().contains("cannot link to a running test"),
            "{err}"
        );
        // …until it enters the test's scope.
        assert_eq!(on_thread(Some(scope)).await.unwrap(), SEEDED + 1);
    }

    // `#[encore::test]` is `#[tokio::test]` that Encore knows about from the
    // start: no thread has to reach the database first.
    #[encore::test(flavor = "multi_thread", worker_threads = 2)]
    async fn encore_tests_know_their_runtime() -> Result<(), encore::Error> {
        let scope = encore::testing::current()?;
        assert!(
            scope
                .name()
                .unwrap()
                .ends_with("encore_tests_know_their_runtime")
        );
        tokio::spawn(add("ada")).await.unwrap();
        assert_eq!(count().await, SEEDED + 1);
        Ok(())
    }

    #[tokio::test]
    async fn the_connection_string_is_the_tests_own() {
        add("ada").await;
        let url = DB.connection_string().unwrap();
        assert!(url.starts_with("postgresql://"), "{url}");
    }

    encore::fixture! {
        /// The seeded user, and a team of two.
        static TEAM = async {
            add("ada").await;
            add("grace").await;
            put("roster.txt", "ada,grace").await;
            Ok(())
        };

        /// `TEAM`, and one more.
        static BIGGER_TEAM: TEAM = async {
            add("linus").await;
            Ok(())
        };
    }

    #[tokio::test]
    async fn a_fixture_is_what_the_test_starts_from() {
        TEAM.load().await.unwrap();
        assert_eq!(count().await, SEEDED + 2);
        assert_eq!(latest_user().await.as_deref(), Some("grace"));
        // The bucket as the fixture left it, too.
        assert_eq!(files().await, vec!["roster.txt".to_string()]);
        assert_eq!(contents("roster.txt").await, "ada,grace");
    }

    #[tokio::test]
    async fn a_fixture_is_copied_for_each_test() {
        TEAM.load().await.unwrap();
        // Whatever this test does to it, the others start from it as saved.
        DB.execute("DELETE FROM users", &[]).await.unwrap();
        assert_eq!(count().await, 0);
        UPLOADS.remove("roster.txt").await.unwrap();
        put("mine.txt", "only here").await;
        assert_eq!(files().await, vec!["mine.txt".to_string()]);
    }

    #[tokio::test]
    async fn a_fixture_extends_another() {
        BIGGER_TEAM.load().await.unwrap();
        assert_eq!(count().await, SEEDED + 3);
        assert_eq!(latest_user().await.as_deref(), Some("linus"));
        // Its setup left the bucket alone: it is as `TEAM` left it.
        assert_eq!(files().await, vec!["roster.txt".to_string()]);
    }

    #[tokio::test]
    async fn a_fixture_is_loaded_before_the_database_is_used() {
        assert_eq!(count().await, SEEDED);
        let err = TEAM.load().await.unwrap_err();
        assert!(err.message.contains("already used a resource"), "{err}");
    }

    encore::fixture! {
        /// The home page, visited ten times.
        static VISITED = async {
            VISITS.string().set("page:home", 10).await?;
            VISITS.hash().hset("titles", "home", "Home").await?;
            Ok(())
        };

        /// `VISITED`, five visits later, and an account opened.
        static VISITED_MORE: VISITED = async {
            VISITS.string().incr("page:home", 5).await?;
            LEDGER.string().set("account:ada", 100).await?;
            Ok(())
        };
    }

    #[tokio::test]
    async fn a_redis_fixture_is_what_the_test_starts_from() {
        VISITED.load().await.unwrap();
        assert_eq!(VISITS.string().incr("page:home", 1).await.unwrap(), 11);
        let title: String = VISITS.hash().hget("titles", "home").await.unwrap();
        assert_eq!(title, "Home");
        // Its setup left the ledger alone: it is empty.
        assert!(!LEDGER.generic().exists("account:ada").await.unwrap());
    }

    #[tokio::test]
    async fn a_redis_fixture_is_copied_for_each_test() {
        VISITED.load().await.unwrap();
        // Whatever this test does to it, the others start from it as saved.
        VISITS.generic().del("page:home").await.unwrap();
        VISITS.hash().hset("titles", "home", "Mine").await.unwrap();
        assert_eq!(VISITS.string().incr("page:home", 1).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_redis_fixture_extends_another() {
        VISITED_MORE.load().await.unwrap();
        let visits: u64 = VISITS.string().get("page:home").await.unwrap();
        assert_eq!(visits, 15);
        let title: String = VISITS.hash().hget("titles", "home").await.unwrap();
        assert_eq!(title, "Home");
        let balance: u64 = LEDGER.string().get("account:ada").await.unwrap();
        assert_eq!(balance, 100);
    }

    #[tokio::test]
    async fn a_redis_fixture_is_loaded_before_the_database_is_used() {
        assert_eq!(VISITS.string().incr("page:home", 1).await.unwrap(), 1);
        let err = VISITED.load().await.unwrap_err();
        assert!(err.message.contains("already used a resource"), "{err}");
    }

    /// A module whose `#[encore::test]`s start from a fixture without asking.
    mod with_a_fixture {
        use super::*;

        encore::fixture! {
            static FOUR for mod: TEAM = async {
                add("barbara").await;
                put("four.txt", "barbara").await;
                Ok(())
            };
        }

        #[encore::test]
        async fn starts_from_the_modules_fixture() {
            assert_eq!(count().await, SEEDED + 3);
            assert_eq!(latest_user().await.as_deref(), Some("barbara"));
            // `TEAM`'s object and its own.
            assert_eq!(
                files().await,
                vec!["four.txt".to_string(), "roster.txt".to_string()]
            );
        }

        #[encore::test(flavor = "multi_thread", worker_threads = 2)]
        async fn starts_from_it_on_any_thread() {
            assert_eq!(tokio::spawn(count()).await.unwrap(), SEEDED + 3);
        }

        #[encore::test(fixture = none)]
        async fn can_start_without_one() {
            assert_eq!(count().await, SEEDED);
            assert_eq!(files().await, Vec::<String>::new());
        }

        #[encore::test(fixture = TEAM)]
        async fn can_start_from_another() {
            assert_eq!(count().await, SEEDED + 2);
        }

        // A test Encore is not told about has to say what it starts from.
        #[tokio::test]
        async fn a_plain_test_has_to_say() {
            let err = DB
                .query_one("SELECT count(*) FROM users", &[])
                .await
                .unwrap_err();
            assert!(err.to_string().contains("has not loaded it"), "{err}");
            FOUR.load().await.unwrap();
            assert_eq!(count().await, SEEDED + 3);
        }

        mod deeper {
            use super::*;

            #[encore::test]
            async fn starts_from_the_enclosing_modules_fixture() {
                assert_eq!(count().await, SEEDED + 3);
            }
        }
    }
}
