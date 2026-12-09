# Encore Cloud SDK application development

## Application model

Encore orchestrates infrastructure for ordinary application frameworks. Preserve
an existing application's framework, routes, dependency versions, and conventions.
Use the Cloud SDK for resources. Do not replace a framework app with Encore v1's
API framework or copy v1 code from old examples (`encore.app` without `.json`,
imports from `encore.dev/...` such as `encore.dev/api`).

The app root contains `encore.app.json` (HuJSON: comments and trailing commas
allowed). Every service directory contains `encore.service.json` (strict JSON).
Start a new `encore.service.json`, `encore.gateway.json` or `encore.frontend.json`
with `"$schema"` set to `https://encore.dev/schemas/service.schema.json`,
`gateway.schema.json` or `frontend.schema.json` there, for editors to check it.
A service declares `name`, `lang`, how it is built and run when its language's
defaults don't fit (its target, `dev`, `build`, `start`), and its `api`.
The language values are `go`, `typescript`, `python`, and `rust`.
Bind the server to `ENCORE_LISTEN_ADDR` supplied by Encore. Do not hardcode a
port and assume the gateway will find it. Keep existing startup/shutdown handling.

A service's `api` object has `specs` (what the service serves) and `expose` rules
(what gateways route to it). Exposure controls what a gateway routes, not who may
call an endpoint. Other services (and the local app port) can reach unexposed
endpoints too, so authenticate in handlers that require it.
Each `specs` entry has a `type`:
- `{"type":"http","prefix":"/web"}` forwards everything at or below the prefix
  to the service. `name` defaults to the last path segment and must be a valid
  identifier; set it explicitly for `/` or segments containing dashes or dots,
  e.g. `"name":"static_files"`.
- `{"type":"openapi","spec":"openapi.yaml"}`: every operation needs an
  `operationId`.
- `{"type":"grpc","protos":"proto"}` serves the gRPC services defined under that
  directory.
- `{"type":"graphql","schema":"schema.graphql"}` mounts at `/graphql`.
Each `expose` rule names its `gateway` and one of:
- `"path"`, a route template (such as `/users/{id}` or a trailing `{*rest}`):
  matching requests go to the service at the same path. An HTTP prefix `/web`
  uses `{"gateway":"api","path":"/web"}` and `{"gateway":"api","path":"/web/{*rest}"}`;
  a `/` prefix uses `{"gateway":"api","path":"/{*rest}"}`.
- `"src"` and `"dst"`, a rewrite: `{"gateway":"api","src":"/api/posts/{id}",
  "dst":"/posts/{id}"}`. `dst` can only reference parameters bound by `src`.
- `"grpc"`, fully qualified gRPC services or methods defined in the service's
  protos: `{"gateway":"api","grpc":["shop.v1.ProductService","shop.v1.OrderService.Get"]}`.
Two services routed at the same path on one gateway conflict (ENC0029). A spec
does not expose anything on its own; only expose rules route to it. Omit `api`
for a service whose main process serves nothing; `"api": false` means no main
process at all and is only for a service that runs nothing but workers.
Nothing can be exposed until a gateway is declared: `{"name":"api"}` in an
`encore.gateway.json` file, or a service's `gateway` section (below). Place the
file in its own directory or in a service's own directory, never inside or above a service's (ENC0020): with a service at the
app root, that leaves the app root itself. There is no default gateway, so
every rule must name its gateway. A gateway's own `expose` list accepts the same
rules, naming `service` instead of `gateway`. Gateway CORS lives under `cors`
(`allow_origins_with_credentials`, `allow_headers`, `expose_headers`); requests
without credentials are allowed from any origin, and `"cors": false` turns it off.
A browser's cross-origin write (not GET/HEAD/OPTIONS) gets 403 unless CORS allows
the origin with its credentials or `csrf.trusted_origins` or
`csrf.insecure_bypass_patterns` match (`"csrf": false` disables this).
For middleware (auth, rate limits, header changes), give a service a `gateway`
section instead: same keys except `name`, named after the service, which serves
nothing else. Middleware sees only public requests the gateway routes. Pass the
authenticated user downstream in a Request Context field, which services receive
through the SDK's tracing instrumentation or `reqctx` helpers; the service that
owns a record still decides who may act on it.
Names of services, gateways, and frontends share one namespace: lowercase
letters, digits, and hyphens.
List the services a service calls in `"clients":["billing"]` to generate typed
clients into its `encore_gen/` directory (`src/encore_gen/` in Rust);
`encore gen clients` regenerates them, and `encore run` keeps them current.
Clients cover typed specs (OpenAPI, gRPC, GraphQL, and the Encore API
framework); call an `http` prefix spec through the SDK's service client by name.

Background processes are the manifest's `workers` (the language section shows
the target key). A worker serves no HTTP but otherwise is the service, and a
subscription naming it is consumed there. Workers need no feature flag.

## Frontends

A static frontend (browser-only, such as a Vite SPA) is a directory with
`encore.frontend.json`: `{"name":"web","lang":"typescript","gateways":["api"]}`.
`encore run`, `encore build`, and `encore test` run its `dev`, `build`, and
`test` package scripts; it is served at `http://web.localhost:4000/`. A frontend
with server-side code (Next.js) is a service with `"frontend":{"gateways":["api"]}`.
Each listed gateway with typed-spec endpoints gets a Gateway Client in
`encore_gen/gateway/<gateway>.ts`. Install `@encore.dev/frontend` at the
version `encore version` prints and pass the URL Encore sets as
`ENCORE_GATEWAY_URL_<NAME>` (also with `VITE_`, `NEXT_PUBLIC_`, `PUBLIC_`,
`NUXT_PUBLIC_`, and `VUE_APP_` prefixes):

    import { Client } from "./encore_gen/gateway/api";
    export const client = new Client({ baseURL: import.meta.env.VITE_ENCORE_GATEWAY_URL_API });

It throws `APIError` for error responses (`GraphQLRequestError` and
`GraphQLSubscriptionError` for GraphQL errors). Listing a gateway also allows the
frontend's origins in its CORS. To host static frontends yourself,
`encore build dist --gateway-url api=<url>` writes `dist/frontends/<name>/` with
that URL built in (or use `--gateway-url-template`); with neither, the
variable is unset.

## WebSockets and shared room state

Expose the framework's WebSocket route through a gateway. The gateway forwards
the HTTP upgrade to the service. Put a browser frontend's gateway in its
`gateways` list so its origin can open authenticated connections. The gateway
checks the handshake's Origin against its CORS policy. It accepts its own host
and clients that omit Origin; a cross-origin handshake carrying cookies or an
Authorization header needs an origin allowed credentials. When gateway CORS is
disabled the service must check browser origins itself. Authenticate each
connection and authorize access to the requested room.

An open socket stays with the instance that accepted it. Other players in the
room, and clients that reconnect after deployment or a timeout, can reach
another instance. The manifest's `workers.<name>.instances: "one"` applies
only to that worker. HTTP services have no equivalent instance or affinity
setting. Have clients reconnect with backoff and resume from a state version.
Idle and request timeouts depend on the deployment and its load balancer.

For shared rooms, store a versioned snapshot in Postgres or a persistent Redis
database. Use a Redis pub/sub channel per room to fan out changes to connected
instances; subscribers can miss messages during a disconnect, so reload the
snapshot on reconnect. When one instance runs the room simulation, acquire a
time-limited lease and check its owner token atomically on renewal and state
writes so a previous owner cannot overwrite its successor's updates.

## Infrastructure and configuration

Declare resources at module/package scope with literal names and configuration
that Encore's static parser can discover. Import resource modules at startup.
Keep migrations in the configured directory (resolved relative to the file
declaring the database, without escaping that directory) using numbered SQL
migration files such as `1_create_users.up.sql`. Parameterize SQL; do not
interpolate user input.
Do not replace managed databases, buckets, or topics with process memory or files.
Use resource access references when passing resources to helpers, following the
installed SDK's API so Encore can infer permissions.

Pub/Sub is asynchronous and normally at-least-once. Make side effects idempotent
where required; do not assume delivery order without an ordered topic/key. Inspect
the language's message wrapper rather than treating it as the raw payload.
A subscription's max attempts count deliveries before dead-lettering; on GCP
the minimum is 5, so a lower value still retries there.
Validate untrusted inputs using the application's framework or explicit decoders;
type annotations alone do not validate incoming data.

Secret values belong in gitignored `secrets.user.toml` at the app root;
`encore secret set` reads a value from stdin. For a service's own secret, use
`encore secret set <service>.<Name>`; its TOML entry belongs in the
service's table, `[<service>]`. Shared and global secrets use `[shared]`. Never
commit secret values.
Tests read placeholder values from the committed `secrets.test.toml` (same format),
overridden per machine by gitignored `secrets.test.user.toml`; a secret in
neither gets the value a run would. Never put real credentials in the committed file.
Where a secret is declared, document what it is, who issues it, and how to rotate
it using the SDK's `description` option (or a doc comment in Go, TypeScript, and
Rust). This description is shown wherever the secret is managed.
Config values live in `<name>.config.toml` or `.json` beside the declaring
service manifest, or beside the app manifest for shared and global config.
Overlays are `<name>.<type>.config.toml` for an environment type (`local`,
`test`, `development`, `preview`, `production`) and `<name>.@<envname>.config.toml`
for a single named environment; developer overrides use `<name>.user.config.toml`.
Use `encore config set` to change a value.
Do not edit generated `.encore/` or `encore_gen/` files.

## Verify changes

Run the app with `encore run`; this supplies runtime configuration and provisions
local resources. Locally, a single app port (4000 by default) serves components
by name: `http://localhost:4000/<name>/<path>` (or
`http://<name>.localhost:4000/<path>`) reaches either a gateway (exposed routes
only) or a service (all endpoints, exposed or not). A service-hosted gateway is
the `<name>.localhost` form; the path form reaches its service. `/` lists them.
The app port has no authentication; keep it on loopback, as it is by default.
Use `encore debug meta --format json` to inspect discovery.
`encore check` boots a fresh instance and accepts a request spec on stdin, e.g.:

    curl /health -fsS

Each line is a curl command with a URL relative to the app's single gateway. A
status of 400 or above fails the command; add `--no-fail` where an error status
is expected. A successful curl exit alone does not prove response correctness:
check status, body, and side effects.
Run tests with `encore test` (`--services orders` for a subset,
`--services 'kind(suite)'` for system tests). Each test gets its own database,
bucket, and Redis namespace; in a service's tests other services answer 501 and
publishes are recorded, not delivered (helpers below).
For a full restart, use `encore run new`. Exiting `encore run` detaches and
leaves the session running (`encore run stop` stops it). Locally, a cron job runs
on schedule while a session is active only if it is configured to run locally
(the MCP `cron_set` tool overrides this per checkout). Trigger a cron job
manually with `encore cron trigger <name>` or by calling its POST handler.
Inspect emitted counters with `encore metrics get <service>.<metric> --since 5m`.
Use bounded polling for asynchronous effects, and test error paths and existing
routes as well as the new behavior. Report commands actually run and any blockers.

Use the APIs below for routine setup. For an unresolved signature or error,
search the installed package for that symbol and read its declaration/example;
avoid dumping whole SDK modules or surveying unrelated resources. Batch
independent lookups, then implement and verify. The installed SDK takes precedence
if its version differs from these examples. Use `<command> --help` for unfamiliar
CLI flags. `encore mcp` (stdio) serves local and Encore Cloud tools; no separate
Cloud MCP is needed. Show the user an authorization link a Cloud call returns,
then retry; `encore mcp login` grants or changes Cloud access. Use MCP tools only
if connected.
For depth on middleware, workers, frontends, testing, policies, deploys, or
migrating from Encore v1, see Encore's skills (`npx skills add encoredev/skills`).
Encore records infrastructure telemetry through its own providers; run/start also
make its tracer provider and propagator OpenTelemetry's globals (see below).

## Go

Use the module `sdk.encore.dev/v2` and the Go version declared in the app's `go.mod`.
Keep `net/http` or the application's chosen router. A Go service needs no build
or run settings: Encore builds and runs the `main` package in the service
directory, or the one named by `"package"` (e.g. `"package":"./cmd/api"`). Run `gofmt`.

### Serving and shutdown

End `main` with `err := encore.Run(mux)` (`encore "sdk.encore.dev/v2"`). It
listens on the assigned address, starts subscriptions, traces requests, drains on
shutdown, and returns once shutdown completes. `encore.Run(nil)` runs a process
with no HTTP server. Pass chi, gin,
or echo routers to `encore.Run` too, naming spans from their middleware with
`tracing.SetRoute(ctx, "/orders/{id}")` (a route template, never a raw path).
To keep an existing `http.Server`:

    func main() {
        defer shutdown.Exit() // waits for drains, closes infrastructure, exits
        srv := &http.Server{Addr: os.Getenv("ENCORE_LISTEN_ADDR"), Handler: tracing.Middleware(mux)}
        shutdown.OnShutdown(srv.Shutdown)
        encore.Start() // starts Pub/Sub subscriptions
        if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
            panic(err) // Exit completes shutdown and exits with status 2
        }
    }

Subscriptions start with `encore.Run`, `gateway.Serve`, or
`encore.Start()`, and only in packages `main` imports. Background loops stop on
`<-shutdown.Started()` and pass `shutdown.DrainContext()` to work that must
finish. Use `http.ResponseController` for flush, hijack, and deadlines.

### Telemetry

Log with `slog.InfoContext(ctx, "order placed", "order_id", id)`. Add spans
with `sdk.encore.dev/v2/tracing` and pass the returned context on:

    ctx, span := tracing.Start(ctx, "place_order")
    defer span.End()
    span.SetAttributes(tracing.String("order.id", id)) // span.RecordError(err) on failure

Declare metrics (`sdk.encore.dev/v2/metrics`) at package scope; the doc comment
is the description. `NewCounter[uint64]` (`Increment(ctx)`), `NewUpDownCounter`,
`NewGauge[int64]` (`Set`), and `NewHistogram` (`Record`) each have a group form:
`latency.With(Outcome{Status: 201}).Record(ctx, secs)`; keep labels low-cardinality.
Pass metrics to helpers with `.Ref()`. `Run`/`Start` make `tracing.TracerProvider()`
and `tracing.Propagator()` OTel's globals unless already set; OTel metrics take
`metrics.MeterProvider()`.

### Databases and buckets

Declare Postgres (`storage/postgres`) with
`var db = postgres.NewDatabase("orders", postgres.DatabaseConfig{Migrations: "./migrations"})`.
Use `db.Exec`, `db.Query` (`defer rows.Close()`, check `rows.Err()`), and
`db.QueryRow(ctx, sql, args...).Scan(...)` with `$1`, `$2` parameters. A missing
row is `errors.Is(err, postgres.ErrNoRows)`; constraint errors are
`postgres.ErrCode(err) == sqlerr.UniqueViolation` (`storage/postgres/sqlerr`).
Transactions use `tx, err := db.Begin(ctx)`, `defer tx.Rollback()`, and
`tx.Commit()`. Never pass or alias a `*postgres.Database` (ENC0034): pass
helpers `db.Read()` or `db.Write()`.

ClickHouse (`storage/clickhouse`) is for analytical data such as events:
`clickhouse.NewDatabase("events", clickhouse.DatabaseConfig{Migrations: "./migrations"})`.
Parameters are typed in the SQL and passed by name, never positionally:

    rows, err := events.Read().Query(ctx,
        "SELECT path, count() FROM views WHERE user_id = {user:UInt64} GROUP BY path",
        clickhouse.Param("user", id), clickhouse.Settings{"max_threads": 4})

Bulk-insert with `events.Insert(ctx, "views", rows)` (structs tagged
`ch:"column"`). There are no transactions.

Declare a bucket with `objects.NewBucket("uploads", objects.BucketConfig{})`
(`storage/objects`). `uploads.Upload(ctx, key)` returns a writer: write, check
`Close()`, and call `Abort(err)` on failure. `uploads.Download(ctx, key)` returns
at once; `r.Err()` waits for the provider (missing is
`errors.Is(err, objects.ErrObjectNotFound)`); read, then close. Pass helpers `objects.BucketRef[objects.Uploader](uploads)` (or `Downloader`, ...).

### Pub/Sub

    var Orders = pubsub.NewTopic[*OrderPlaced]("orders-placed", pubsub.TopicConfig{})
    var SendReceipt = pubsub.NewSubscription(Orders, "send-receipt", pubsub.SubscriptionConfig[*OrderPlaced]{
        Handler:     sendReceipt, // func(ctx context.Context, msg pubsub.Message[*OrderPlaced]) error
        MaxAttempts: 10,          // deliveries before dead-lettering; default 100
        Filter:      `attrs.region == "eu"`,
    })
    _, err := Orders.Publish(ctx, &OrderPlaced{ID: id}, pubsub.Attributes{"region": "eu"})

Names are kebab-case literals. The payload is `msg.Data`; deduplicate on
`msg.ID` or a business key. Return nil only once the work is done; an error or
panic retries with `MinBackoff`/`MaxBackoff`, then dead-letters the message
(redeliver locally with `encore pubsub release <topic> <sub>`). Other options:
`AckDeadline`, `MaxConcurrency`, `Worker`. Filters read attributes, never `Data`.
For ordering use `NewOrderedTopic[T]` and `Publish(ctx, msg, orderingKey)`.
Pass helpers `pubsub.TopicRef[pubsub.Publisher[T]](Orders)`; other services use
`pubsub.Named[T]("orders-placed")`.

### Other resources (under `sdk.encore.dev/v2`)

| Resource / package | Package-scope declaration | Use |
|---|---|---|
| Redis / `storage/redis` | `var cache = redis.NewDatabase("cache", redis.DatabaseConfig{})` | `cache.String.Set(ctx, key, v)`; `SetEx(ctx, key, v, secs)`; `cache.String.Get(ctx, key).Text()`; `cache.Generic.Del(ctx, key)` |
| Secret / `secrets` | `var key = secrets.New[string]("ApiKey")` | `key.Value()`; unset reads `""` locally and panics when deployed |
| Config / `config` | `var settings = config.New[Settings]("settings")` | `settings.Get()` (read-only); `settings.OnChange(fn)` |
| Cron / `cron` | `var cleanup = cron.NewJob("cleanup", cron.JobConfig{Path: "/internal/cleanup", Every: cron.Hour})` | `mux.HandleFunc("POST "+cleanup.Path, h)`; `encore cron trigger cleanup` |

Redis missing reads return `redis.ErrNil`; `Persistent: true` disables
eviction; helpers take `cache.Read()` or `cache.Write()`. Write `JobConfig`
values inline (`Every` must divide 24h, or set `Schedule: "0 3 * * *"`); add
`RunIn: cron.RunIn{Local: true}` to schedule under `encore run`, and
deduplicate on `r.Header.Get(cron.IdempotencyKeyHeader)`. Config, secrets, and
metrics belong to their declaring service; `secrets.Config{Scope: secrets.Shared}` or
`config.Options{Scope: config.Shared}` shares one value with the services that
read it, `Global` with every service. A config field is required unless it is a
pointer, has `omitempty`, or is tagged `config:"optional"`; keys match the
`json` tag exactly. Use `config.Duration` for `"30s"` values.

### Calling services, frontends, and gateways

Call another service through `sdk.encore.dev/v2/clients` so trace and Request
Context propagate: `var billing = clients.NewServiceClient("billing")`, then
`billing.Get(ctx, "/invoices")` (also `Post`, `Put`, `Patch`, `Delete`, `Do`).
For a custom `http.Client`, set `Transport: clients.Transport(nil)`. Look up
URLs with `sdk.encore.dev/v2/env`: `env.Service("billing").URL`,
`env.Frontend("web").URL`, and `env.Gateway("api").URL` (a `*url.URL`; gateways
and frontends also have `Origins`); app metadata is `env.AppMeta()`. Pass names
as string literals directly to these calls (ENC0038). For a goroutine that
outlives the request, pass `context.WithoutCancel(ctx)`. Each service in
`"clients"` gets a package per API at `<service dir>/encore_gen/clients/<service><api>`:

    user, err := catalogopenapi.GetUser(ctx, &catalogopenapi.GetUserInput{ID: 1},
        clients.WithTimeout(time.Second))
    if clients.Code(err) == clients.NotFound { /* ... */ }

Translate a `*clients.CallError` before returning it; its code is the upstream call's.

### Request Context and gateway middleware

    var CurrentUser = reqctx.NewField[User]("user", reqctx.FieldConfig{})

Declare each field once (kebab-case name); elsewhere use `reqctx.Named[User]("user")`.
Read with `u, ok := CurrentUser.Get(r.Context())`; set for downstream calls with
`ctx = CurrentUser.With(ctx, u)`. `PubSub: true` carries it to subscribers, so set it
only when they need the value and keep the value small (an id, a few claims);
never set `Trace: true` on secrets. To authenticate at the edge, give a service
`"gateway": {}` in its manifest (no `api` or cron jobs) and end its `main` with
`gateway.Serve(authenticate)` (`sdk.encore.dev/v2/gateway`):

    var authenticate = &gateway.Middleware{
        Name:  "authenticate",
        Match: gateway.PathPrefix("/api"),
        OnRequest: func(ctx context.Context, req *gateway.Request) error {
            u, err := verify(ctx, req.Header("Authorization"))
            if err != nil {
                return gateway.Reject(gateway.Unauthenticated, "invalid token")
            }
            return gateway.Set(req, auth.CurrentUser, u)
        },
    }

Other hooks: `OnResponse`, `OnComplete` (async, for logging and metering).
Middleware sees only public gateway traffic, so services still check `ok`.

### Workers and tests

Declare a worker as `"workers": {"fulfillment": {"package": "./cmd/fulfillment"}}`
(`"instances": "one"` for a best-effort single copy). Set `Worker: "fulfillment"`
on its subscriptions; its `main` imports their package and calls `encore.Run(nil)`,
or runs a loop as above. Cron jobs can't target a worker; publish a message instead.

Start each test with `ctx := encoretest.Begin(t)` (`sdk.encore.dev/v2/encoretest`)
and pass `ctx` everywhere: the test gets its own migrated databases, Redis, and
buckets, so `t.Parallel()` is safe. Publishing only records messages; check
`encoretest.Published(ctx, Orders)` and run handlers with
`encoretest.Deliver(ctx, SendReceipt)`. Override values with
`encoretest.SetSecret(t, key, "x")` and `encoretest.SetConfig(t, settings, v)`;
seed data with `encoretest.NewFixture` and `encoretest.WithFixture`. Unit tests
get 501 from other services; fake them with `clients.NewCallError`. Put
cross-service flows in a system test: a directory with `encore.systest.json`
(`{"lang":"go"}`) whose tests call services for real and wait with
`system.Settled(ctx)` (`encoretest/system`) before asserting.

### Encore API Framework

A Go service can instead declare `"type": "encore-api"` and declare a single
package-level `api.Service[S]` (or `api.Stateless`) tree anywhere in the
service's directory subtree (`framework.encore.dev/v2/api`), binding typed
handlers with `api.Handler`, `api.NoReq`, `api.NoResp`, `api.Void`, `api.Raw`,
or `api.HandleStream*` (and `api.Func*` for stateless functions). Request fields
bind with `path:"id"`, `query:"q"`, `header:"X"`, and `cookie:"c"` tags; a
request's `Validate() error` runs after decoding. Return
`&errs.Error{Code: errs.NotFound, Message: "..."}` (`framework.encore.dev/v2/errs`);
other errors become 500. Route options (`Expose`, key-value `Tags`, `Sensitive`,
`BodyLimit`, `Use`) inherit down `Service -> Group -> Route`, and subpackage
groups compose with `api.Sub`. In `main`, call `encore.Run(API.Bind(svc))` (or
attach global/targeted middleware with `srv.Use` / `srv.UseFor`). Callers use
the generated package `<service>api`.
