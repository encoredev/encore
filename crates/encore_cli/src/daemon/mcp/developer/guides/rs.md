## Rust

<!-- topics: service -->
The Cargo package is `encore-dev`; its library is `encore` (keep that name: the
SDK's macros refer to it). The SDK covers infrastructure only: keep Axum or the
application's existing HTTP framework, and respect `Cargo.toml` and `Cargo.lock`.
The manifest's `"bin"` names the `[[bin]]` to run when there are several. Encore
builds with cargo (`--release` for `encore build`), keeps `encore-dev` at the
CLI's version (a release refuses an older exact `=` pin: use the matching CLI,
or update the pin and `Cargo.lock`), and enables `local`, `aws`, and `gcp`
itself; enable only `gateway`, `protobuf`, or `chromiumoxide` when used.

Serve the router with `encore::run`: it listens on `ENCORE_LISTEN_ADDR`
(HTTP/1.1 and h2c), records each request's span and Request Context, installs
Encore's log and trace layers, starts registered subscriptions, and drains on
shutdown. The service receives the full path, its `http` prefix included.

    #[tokio::main]
    async fn main() -> Result<(), encore::Error> {
        let app = axum::Router::new().nest("/orders", routes());
        encore::run(app).await // also takes tonic::service::Routes
    }

A worker ends `main` with `encore::run_worker().await`. To keep
`axum::serve`, call `encore::start()?` first, bind `encore::listen_addr()`, add
`.layer(encore::telemetry::http::layer())` (without it traces break and
`Field::get()` returns `None`), serve with
`.with_graceful_shutdown(encore::shutdown::signal())` (call `signal()` at
startup, or SIGTERM cuts off in-flight requests), and exit with
`std::process::exit(encore::shutdown::drained().await.code())`.

<!-- topics: database bucket clickhouse pubsub redis secret config cron observability -->
Declare resources as module-level statics built by their `const` constructors,
with literal names and options chained onto `new(..)`; never in a `let`,
`LazyLock`, or helper function:

<!-- topics: database bucket -->
    use encore::storage::postgres::{self, Database};
    use encore::objects::{self, Bucket};
    static DB: Database = Database::new("orders").migrations("./migrations");
    static UPLOADS: Bucket = Bucket::new("uploads");

<!-- topics: database bucket pubsub redis clickhouse -->
`named("orders")` (on `Database`, `Bucket`, `Topic`, Redis and ClickHouse
databases, and `reqctx::Field`) binds a resource declared elsewhere, in any
language, and takes no options. Migrations are relative to the declaring file
(`src/main.rs` keeps them in `src/migrations`). Encore reads access from calls on
the static, so pass helpers a handle instead: `DB.read()`/`write()`/`admin()`
(accept `&impl postgres::Queryable`), `UPLOADS.reference::<objects::perms::Uploader>()`,
`TOPIC.reference::<pubsub::perms::Publisher>()`, or Redis `CACHE.read()`/`write()`.

<!-- topics: database bucket clickhouse -->
Postgres, bucket, and ClickHouse errors (`postgres::Error`, `objects::Error`,
`clickhouse::Error`) do not convert into `encore::Error`, so a bare `?` will not
compile where `encore::Error` is returned. Map them with a fitting error code:

<!-- topics: database -->
    let row = DB.query_opt("SELECT name FROM users WHERE id = $1", &[&id]).await
        .map_err(|e| encore::Error::internal(e.to_string()))?;
    let name: Option<String> = row.map(|row| row.get("name"));

Query methods follow tokio-postgres: `query`, `query_one` (else
`Error::NoRows`/`TooManyRows`), `execute(sql, &[&v])`; prefer `row.try_get(..)`
to `row.get(..)`, which panics on a type mismatch. Match `postgres::Error::Database(DatabaseError { code:
ErrorCode::UniqueViolation, .. })` for conflicts. Transactions:
`let tx = DB.transaction().await?`, the same methods on `tx`, then
`tx.commit().await` (dropping `tx` rolls back). For sqlx or Diesel, connect with
`DB.connection_string()?` and keep schema changes in Encore's migrations.
<!-- topics: bucket -->
Objects: `UPLOADS.upload(key, bytes).await` (chain `.content_type(..)` before
`.await`), and `UPLOADS.download(key).await?.bytes().await` for a `Vec<u8>`; the
download handle also has `size()` and `revision()`, and a missing object is
`Err(objects::Error::NotFound)`.

<!-- topics: clickhouse -->
ClickHouse (`encore::storage::clickhouse::Database`) is declared like Postgres;
parameters are typed in the SQL: `EVENTS.read().query("... WHERE kind =
{kind:String}").param("kind", kind).fetch_all::<Event>().await`. Insert with
`EVENTS.insert("events", &rows).await`. Use `chrono::DateTime<Utc>`; there are no
transactions, so pass `.setting(k, v)` per call.

<!-- topics: pubsub -->
Pub/Sub uses `encore::pubsub::{Topic, OrderedTopic, Subscription, Message,
PublishOptions}`. Derive `Serialize, Deserialize` on the event:

    static SIGNUPS: Topic<Signup> = Topic::new("signups");

    #[encore::pubsub::register]
    static WELCOME: Subscription<Signup> =
        Subscription::new(&SIGNUPS, "send-welcome", send_welcome)
            .max_attempts(5) // deliveries before dead-lettering: 1-100, default 100
            .filter(r#"attrs.source != "import""#);
    async fn send_welcome(msg: Message<Signup>) -> Result<(), encore::Error> { .. }

`register` makes `encore::run`, `run_worker`, or `start` start it. Options (also `min_backoff`,
`max_backoff`, `ack_deadline`, `max_concurrency`) take literals. Returning `Err`
retries with backoff. `msg` has `id`, `data`, `attributes`, and
`delivery_attempt`. Publish with `SIGNUPS.publish(&event).await?` (returns the message
ID), or `publish_with(&event, PublishOptions::new().attribute("source", "import"))`
to set filter attributes. A filter is a CEL subset over `attrs` (`==`, `!=`,
`in [...]`, `.startsWith()`, `has()`, `&&`, `||`, `!`). An `OrderedTopic` takes
a non-empty key: `publish(&event, &key)`. A subscription declared in a library
target starts only in a binary that links its module (`use my_crate::subscriptions as _;`).

<!-- topics: worker -->
A worker is another `[[bin]]` of the package: `"workers":{"mailer":{"bin":"mailer",
"instances":"one"}}`; share code through `src/lib.rs`. Chain `.worker("mailer")`
onto its subscriptions. Its `main` awaits `encore::run_worker()`, or calls
`encore::start()?` and runs a loop that selects on `encore::shutdown::signal()`
and exits with `drained().await.code()`.

<!-- topics: redis secret config observability cron gateway auth -->
Common declarations (paths under `encore`). Configs, secrets, and metrics belong
to the declaring service; chain `.shared()` for an app-wide value granted to the
services that use it, or `.global()` for every service:

| Resource | Declaration | Use |
|---|---|---|
<!-- topics: redis -->
| Redis | `static CACHE: storage::redis::Database = storage::redis::Database::new("cache");` (`.persistent()` to disable eviction) | `CACHE.string().set(key, v).await?`; `CACHE.string().get::<Option<String>>(key).await?`; `CACHE.generic().del(key).await?`. Call commands on the group expression, never a stored group |
<!-- topics: secret -->
| Secret | `static KEY: secrets::Secret = secrets::Secret::new("ApiKey");` | `KEY.value()` derefs to `String`; read it where used, never cache or log it. An unset secret reads `""` locally and panics in deployed environments |
<!-- topics: config -->
| Config | `static SETTINGS: config::Config<Settings> = config::Config::new("settings");` | `SETTINGS.get()` returns a snapshot that derefs to `Settings`; `SETTINGS.on_change(callback)` to rebuild derived clients. Derive `serde::Deserialize, config::ConfigType`; use `config::Duration` (`"30s"`), not `std::time::Duration` |
<!-- topics: observability -->
| Metrics | `static REQUESTS: metrics::Counter = metrics::Counter::new("requests_total");` Also `UpDownCounter`, `Gauge`, `Histogram` (`.unit("s")`, `.buckets(&[..])`), and `CounterGroup<L>` with `#[derive(metrics::Labels)]` on `L` | `REQUESTS.increment()`, `.add(n)`, `.set(v)`, `.record(v)`; `GROUP.with(&L { .. }).increment()`. Keep labels low-cardinality |
<!-- topics: cron -->
| Cron | `static CLEANUP: cron::Job = cron::Job::new("cleanup", "/internal/cleanup", cron::Schedule::Every("1h"));` (or `Schedule::Cron("0 4 * * *")`; `.run_in_local(true)` to run under `encore run`) | Route POST `CLEANUP.path()` on the top-level router (not inside `nest`); dedupe runs on the `cron::IDEMPOTENCY_KEY_HEADER` header |
<!-- topics: gateway auth -->
| Request Context | `static USER: reqctx::Field<User> = reqctx::Field::new("user");` (`.pubsub()` carries it on published messages) | `USER.get()` returns `Option<User>`; `USER.scope(&user, fut)?.await` sets it for outbound calls |

<!-- topics: service api -->
Call another service with `encore::clients`, not a plain HTTP client, so trace
and Request Context propagate. Pass the service name as a string literal in a
direct call (ENC0038); the same holds for `encore::env::service("billing")`,
`encore::env::gateway("api")` and `encore::env::frontend("web")`, which return
the component (`.url` is its base URL without a trailing slash; a gateway or
frontend also has `.origins`) and panic if the app has none of that name:

    static BILLING: encore::clients::ServiceClient = encore::clients::ServiceClient::new("billing");
    let resp = BILLING.get("/invoices").send().await; // reqwest::Result<Response>

With `"clients":["billing"]`, Encore writes `src/encore_gen/`: declare
`mod encore_gen;` at the crate root and call
`encore_gen::clients::billing::<entry>::<operation>(..).await?` (e.g.
`billing::openapi::get_invoice(id)`); its error converts into `encore::Error`,
and `.unless_not_found()` (`clients::UnlessNotFound`) turns `NotFound` into
`None`. Spawned tasks need `fut.with_current_context()` to keep trace and
Request Context.

<!-- topics: gateway auth -->
For gateway auth, a service with `"gateway": {}` in its manifest (and no `api`)
enables the `gateway` feature, implements `encore::gateway::Middleware` (under
`#[gateway::async_trait]`), and its `main` awaits `gateway::serve([gateway::register(
"auth", Hooks::REQUEST, Auth).matching(gateway::matcher::path_prefix("/api"))])`.
`on_request(&self, req: &RequestView)` reads `req.header(..)` and returns
`Ok(gateway::reject(ErrCode::Unauthenticated, ".."))` or
`Ok(gateway::proceed().set_field(&USER, &user)?.into())`. It sees only public
requests the gateway routes; services still check `USER.get()`.

<!-- topics: testing -->
Tests are ordinary `#[tokio::test]` functions run by `encore test` (`cargo test`).
Subscriptions and cron jobs do not run. Assert on `encore::testing::published(&SIGNUPS)?` and run a handler with
`encore::testing::deliver(&WELCOME).await?` (returns the count handled; no retry
policy). Override values for one test with `encore::testing::set_secret(&KEY,
"x")?` and `set_config(&SETTINGS, serde_json::json!({..}))?`. Declare seed data
with `encore::fixture! { static SEEDED = async { ..; Ok(()) }; }` and call
`SEEDED.load().await?` before the test's first resource use. A crate with `encore.systest.json` runs system tests against the whole app: wait
for async work with `encore::testing::system::settled().await?`.

<!-- topics: observability -->
`tracing::info!` and `log::info!` are recorded through the layers `run`,
`run_worker`, and `start` install (never hold a span guard across `.await`).
`run`, `run_worker`, and `start` also replace OTel's global tracer provider and
propagator, even one the app set first: to keep yours, call `start` and register
yours after it. An app with its own subscriber calls
`encore::builder().without_logging().without_tracing().start()?` and adds
`encore::telemetry::tracing::layer()`. Pass `encore::metrics::meter_provider()`
to OTel metrics explicitly. Run `cargo fmt`, `cargo check`, and tests.
