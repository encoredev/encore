## Python

<!-- topics: service -->
The distribution is `encore-dev`; imports use `encore`. Keep FastAPI, Django,
Flask, or the application's existing framework. Respect `pyproject.toml` and the
lockfile. The service manifest uses `"lang":"python"`. Without a `module`
setting, Encore runs `main.py` (else `app.py`) from the service directory using
the tool matching the local lockfile (`uv.lock` runs `uv sync` followed by
`uv run --no-sync main.py`; Poetry, Pipenv, and PDM run similarly without
installing packages; with no lockfile, `python3` is used). Set
`"module":"app.server"` to run `python -m app.server` instead. If the lockfile
lives in a parent directory, configure an explicit command for `encore run`:

    "dev": {"cmd": ["uv", "run", "python", "main.py"]}

This command also runs from the service directory; `dev.cmd` is a list of
arguments, and there is no `run` or `dev.command` field. Verify the actual HTTP
response after startup; discovering a service does not prove its Python imports
succeed. Run scripts that import app modules (seeds, `manage.py migrate`)
through Encore: `encore exec uv run python seed.py`.

<!-- topics: database bucket clickhouse pubsub redis secret config cron observability -->
Declare resources at module scope, assigned to a variable, with literal
arguments. Bind another service's resource by name at module scope
(`postgres.Database.named("orders")`, likewise `objects.Bucket`,
`redis.Database`, `pubsub.Topic`); do not import another service's modules.

<!-- topics: database bucket -->
    from encore.storage import postgres, objects
    db = postgres.Database("orders", migrations="./migrations")
    uploads = objects.Bucket("uploads")

<!-- topics: database -->
Query with `await db.query("SELECT name FROM users WHERE id = $1", user_id).one()`
(raising `postgres.NoRowsError` if no row is found), `.first()` for an optional
row, or `.all()`; rows are dicts. Writes use `await db.exec(sql, *params)`.
Transactions use `async with db.begin() as tx:` and commit on a clean exit.
`postgres.DatabaseError` exposes `.code`, e.g. `postgres.ErrorCode.UNIQUE_VIOLATION`.
Cursors are single-consumption; to stop early, iterate inside
`async with db.query(...) as rows:`. For Django, omit `migrations` and set
`DATABASES = {"default": encore_db(db.write())}` (`from encore.django import
database as encore_db`); other ORMs use `db.write().connection_string`.

<!-- topics: bucket -->
For object storage, upload with `await uploads.upload(name, data)`. Download with
`d = await uploads.download(name)` (`last=n` reads the last `n` bytes), then
`await d.read()` or `async for chunk in d`. Pass `d.revision` to
`uploads.upload_if_match(name, data, d.revision)` for conditional writes.
Missing objects raise `objects.ObjectNotFound`; translate SDK errors to HTTP
responses. Pass helpers `db.read()`, `db.write()`, or
`uploads.ref(objects.Downloader)`, never the declaration or a method value such
as `db.query` (ENC0034).

<!-- topics: clickhouse -->
ClickHouse: `events = clickhouse.Database("events", migrations="./migrations")`
(`encore.storage`). Parameters are named and typed in SQL, passed as a dict:
`await events.query("SELECT * FROM e WHERE id = {id:UInt64}", {"id": 5}).all()`;
also `exec(sql, params)` and `insert("e", [{"id": 5}])`. Pass `settings={...}`
per call (no transactions; `SET` does not persist). `events.read()` refuses
writes; schema changes belong in migrations or `events.admin()`. Wrap a JSON
column's dict in `clickhouse.Typed(value, "JSON")`.

<!-- topics: pubsub -->
Use `encore.pubsub.Topic` (or `OrderedTopic`, whose `publish` requires
`ordering_key=`), `Subscription`, and `Message`. A payload is a JSON value,
bytes, or a top-level Pydantic v2 model (validated on decode); dataclasses raise
`TypeError`. Give topics and subscriptions the type argument; it selects the
decoder. Assign the subscription at module scope and import its module before
startup. A handler that raises is retried:

    events = pubsub.Topic[Event]("events")
    async def handle_event(message: pubsub.Message[Event]) -> None: ...
    process = pubsub.Subscription[Event](events, "process", handler=handle_event,
        max_attempts=10, ack_deadline="60s", filter='attrs.region == "eu"')

Publish with `await events.publish(event, attributes={"region": "eu"})`.
`Message` has `data`, `attributes`, `id`, and `delivery_attempt` (from 1).
Options are keyword-only literals: `ack_deadline`, `message_retention`,
`min_backoff`, `max_backoff` (durations), `max_attempts` (1-100 deliveries
including the first, then dead-lettered; there is no `max_retries`),
`max_concurrency`, `worker`, and `filter` (CEL over `attrs`: `==`, `!=`,
`in [...]`, `.startsWith("x")`, `has(attrs.k)`, `&&`, `||`, `!`).

<!-- topics: service -->
Serve an ASGI app (FastAPI, Starlette, Django's ASGI app) with `encore.run(app)`
under `if __name__ == "__main__":`; wrap Flask with
`encore.run(a2wsgi.WSGIMiddleware(app))`. A worker (no HTTP) calls
`encore.run()`. This binds `ENCORE_LISTEN_ADDR`, runs the lifespan, starts
subscriptions, traces requests, and drains on shutdown. It does not serve
WebSockets; for those, keep your own server (such as Uvicorn) bound to
`ENCORE_LISTEN_ADDR`. With your own server, add `asgi.Middleware` (`from
encore.server import asgi`; `wsgi.Middleware` for WSGI) for tracing and Request
Context, and `await encore.start()` in the async startup hook (FastAPI: in
lifespan before `yield`) after importing resource modules; importing the SDK
starts no consumers. Once your server has finished its requests, while that loop still runs, await
`encore.shutdown.finish()` (FastAPI: in a
`finally` after `yield`, which Uvicorn runs after draining requests). Disable framework reloaders. Importing the SDK
initializes its native runtime, so launch through Encore and never fork after
import (Gunicorn `--preload`).

<!-- topics: worker -->
A manifest worker `"workers":{"indexer":{"module":"jobs.indexer"}}` runs
`python -m jobs.indexer`. A `Subscription(..., worker="indexer")` is consumed
only by that worker, which imports the subscription's module and calls
`encore.run()`. A worker with its own loop awaits `encore.start()`; on SIGTERM
(its own handler) it calls `shutdown.begin(cooperative=True)`, finishes, and
awaits `shutdown.finish()`.

<!-- topics: redis secret config observability cron service -->
Common declarations and operations (at module scope):

| Import | Declaration | Use |
|---|---|---|
<!-- topics: redis -->
| `from encore.storage import redis` | `cache = redis.Database("cache")` (`persistent=True` to avoid eviction) | `await cache.string.set(key, data, ex=60)`; `await cache.string.get(key)` returns bytes or None (`get[str](key)` decodes); `await cache.generic.delete(key)` |
<!-- topics: secret -->
| `from encore.secrets import Secret` | `api_key = Secret[str]("ApiKey", description="...")` | `api_key.value` is a str: `""` if unset locally (`encore run`, `encore test`), `KeyError` if unset when deployed. The constructor requires `[str]`. `scope="shared"` creates an app-wide value shared only with services that read it; `scope="global"` exposes it to every service. Another service binds a shared secret with `Secret[str].named("ApiKey")` |
<!-- topics: config -->
| `from encore.config import Config` | `settings = Config[Settings]("settings")` | `settings.value` is the latest snapshot; `Settings` can be a dataclass |
<!-- topics: observability -->
| `from encore import metrics` | `orders = metrics.Counter("orders_placed")`; also `UpDownCounter`, `Gauge`, `Histogram`, and groups such as `CounterGroup[Labels]` | Synchronous: `increment()`, `add(n)`, `set(v)`, `record(v)`; groups use `.with_labels(Labels(...))` (a dataclass or TypedDict with `str`, `int`, or `bool` values) |
<!-- topics: cron -->
| `from encore import cron` | `cleanup = cron.Job("cleanup", path="/internal/cleanup", every="1h")` (or `schedule="0 4 * * *"`; `run_in={"local": True}` runs it on schedule locally) | Register `POST cleanup.path` on the framework; dedupe on the `cron.IDEMPOTENCY_KEY_HEADER` request header |
<!-- topics: service -->
| `from encore import env` | none | `env.service("orders")`, `env.gateway("api")`, `env.frontend("web")` return the component in this environment, its base URL as `.url` (string literal name, ENC0038); `env.app_meta()` has the app and environment |

<!-- topics: config secret observability -->
Config, secrets, and metrics belong to their declaring service by default. <!-- topics: service api -->
Call
another service with an `encore.clients` adapter (`httpx`, `requests`,
`aiohttp`, `niquests`; install e.g. `encore-dev[httpx]`), not a plain client,
so trace and Request Context propagate. Pass the name as a string literal (ENC0038):

    from encore.clients import httpx as clients
    billing = clients.service_client("billing")
    response = await billing.get("/invoices")

For each service in `clients`, Encore generates `encore_gen/clients/<service>/`
with one module of async functions per API: `from encore_gen.clients import
catalog`, `await catalog.openapi.get_product("x")`; failures raise
`encore.clients.CallError` with `.code` (`encore.errs.ErrCode`).
`asyncio` tasks and `asyncio.to_thread` carry trace and Request Context; a
`threading.Thread` or executor needs `contextvars.copy_context().run(fn)`.

<!-- topics: gateway auth -->
A service with `"gateway":{}` in its manifest (and no ASGI app) hosts gateway
middleware that can authenticate and set Request Context fields:

    current_user = reqctx.Field[User]("user")  # from encore import gateway, reqctx
                                               # from encore.errs import ErrCode
    class Auth(gateway.Middleware):            # from encore.gateway import match
        match = match.path_prefix("/api")
        async def on_request(self, req: gateway.Request) -> None:
            user = await verify(req.header("authorization"))
            if user is None:
                raise gateway.reject(ErrCode.UNAUTHENTICATED, "invalid token")
            req.set(current_user, user)

Its entry point awaits `encore.start()` then `gateway.serve(Auth())` under
`asyncio.run`. Other services bind `current_user = reqctx.Field[User].named("user")` at
module scope and read `current_user.get()` (None if unset). Middleware sees only public routed requests; keep auth fail-closed.

<!-- topics: testing -->
`encore test` runs pytest through each Python service's package manager, so
each needs `pytest` as a dev dependency (and `pytest-asyncio` with
`asyncio_mode = "auto"`). Each test gets its own migrated database, bucket
prefix, Redis namespace, and Pub/Sub recording; use resources inside tests, not
at import or in session- or module-scoped fixtures. Seed with a fixture:

    from encore import testing
    SEEDED = testing.Fixture("users.seeded", setup=seed)  # snapshotted once
    @pytest.mark.encore(fixture=SEEDED)
    async def test_order_sends_receipt() -> None:
        await place_order("ada")
        [message] = testing.published(events)            # recorded, not delivered
        assert await testing.deliver(process) == 1        # runs the handler

Override per test with `testing.set_secret(api_key, "x")` and
`testing.set_config(settings, Settings(...))`. Other services are not started;
calls to them return 501, so mock them. A directory with `encore.systest.json`
(`{"lang":"python"}`) is a system test suite: services start on demand, subscriptions run, and
`await encore.testing.system.settled()` waits for triggered work.
<!-- topics: observability -->
Use the project's lint, typecheck, and test tools. Keep blocking work off async
handlers. Log with `encore.logs.info("placed", order_id=id)` (keywords become
fields) or `encore.logs.StructuredLogHandler()`; trace with `encore.tracing.span`.
`run`/`start()` make Encore's tracer provider OTel's global unless already set
and add Request Context extraction to its propagator.
