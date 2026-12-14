## Go

<!-- topics: service -->
Use the module `sdk.encore.dev/v2` and the Go version in the app's `go.mod`.
Keep `net/http` or the application's chosen router. A Go service needs no build
or run settings: Encore builds and runs the `main` package in the service
directory, or the one named by `"package"` (e.g. `"package":"./cmd/api"`). Run `gofmt`.

### Serving and shutdown

End `main` with `err := encore.Run(mux)` (`encore "sdk.encore.dev/v2"`). It
listens on the assigned address, starts subscriptions, traces requests, drains on
shutdown, and returns once shutdown completes. `encore.Run(nil)` runs a worker
(no HTTP server). Pass chi, gin,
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

<!-- topics: observability -->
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

<!-- topics: database clickhouse bucket -->
### Databases and buckets

<!-- topics: database -->
Declare Postgres (`storage/postgres`) with
`var db = postgres.NewDatabase("orders", postgres.DatabaseConfig{Migrations: "./migrations"})`.
Use `db.Exec`, `db.Query` (`defer rows.Close()`, check `rows.Err()`), and
`db.QueryRow(ctx, sql, args...).Scan(...)` with `$1`, `$2` parameters. A missing
row is `errors.Is(err, postgres.ErrNoRows)`; constraint errors are
`postgres.ErrCode(err) == sqlerr.UniqueViolation` (`storage/postgres/sqlerr`).
Transactions use `tx, err := db.Begin(ctx)`, `defer tx.Rollback()`, and
`tx.Commit()`. Never pass or alias a `*postgres.Database` (ENC0034): pass
helpers `db.Read()` or `db.Write()`.

<!-- topics: clickhouse -->
ClickHouse (`storage/clickhouse`) is for analytical data such as events:
`clickhouse.NewDatabase("events", clickhouse.DatabaseConfig{Migrations: "./migrations"})`.
Parameters are typed in the SQL and passed by name, never positionally:

    rows, err := events.Read().Query(ctx,
        "SELECT path, count() FROM views WHERE user_id = {user:UInt64} GROUP BY path",
        clickhouse.Param("user", id), clickhouse.Settings{"max_threads": 4})

Bulk-insert with `events.Insert(ctx, "views", rows)` (structs tagged
`ch:"column"`). There are no transactions.

<!-- topics: bucket -->
Declare a bucket with `objects.NewBucket("uploads", objects.BucketConfig{})`
(`storage/objects`). `uploads.Upload(ctx, key)` returns a writer: write, check
`Close()`, and call `Abort(err)` on failure. `uploads.Download(ctx, key)` returns
at once; `r.Err()` waits for the provider (missing is
`errors.Is(err, objects.ErrObjectNotFound)`); read, then close. Pass helpers `objects.BucketRef[objects.Uploader](uploads)` (or `Downloader`, ...).

<!-- topics: pubsub -->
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
`AckDeadline`, `MaxConcurrency`, `Worker`. `Filter` is CEL over `attrs`, never `Data`.
For ordering use `NewOrderedTopic[T]` and `Publish(ctx, msg, orderingKey)`.
Pass helpers `pubsub.TopicRef[pubsub.Publisher[T]](Orders)`; other services use
`pubsub.Named[T]("orders-placed")`.

<!-- topics: redis secret config cron -->
### Other resources (under `sdk.encore.dev/v2`)

| Resource / package | Package-scope declaration | Use |
|---|---|---|
<!-- topics: redis -->
| Redis / `storage/redis` | `var cache = redis.NewDatabase("cache", redis.DatabaseConfig{})` | `cache.String.Set(ctx, key, v)`; `SetEx(ctx, key, v, secs)`; `cache.String.Get(ctx, key).Text()`; `cache.Generic.Del(ctx, key)` |
<!-- topics: secret -->
| Secret / `secrets` | `var key = secrets.New[string]("ApiKey")` | `key.Value()`; unset reads `""` locally and panics when deployed |
<!-- topics: config -->
| Config / `config` | `var settings = config.New[Settings]("settings")` | `settings.Get()` (read-only); `settings.OnChange(fn)` |
<!-- topics: cron -->
| Cron / `cron` | `var cleanup = cron.NewJob("cleanup", cron.JobConfig{Path: "/internal/cleanup", Every: cron.Hour})` | `mux.HandleFunc("POST "+cleanup.Path, h)`; `encore cron trigger cleanup` |

<!-- topics: redis -->
Redis missing reads return `redis.ErrNil`; `Persistent: true` disables
eviction; helpers take `cache.Read()` or `cache.Write()`. <!-- topics: cron -->
Write `JobConfig`
values inline (`Every` must divide 24h, or set `Schedule: "0 3 * * *"`); add
`RunIn: cron.RunIn{Local: true}` to schedule under `encore run`, and
deduplicate on `r.Header.Get(cron.IdempotencyKeyHeader)`. <!-- topics: config secret observability -->
Config, secrets, and
metrics belong to their declaring service; `secrets.Config{Scope: secrets.Shared}` or
`config.Options{Scope: config.Shared}` shares one value with the services that
read it, `Global` with every service. A config field is required unless it is a
pointer, has `omitempty`, or is tagged `config:"optional"`; keys match the
`json` tag exactly. Use `config.Duration` for `"30s"` values.

<!-- topics: service api -->
### Calling services, frontends, and gateways

Call another service through `sdk.encore.dev/v2/clients` so trace and Request
Context propagate: `var billing = clients.NewServiceClient("billing")`, then
`billing.Get(ctx, "/invoices")` (also `Post`, `Put`, `Patch`, `Delete`, `Do`).
For a custom `http.Client`, set `Transport: clients.Transport(nil)`. Look up
URLs with `sdk.encore.dev/v2/env`: `env.Service("billing").URL`,
`env.Frontend("web").URL`, and `env.Gateway("api").URL` (a `*url.URL`; gateways
and frontends also have `Origins`); app metadata is `env.AppMeta()`. Pass names
as inline string literals (ENC0038). For a goroutine that
outlives the request, pass `context.WithoutCancel(ctx)`. Each service in
`"clients"` gets a package per API at `<service dir>/encore_gen/clients/<service><api>`:

    user, err := catalogopenapi.GetUser(ctx, &catalogopenapi.GetUserInput{ID: 1},
        clients.WithTimeout(time.Second))
    if clients.Code(err) == clients.NotFound { /* ... */ }

Translate a `*clients.CallError` before returning it; its code is the upstream call's.

<!-- topics: gateway auth -->
### Request Context and gateway middleware

    var CurrentUser = reqctx.NewField[User]("user", reqctx.FieldConfig{})

Declare each field once (kebab-case name); elsewhere use `reqctx.Named[User]("user")`.
Read with `u, ok := CurrentUser.Get(r.Context())`; set for downstream calls with
`ctx = CurrentUser.With(ctx, u)`. `PubSub: true` carries it to subscribers; set it
only when they need it, and keep values small (an id, a few claims);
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
Services still check `ok`: service calls skip middleware.

<!-- topics: worker testing -->
### Workers and tests

<!-- topics: worker -->
Declare a worker as `"workers": {"fulfillment": {"package": "./cmd/fulfillment"}}`
(`"instances": "one"` for a best-effort single copy). Set `Worker: "fulfillment"`
on its subscriptions; its `main` imports their package and calls `encore.Run(nil)`,
or runs a loop as above. Cron jobs can't target a worker; publish a message instead.

<!-- topics: testing -->
Start each test with `ctx := encoretest.Begin(t)` (`sdk.encore.dev/v2/encoretest`)
and pass `ctx` everywhere; it isolates resources, so `t.Parallel()` is safe.
Publishing only records messages; check `encoretest.Published(ctx, Orders)` and
run handlers with `encoretest.Deliver(ctx, SendReceipt)`. Override values with
`encoretest.SetSecret(t, key, "x")` and `encoretest.SetConfig(t, settings, v)`;
seed data with `encoretest.NewFixture` and `encoretest.WithFixture`. Unit tests
get 501 from other services; fake them with `clients.NewCallError`. Put
cross-service flows in a system test: a directory with `encore.systest.json`
(`{"lang":"go"}`) whose tests call services for real and wait with
`system.Settled(ctx)` (`encoretest/system`) before asserting.

<!-- topics: api -->
### Encore API Framework

A Go service can instead declare `"type": "encore-api"` and one package-level
`api.Service[S]` (or `api.Stateless`) tree under its directory
(`framework.encore.dev/v2/api`), binding typed handlers with `api.Handler`,
`api.NoReq`, `api.NoResp`, `api.Void`, `api.Raw`, or `api.HandleStream*` (and
`api.Func*` for stateless functions). Request fields bind with `path:"id"`,
`query:"q"`, `header:"X"`, and `cookie:"c"` tags; a request's `Validate() error`
runs after decoding. Return `&errs.Error{Code: errs.NotFound, Message: "..."}`
(`framework.encore.dev/v2/errs`); other errors become 500. Route options
(`Expose`, key-value `Tags`, `Sensitive`, `BodyLimit`, `Use`) inherit down
`Service -> Group -> Route`; subpackage groups compose with `api.Sub`.
`BodyLimit` is 2 MiB by default, raw routes too (uploads: raise it or
`api.NoBodyLimit`). An oversized `Content-Length` gets 413; else a raw handler
must reject the read's `*http.MaxBytesError`. In `main`, call
`encore.Run(API.Bind(svc))` (middleware via `srv.Use`/`srv.UseFor`). Callers use
`<service>api`.
