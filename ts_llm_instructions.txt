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

## TypeScript

### Encore API Framework

A service can declare `"type": "encore-api"` in `encore.service.json` and export
typed endpoints with `api` from `@encore.dev/framework` (installed beside
`@encore.dev/sdk`). Encore generates the entry point; `encore run` runs it with
Bun, so Bun must be installed.

    import { api, APIError, type Header, type Query, type Min } from "@encore.dev/framework";
    interface GetParams { id: number; locale?: Header<"Accept-Language">; limit?: Query<number> & Min<1> }
    export const get = api({ method: "GET", path: "/users/:id" },
      async (p: GetParams): Promise<User> => {
        const user = await find(p.id);
        if (!user) throw APIError.notFound("no such user");
        return user;
      });

Paths take `:id`, `{id}` or a trailing `*rest`. Requests are validated against
the parameter type and markers (`Cookie`, `MaxLen`, `IsEmail`, ...); invalid
input gets 400, and a thrown error other than `APIError` becomes 500.
`api.raw` takes Node's `(req, resp)`; `api.streamIn`, `api.streamOut` and
`api.streamInOut` declare WebSocket streams. `expose: true` is refused
(ENC0028): add each path to the manifest's `api.expose`. Middleware is
`export default new Service({ middlewares: [middleware(async (req, next) => next(req))] })`
in the service's `index.ts`. There are no auth handlers: authenticate in
gateway middleware and read a Request Context field. A service listing this one
in `clients` calls `await users.api.get(1)` from `./encore_gen/clients/index.js`.

### Services on their own framework

Install `@encore.dev/sdk`. Keep the app's HTTP framework, validation, error
handling, runtime, package manager, lockfile, and scripts. Start the service with
`"entry":"src/server.ts"` (run with `node`, or `"runtime":"bun"`; the release
build bundles it), `"dev":{"script":"start"}` (a `package.json` script), or
`"dev":{"cmd":["bun","run","start"]}`. Load the SDK with `import`, never
`require()` (ENC0046).

Serve an Express, `node:http`, `connectNodeAdapter`, Hono, or Elysia app with
`await run(app)` (`@encore.dev/sdk`): it listens, traces requests, starts
subscriptions, and drains on shutdown. With your own server, wrap it with
`instrumentHTTP` (`createServer(instrumentHTTP(app))` from `tracing/node`,
`instrumentHTTP(app.fetch)` from `tracing`) and `await start()` after importing
resources. Context then follows `await`, timers, and callbacks. From `shutdown`,
use `onShutdown(() => ...)` to drain the server, `waitUntil(promise)` or
`using _ = hold()` to delay shutdown for detached work, and `signal` to stop
loops. Log with `log.info("msg", { key })` and `log.error(err, "msg")`
(`import log from "@encore.dev/sdk/log"`); `span(name, async current => ...)`
from `tracing` records a span. `run`/`start` make Encore's OTel globals unless
already set; OTel metrics take `meterProvider()`.

### Resources

    import { Database } from "@encore.dev/sdk/storage/postgres";
    const db = new Database("orders", { migrations: "./migrations" });
    await db.queryRow`SELECT name FROM users WHERE id = ${id}`;
    await db.exec`INSERT INTO users (name) VALUES (${name})`;

Tagged templates bind values; do not build SQL strings from request input.
`queryRow` returns `null` for no row and throws `TooManyRowsError` for several;
`queryAll` returns an array. Use `await using tx = await db.begin()` and commit
explicitly; disposal rolls back an uncommitted transaction. Failures throw
`DatabaseError` (`err.code === ErrorCode.UniqueViolation`). For an ORM, pass
`db.connectionString` and set `migrations: { path: "./drizzle", source: "drizzle" }`
(or `"prisma"`). Query type arguments do not convert runtime values; BYTEA
arrives as `ArrayBuffer`, so use `Buffer.from(value)` before Buffer methods.

ClickHouse (`Database` and `typed` from `storage/clickhouse`) is for analytics:

    const events = new Database("events", { migrations: "./migrations" });
    await events.insert("events", [{ id: 1, name: "signup", at: new Date() }]);
    const rows = await events.read().queryAll`SELECT name FROM events WHERE at > ${since}`;

`${value}` binds with an inferred type (integer `Int64`, `Date`
`DateTime64(6, 'UTC')`); `typed(id, "UUID")` sets one. No transactions or
sessions: pass `{ settings }` per call and batch inserts. Rows decode `Decimal`
and `Date` as strings. A failed migration leaves the version dirty; use
`IF NOT EXISTS`.

Pub/Sub uses `Topic`, `OrderedTopic`, and `Subscription` from `@encore.dev/sdk/pubsub`:

    export const signups = new Topic<{ id: string }>("signups");
    await signups.publish({ id }, { region: "eu" }); // attributes optional
    export const welcome = new Subscription(signups, "welcome", {
      handler: async msg => { await sendWelcome(msg.data.id); }, // throw to retry
      retryPolicy: { minBackoff: "10s", maxBackoff: "10m", maxAttempts: 20 },
      filter: `attrs.region == "eu"`,
    });

Subscriptions start once the entry calls `run()` or `start()`; import their
modules there.
`msg.data` is decoded JSON (`rawData` holds bytes). Use `decode` for runtime
validation, or `encoding: "raw"` for bytes. After `maxAttempts` deliveries
(1-100, default 100) a message is dead-lettered. `filter` is a CEL subset (`==`,
`!=`, `in [...]`, `.startsWith()`, `has()`, `&&`, `||`, `!`), not the older
`and`/`not` syntax. `worker: "name"` hands the subscription to a worker.
`OrderedTopic.publish(msg, key)` needs a non-empty key; `publishBatch` takes up
to 1000 messages. Write options as `key: value`; the parser rejects shorthand
(`{ handler }`) and methods (`decode(data) { ... }`). Await publishing and
other async calls.

Common declarations (module-scope; import paths below are under `@encore.dev/sdk`):

| Export / path | Declaration | Use |
|---|---|---|
| `Database` / `storage/redis` | `const cache = new Database("cache")`; `{ persistent: true }` if data must not be evicted | Command groups below |
| `secret` / `config` | `const apiKey = secret("ApiKey")` | `apiKey()` returns the string; unset, it is `""` locally and throws elsewhere |
| `config` / `config` | `const settings = config<Settings>("settings")` | `settings()` where used (values hot-reload); `Settings` is an interface/type |
| `Counter`, `Histogram`, `Gauge`, `CounterGroup` / `metrics` | `const reqs = new CounterGroup<{ status: number }>("requests_total")` | `reqs.with({ status: 200 }).increment()` is synchronous |
| `CronJob` / `cron` | `new CronJob("cleanup", { path: "/internal/cleanup", every: "1h", runIn: { local: true } })` | Register `POST /internal/cleanup` on the framework; `every` or `schedule` |
| `Field` / `reqctx` | `export const currentUser = new Field<User>("user")` | `currentUser.get()` (or `undefined`); `currentUser.with(value, fn)`; `{ pubsub: true }` copies it onto published messages, so keep it to an id and a few claims |

Config, secrets, and metrics belong to their declaring service. Pass
`{ scope: "shared" }` for an app-wide value shared only with services that use
it, or `{ scope: "global" }` for every service. Read secrets and configs inside
functions, not at module load.

`new Bucket("files", { public: true })` from `storage/objects` uses
`await bucket.upload(key, buffer)` and `await (await bucket.download(key)).bytes()`
(or `.stream()`); catch `ObjectNotFound` for missing reads. `signedUploadUrl(key,
{ ttl })` and `signedDownloadUrl` give browser URLs; `publicUrl(key)` needs
`public: true`. Redis's `Database` exposes command groups:
`await cache.string.set(key, value)`, `cache.string.setEx(key, value, seconds)`,
`await cache.string.get(key).text()` (string or null), and
`await cache.generic.del(key)`, not another Redis client's API.

Use a resource only by calling its methods directly. To pass one to a helper,
pass a handle: `db.read()`/`db.write()`, `bucket.ref<Uploader>()`,
`topic.ref<Publisher<T>>()`, `metric.ref()`, or a secret's value.
`Database.named("orders")`, `Bucket.named(...)` and `Topic.named<T>(...)` bind
resources declared elsewhere.

### Calls, gateways and frontends

Call other services through `@encore.dev/sdk/clients`, not a plain `fetch`, so
trace and Request Context propagate. Pass a string literal directly to
`serviceClient` inside a service (ENC0038):
`const billing = serviceClient("billing")`, then
`await billing.fetch("/invoices")`. Each service listed in `clients` gets typed
clients in `encore_gen/clients/`, one module per API entry:

    import { catalog } from "./encore_gen/clients/index.js";
    const user = await catalog.openapi.getUser(1);

A failed generated call throws `CallError` (`err.code === "not_found"`);
`unlessNotFound(call)` returns `undefined` instead. gRPC clients need
`@bufbuild/protobuf`, `@connectrpc/connect`, and `@connectrpc/connect-node`;
messages are protobuf-es schemas in `encore_gen/protos/<proto path>_pb.ts`.
`gateway("api")` and `frontend("web")` from `@encore.dev/sdk/env` describe a
gateway or frontend (`name`, `url`, `origins`); their `url` is the public base
URL for callbacks and links. `service("billing").url` is a service's internal
base URL.

A service whose manifest has a `"gateway": {}` section hosts a gateway with
middleware and serves nothing else:

    import * as gateway from "@encore.dev/sdk/gateway";
    class Auth implements gateway.Middleware {
      match = gateway.match.pathPrefix("/api");
      async onRequest(req: gateway.Request) {
        const user = await verify(req.header("authorization"), req.signal);
        if (!user) return gateway.reject(gateway.ErrCode.Unauthenticated, "invalid token");
        req.set(currentUser, user); // Request Context for downstream services
      }
    }
    await gateway.serve(new Auth());

Middleware sees only public requests the gateway routes, not service calls or
Pub/Sub; set `onError: "failOpen"` only on non-critical middleware.

### Workers and tests

A worker (`"workers": { "fulfil": { "entry": "fulfil.ts" } }`) serves no HTTP.
Its entry imports the subscriptions it consumes (each with `worker: "fulfil"`)
and calls `await run()`, or `await start()` and a loop under
`using _ = shutdown.hold()` that stops on `shutdown.signal`; not the main server.

Add the runner adapter so each test gets isolated resources: Vitest
`test.setupFiles: ["@encore.dev/sdk/testing/vitest"]`, Jest `setupFilesAfterEnv`
or Bun `[test] preload` with `testing/jest` or `testing/bun`, or
`import "@encore.dev/sdk/testing/node"` atop each `node:test` file. Using a
resource at module load or in `beforeAll` throws; seed in the test, in
`beforeEach`, or with a fixture. From `@encore.dev/sdk/testing`:

    useFixture(fixture("users.seeded", async () => { await db.exec`...`; })); // file or describe scope
    test("signup", async () => {
      await signups.publish({ id: "u1" }, { region: "eu" });
      expect(published(signups)).toHaveLength(1); // recorded, not delivered
      expect(await deliver(welcome)).toBe(1);     // runs the handler
      setSecret(apiKey, "test"); setConfig(settings, { ... }); // this test only
    });

Wrap concurrent tests in `scoped(fn)`. Other services are not running in a
service test (calls get 501), so mock them. A directory with
`encore.systest.json` holds system tests against the whole app: call services
with `serviceClient(...)`, then `await system.settled()` before asserting.
