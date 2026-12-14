<!-- topics: service -->
# Encore Cloud SDK application development

## Application model

Encore orchestrates infrastructure for ordinary application frameworks. Preserve
an existing application's framework, routes, dependency versions, and conventions.
Use the Cloud SDK for resources. Do not replace a framework app with Encore v1's
API framework or copy v1 code from old examples (`encore.app` without `.json`,
imports from `encore.dev/...` such as `encore.dev/api`).

<!-- topics: service api gateway -->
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

<!-- topics: api gateway -->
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
if the main process has no spec; it must still listen (`encore run` waits on
it). Pub/Sub-only services use `"api": false`: workers, no main process.
<!-- topics: gateway api auth -->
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
<!-- topics: auth gateway -->
For middleware (auth, rate limits, header changes), give a service a `gateway`
section instead: same keys except `name`, named after the service, which serves
nothing else. Middleware sees only public requests the gateway routes. Pass the
authenticated user downstream in a Request Context field, which services receive
through the SDK's tracing instrumentation or `reqctx` helpers; the service that
owns a record still decides who may act on it.
<!-- topics: service gateway frontend -->
Names of services, gateways, and frontends share one namespace: lowercase
letters, digits, and hyphens.
<!-- topics: service api -->
List the services a service calls in `"clients":["billing"]` to generate typed
clients into its `encore_gen/` directory (`src/encore_gen/` in Rust);
`encore gen clients` regenerates them, and `encore run` keeps them current.
Clients cover typed specs (OpenAPI, gRPC, GraphQL, and the Encore API
framework); call an `http` prefix spec through the SDK's service client by name.

<!-- topics: worker -->
Background processes are the manifest's `workers` (the language section shows
the target key). A worker serves no HTTP but otherwise is the service, and a
subscription naming it is consumed there. Workers need no feature flag.

<!-- topics: frontend -->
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

<!-- topics: gateway -->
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

<!-- topics: database bucket clickhouse pubsub redis secret config cron observability -->
## Infrastructure and configuration

Declare resources at module/package scope with literal names and configuration
that Encore's static parser can discover. Import resource modules at startup.
<!-- topics: database clickhouse -->
Keep migrations in the configured directory (resolved relative to the file
declaring the database, without escaping that directory) using numbered SQL
migration files such as `1_create_users.up.sql`. Parameterize SQL; do not
interpolate user input.
<!-- topics: database bucket clickhouse pubsub redis secret config cron observability -->
Do not replace managed databases, buckets, or topics with process memory or files.
Use resource access references when passing resources to helpers, following the
installed SDK's API so Encore can infer permissions.

<!-- topics: pubsub -->
Pub/Sub is asynchronous and normally at-least-once. Make side effects idempotent
where required; do not assume delivery order without an ordered topic/key. Inspect
the language's message wrapper rather than treating it as the raw payload.
A subscription's max attempts count deliveries before dead-lettering; on GCP
the minimum is 5, so a lower value still retries there.
Validate untrusted inputs using the application's framework or explicit decoders;
type annotations alone do not validate incoming data.

<!-- topics: secret -->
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
<!-- topics: config -->
Config values live in `<name>.config.toml` or `.json` beside the declaring
service manifest, or beside the app manifest for shared and global config.
Overlays are `<name>.<type>.config.toml` for an environment type (`local`,
`test`, `development`, `preview`, `production`) and `<name>.@<envname>.config.toml`
for a single named environment; developer overrides use `<name>.user.config.toml`.
Use `encore config set` to change a value.
Do not edit generated `.encore/` or `encore_gen/` files.

<!-- topics: run testing -->
## Verify changes

Run the app with `encore run`; this supplies runtime configuration and provisions
local resources. Locally, a single app port (4000 by default) serves components
by name: `http://localhost:4000/<name>/<path>` (or
`http://<name>.localhost:4000/<path>`) reaches either a gateway (exposed routes
only) or a service (all endpoints, exposed or not). A service-hosted gateway is
the `<name>.localhost` form; the path form reaches its service. `/` lists them.
The app port has no authentication; keep it on loopback, as it is by default.
Use `encore debug meta --format json` to inspect discovery.
`encore check` boots a fresh instance and runs a request spec from stdin, e.g.:

    curl gateway://api/health -fsS

Each line targets `gateway://<name>/<path>` or `service://<name>/<path>` (or
`/<path>` with `--gateway`/`--service`). Status >= 400 fails unless `--no-fail`
is set. Check status, body, and side effects; curl exit 0 alone is not enough.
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

<!-- topics: run -->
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
