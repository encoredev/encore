## TypeScript

<!-- topics: api -->
### Encore API Framework

A service can declare `"type": "encore-api"` in `encore.service.json` and export
typed endpoints with `api` from `@encore.dev/framework` (installed beside
`@encore.dev/sdk`). Encore generates the entry point; `encore run` runs it with
Bun, so install Bun.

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

<!-- topics: service -->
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
loops. <!-- topics: observability -->
Log with `log.info("msg", { key })` and `log.error(err, "msg")`
(`import log from "@encore.dev/sdk/log"`); `span(name, async current => ...)`
from `tracing` records a span. `run`/`start` make Encore's OTel globals unless
already set; OTel metrics take `meterProvider()`.

<!-- topics: database clickhouse pubsub bucket redis secret config observability cron gateway auth -->
### Resources

<!-- topics: database -->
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

<!-- topics: clickhouse -->
ClickHouse (`Database` and `typed` from `storage/clickhouse`) is for analytics:

    const events = new Database("events", { migrations: "./migrations" });
    await events.insert("events", [{ id: 1, name: "signup", at: new Date() }]);
    const rows = await events.read().queryAll`SELECT name FROM events WHERE at > ${since}`;

`${value}` binds with an inferred type (integer `Int64`, `Date`
`DateTime64(6, 'UTC')`); `typed(id, "UUID")` sets one. No transactions or
sessions: pass `{ settings }` per call and batch inserts. Rows decode `Decimal`
and `Date` as strings. A failed migration leaves the version dirty; use
`IF NOT EXISTS`.

<!-- topics: pubsub -->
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

<!-- topics: redis secret config observability cron gateway auth -->
Common declarations (module-scope; import paths below are under `@encore.dev/sdk`):

| Export / path | Declaration | Use |
|---|---|---|
<!-- topics: redis -->
| `Database` / `storage/redis` | `const cache = new Database("cache")`; `{ persistent: true }` if data must not be evicted | Command groups below |
<!-- topics: secret -->
| `secret` / `config` | `const apiKey = secret("ApiKey")` | `apiKey()` returns the string; unset, it is `""` locally and throws elsewhere |
<!-- topics: config -->
| `config` / `config` | `const settings = config<Settings>("settings")` | `settings()` where used (values hot-reload); `Settings` is an interface/type |
<!-- topics: observability -->
| `Counter`, `Histogram`, `Gauge`, `CounterGroup` / `metrics` | `const reqs = new CounterGroup<{ status: number }>("requests_total")` | `reqs.with({ status: 200 }).increment()` is synchronous |
<!-- topics: cron -->
| `CronJob` / `cron` | `new CronJob("cleanup", { path: "/internal/cleanup", every: "1h", runIn: { local: true } })` | Register `POST /internal/cleanup` on the framework; `every` or `schedule` |
<!-- topics: gateway auth -->
| `Field` / `reqctx` | `export const currentUser = new Field<User>("user")` | `currentUser.get()` (or `undefined`); `currentUser.with(value, fn)`; `{ pubsub: true }` copies it onto published messages, so keep it to an id and a few claims |

<!-- topics: config secret observability -->
Config, secrets, and metrics belong to their declaring service. Pass
`{ scope: "shared" }` for an app-wide value shared only with services that use
it, or `{ scope: "global" }` for every service. Read secrets and configs inside
functions, not at module load.

<!-- topics: bucket -->
`new Bucket("files", { public: true })` from `storage/objects` uses
`await bucket.upload(key, buffer)` and `await (await bucket.download(key)).bytes()`
(or `.stream()`); catch `ObjectNotFound` for missing reads. `signedUploadUrl(key,
{ ttl })` and `signedDownloadUrl` give browser URLs; `publicUrl(key)` needs
`public: true`. <!-- topics: redis -->
Redis's `Database` exposes command groups:
`await cache.string.set(key, value)`, `cache.string.setEx(key, value, seconds)`,
`await cache.string.get(key).text()` (string or null), and
`await cache.generic.del(key)`, not another Redis client's API.

<!-- topics: database bucket pubsub observability secret -->
Use a resource only by calling its methods directly. To pass one to a helper,
pass a handle: `db.read()`/`db.write()`, `bucket.ref<Uploader>()`,
`topic.ref<Publisher<T>>()`, `metric.ref()`, or a secret's value.
`Database.named("orders")`, `Bucket.named(...)` and `Topic.named<T>(...)` bind
resources declared elsewhere.

<!-- topics: service api gateway auth -->
### Calls, gateways and frontends

<!-- topics: service api -->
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

<!-- topics: gateway auth -->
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

<!-- topics: worker testing -->
### Workers and tests

<!-- topics: worker -->
A worker (`"workers": { "fulfil": { "entry": "fulfil.ts" } }`) serves no HTTP.
Its entry imports the subscriptions it consumes (each with `worker: "fulfil"`)
and calls `await run()`, or `await start()` and a loop under
`using _ = shutdown.hold()` that stops on `shutdown.signal`; not the main server.

<!-- topics: testing -->
Add the runner adapter so tests get isolated resources: Vitest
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
