# Encore SDK Core — C ABI

`encore_sdk_core` exposes its infrastructure integrations — **secrets, SQL
databases, Pub/Sub, caches, object storage, metrics, spans, and runtime log
lines** — as a C ABI so they can be driven from any language with a C FFI.
The immediate consumer is the Go SDK (`sdk/go`), which links the library via
cgo and uses it to back its infrastructure providers (which currently ship as
no-op stubs).

The C surface lives in [`src/ffi`](src/ffi) and is reflected into the generated
header [`include/encore_sdk_core.h`](include/encore_sdk_core.h). Each module in
`src/ffi` maps to one integration; this document is the integration guide.

## Building

The C ABI is gated behind the `ffi` Cargo feature, which both compiles
`src/ffi` and regenerates the header (via cbindgen) during the build. The
crate's manifest declares only its rlib, which the Rust, TypeScript and Python
SDKs depend on; the C-linkable static library is built on its own:

```sh
cargo rustc -p encore-sdk-core --lib --crate-type staticlib --release
```

This produces `libencore_sdk_core.a` under `target/<triple>/<profile>/` (on
Windows built for `x86_64-pc-windows-gnu`, the toolchain cgo links with). The
Go SDK links the [gateway variant](#the-gateway-variant), which holds all of
it, and which `cargo xtask build-go-runtime` builds and stages in `sdk/go`.

It is built apart from the rlib because an invocation that builds the rlib
too embeds LLVM bitcode in the objects the static library is made of, which
no Go link uses and the go command refuses in an archive in the module cache
or the working directory. `build-go-runtime` also removes the
bitcode of the toolchain's precompiled `compiler_builtins` from the staged
archive.

The header is regenerated into `include/encore_sdk_core.h` on every `ffi`
build. It is committed so consumers don't need a Rust toolchain to compile
against the ABI; treat it as generated and never edit it by hand.

### The gateway variant

A gateway program — a service hosting a gateway — needs a variant of the
library with the Gateway Core in it, built by its own crate,
`crates/encore_sdk_core_gateway`, so that the plain library takes none of its
features:

```sh
cargo rustc -p encore-sdk-core-gateway --lib --crate-type staticlib   # libencore_sdk_core_gateway.a
```

It exports every function of the plain library as well, so a program links
it alone, and the gateway shares the program's runtime, Tokio pool and
graceful shutdown. Every Go program links it, gateway or not: the linker
leaves out the Gateway Core a service never calls. `cargo xtask
build-go-runtime` builds it and stages it in `sdk/go`:

```sh
cargo xtask build-go-runtime            # debug
cargo xtask build-go-runtime --release
```

Its own functions, `encore_gateway_*`, are declared in
`crates/encore_sdk_core_gateway/include/encore_sdk_core_gateway.h`, which
includes this header. See [Gateway Middleware](#gateway-middleware).

## ABI conventions

These rules are uniform across the whole surface. They are also documented on
each function in the header.

### Status codes

Fallible functions return `EncoreStatus` (an `int`):

| Code | Meaning |
| --- | --- |
| `ENCORE_OK` (0) | Success. |
| `ENCORE_ERR` (-1) | Failure; `out_err` (if non-NULL) holds an owned error string. |
| `ENCORE_PENDING` (-2) | An asynchronous call started; it reports its status through its `EncoreCompletion`. |
| `ENCORE_REDIS_ERROR_REPLY` (1) | Redis command: the server rejected it; `out_err` holds its message. |
| `ENCORE_REDIS_ABORTED` (2) | Transaction on a connection: a watched key changed, so it did not run. |
| `ENCORE_REDIS_CLOSED` (3) | Redis subscription: closed, no more messages. |
| `ENCORE_OBJECT_NOT_FOUND` (1) | Object op: object absent. Not an error. |
| `ENCORE_OBJECT_PRECONDITION_FAILED` (2) | Object op: precondition not met. Not an error. |

Constructors that return a pointer signal failure by returning `NULL` (and
setting `out_err`).

### Error reporting

Errors are returned through an `out_err: char**` out-parameter, **never** through
global or thread-local state. A cgo call may be scheduled onto any OS thread and
Go may run the call and a follow-up on different threads, so thread-local error
state would be unsound. On `ENCORE_ERR`, if `out_err` is non-NULL it is set to an
owned, NUL-terminated string; release it with `encore_string_free`.

```c
char *err = NULL;
EncoreBuf value;
int rc = encore_secret_get(rt, "MyKey", &value, &err);
if (rc == ENCORE_ERR) {
    fprintf(stderr, "encore: %s\n", err);
    encore_string_free(err);
    return;
}
// use value.data[0..value.len] ...
encore_buf_free(value);
```

### Ownership & memory

* Everything the library **returns** is owned by the caller and freed with the
  matching function: `encore_string_free` (for `char*`), `encore_buf_free`
  (`EncoreBuf`), `encore_object_attrs_free`, `encore_list_entry_free`, and the
  per-handle `*_free` functions.
* Everything the caller **passes in** (pointers, byte ranges, C strings) is
  borrowed only for the duration of the call; the library copies anything it
  retains. It is always safe to free your inputs as soon as the call returns.
* `EncoreBuf { data, len, cap }` holds raw bytes (not NUL-terminated; may
  contain interior NULs). A zeroed buffer is "empty".
* Handles (`EncoreRuntime`, `EncoreCacheClient`, `EncoreBucket`,
  `EncoreUploader`, `EncoreDownloader`, `EncoreObjectLister`) are opaque
  pointers. Passing `NULL` where a handle is required returns `ENCORE_ERR`
  rather than crashing.

### Threading & the async bridge

The runtime owns a multi-threaded Tokio runtime internally. Blocking functions
(everything that performs I/O — cache ops, object transfers, publish, …)
schedule the work onto that pool and block the **calling** thread until it
finishes. They are safe to call concurrently from many threads and safe to call
from a thread that is *not* itself inside the runtime's async context (which is
always true for a cgo caller; a subscription callback, which runs on one of the
runtime's own threads, must not block, see below). Handles are safe to share
across threads.

A blocked call holds its thread until the network answers, and a cgo caller
cannot give it back: Go runs the call on an OS thread of its own, so a Go
service with a thousand queries in flight would hold a thousand threads. So
the calls that wait on the network or for news take an `EncoreCompletion`
last:

- SQL: `encore_postgres_run`, `_prepare`, `_query`, `_exec`, `_rows_next`,
  `_begin`, `_commit`, `_rollback`.
- Redis: `encore_cache_execute`, `_execute_each`, `_acquire`, `_subscribe`,
  `_subscription_next`, and on a connection `encore_cache_conn_execute`,
  `_conn_execute_each`, `_conn_watch`, `_conn_unwatch`.
- Pub/Sub: `encore_pubsub_publish`, `_publish_batch` (whose `out_ids` and
  `out_errs` are out parameters too).
- Object storage: `encore_objects_exists`, `_attrs`, `_delete`,
  `_update_attrs`, `_extend_retention`, `_signed_upload_url`,
  `_signed_download_url`, `_uploader_write`, `_uploader_complete`,
  `_download_open`, `_lister_next`, `_version_lister_next`, and
  `_downloader_next`, which hands over each chunk as the transfer produced it
  rather than copying into the caller's memory as `_downloader_read` does.
- ClickHouse: `encore_clickhouse_query`, `_rows_next`, `_exec`, `_insert`.
- Config: `encore_config_wait`.

Shutdown's waits still block: a process makes them once.

Zeroed, the call blocks as above. With a `complete` function, it returns at
once: `ENCORE_PENDING` if it started, and it then
calls `complete(user_data, status)` from a runtime thread once it has written
its out parameters, which must therefore be memory the library may write
after the call returns (C memory, for cgo). Any other status is its result,
and `complete` is not called: a call that need not wait (its connection
idle, its answer already known, an argument refused) finishes on the calling
thread, before it returns. One that must starts there: a SQL query is written
to its connection's socket by the calling thread, and no thread of the
runtime's wakes for the call until its answer arrives. `complete` runs exactly
once, also when the call panics or the runtime shuts down first (with
`ENCORE_ERR`), and must return promptly: wake whatever waits, no more.

```c
static void done(void *user_data, int status) { /* wake the waiter with status */ }

Outs *outs = calloc(1, sizeof *outs);   // outlives the call
EncoreCompletion c = { .complete = done, .user_data = outs };
int rc = encore_cache_execute(client, NULL, cmd, cmd_len, NULL, &outs->reply, &outs->err, c);
if (rc != ENCORE_PENDING) { /* finished: rc is its status */ }
```

The Go SDK calls them this way (`sdkcore/async.go`): each call writes to a
reused C cell, and the goroutine waits on a channel the callback sends to,
holding no thread.

## Lifecycle

```c
// Option A: configure explicitly from a serialized protobuf.
//   runtime_config = encore.runtime.v1.RuntimeConfig
char *err = NULL;
EncoreRuntime *rt = encore_runtime_new_from_config(cfg_bytes, cfg_len, &err);

// Option B: read the standard Encore environment variables.
EncoreRuntime *rt = encore_runtime_new_from_env(&err);

if (rt == NULL) { /* handle err, free it */ }

// ... use the runtime ...

// On SIGTERM / SIGINT (host-driven): the runtime owns the deadline, drains
// Pub/Sub, closes the infrastructure and flushes observability.
encore_shutdown_begin(rt, cooperative, &err);
// ... drain the app's own work, until ENCORE_SHUTDOWN_CLEANUP at the latest ...
encore_shutdown_mark_application_drained(rt);
int code;
encore_shutdown_wait(rt, ENCORE_SHUTDOWN_COMPLETED, &code, &err);
// ENCORE_SHUTDOWN_RESULT_SUCCESS, _TIMEOUT or _FAILED, should the host care
// which; `code` is what to exit with.
uint8_t result = encore_shutdown_result(rt);
exit(code);
```

`encore_shutdown_force_cleanup` stops waiting for whatever is still draining
and proceeds to cleanup, for a host that can wait no longer: on a second
signal, say, or ahead of a deadline of its own.

Windows has no SIGTERM: the daemon asks a process to stop by setting an event
(`ENCORE_STOP_EVENT`), and Ctrl-Break only when it isn't listened for. A host
with its own signal handling waits for that request on a thread of its own,
and takes it as it takes SIGTERM:

```c
// On a thread of its own. Returns at once with requested == 0 when there is
// nothing to wait for (on Unix, or when not started by the daemon).
int requested;
if (encore_stop_requested_wait(&requested, &err) == ENCORE_OK && requested) {
    // ...begin the shutdown as on SIGTERM...
}
```

`encore_runtime_run_blocking` is also available: it blocks until a shutdown
signal, drains, flushes, and calls `exit(0)`. Hosts with their own signal
handling (like the Go SDK) drive the shutdown with the `encore_shutdown_*`
functions instead.

The Go SDK uses Option B: under `encore test` and `encore exec` the
configuration reaches the core over the daemon's orchestration stream, never
the environment, so the core is the only side that has it.

## Integrations

### Application metadata

```c
EncoreBuf md;
int rc = encore_app_meta_json(rt, &md, &err);         // ENCORE_OK / ENCORE_ERR
// md.data / md.len is a JSON document (not NUL-terminated).
encore_buf_free(md);
```

Metadata about the running application: its id and slug, the environment, the
build, and the deployment. The payload is
the serde encoding of `crate::meta::AppMeta` — snake_case fields,
`environment.type` / `environment.cloud` as lowercase strings, and
`deploy.deploy_time` as an RFC 3339 timestamp.

JSON rather than a mirrored tree of C structs: the document is small, nested, and
read once per process, so a single buffer beats a dozen types with their own
ownership rules.

The gateways and frontends the service is given are looked up by name rather
than listed in the metadata. `encore_components_json` writes them the same way,
as the serde encoding of `crate::meta::Components` (`{"gateways": {...},
"frontends": {...}}`, each keyed by name), for the host to decode once:

```c
EncoreBuf comps;
int rc = encore_components_json(rt, &comps, &err);   // ENCORE_OK / ENCORE_ERR
encore_buf_free(comps);
```

Hosts should prefer this over decoding the runtime config themselves. Under
`encore test` and `encore exec` the config arrives from the daemon over the
orchestration stream and is never placed in the environment, so the core is the
only side that holds the *effective* configuration.

### API routes

```c
EncoreBuf routes;
int rc = encore_api_routes_json(rt, &routes, &err);   // ENCORE_OK / ENCORE_ERR
// routes.data / routes.len is a JSON array (not NUL-terminated).
encore_buf_free(routes);
```

The routes of the services the process serves, which the API framework binds
its handlers by (parser ADR 0023): each the serde encoding of
`crate::runtime_config::ApiRoute`, `{"service", "path", "methods", "endpoint",
"handler", "sensitive"}`. `path` is matchit syntax, `methods` uppercase (empty:
every method), and `handler` the `<import path>.<Type>.<Method>` serving an API
framework endpoint, empty for any other.

### Secrets

```c
EncoreBuf v;
int rc = encore_secret_get(rt, "ApiKey", &v, &err);   // ENCORE_OK / ENCORE_SECRET_NOT_SET / ENCORE_ERR
if (rc == ENCORE_OK) encore_buf_free(v);
```

`ENCORE_SECRET_NOT_SET` says the service is given no value of the secret and
the app runs locally, where a secret lacks one until it is set: an SDK reads
it as the zero value, like one set empty. Neither `v` nor `err` is set then.
Anywhere else a secret with no value is `ENCORE_ERR`, `secret "ApiKey" is not
set`.

### SQL databases

Queries run on the runtime's connection pools, which record their spans. A
host encodes a query's parameters for the types the server expects, which it
learns from the statement's description. So a query takes two calls the first
time, as the extended query protocol does: prepare it, then run it with the
encoded parameters. From then on the host knows the types, and
`encore_postgres_run` prepares, runs and reads the first rows in one call,
given parameters encoded for them; should the statement's parameters have
other types by then, it returns the statement prepared and described
(`ENCORE_POSTGRES_DESCRIBED`), to run as the first time. A connection keeps
the statements prepared on it (512 of them), so preparing a query it ran
before costs no round trip; a schema change, or a statement that changes the
session, makes the pool's connections forget theirs. Values cross as PostgreSQL encodes them on the wire — results in the binary
format, parameters in the format the host chose for each — so a host decodes
them with its own PostgreSQL type library (the Go SDK uses pgx's `pgtype`).
The encodings are documented in `src/ffi/postgres.rs`.

```c
EncorePostgresDb *db = encore_postgres_open(rt, "mydb", &err);   // once

EncorePostgresStmt *stmt; EncoreBuf desc, server_err;
int rc = encore_postgres_prepare(db, NULL, ENCORE_POSTGRES_ACCESS_READ_WRITE,
                                 parent_ctx, cancel, query, query_len,
                                 &stmt, &desc, &server_err, &err, block);
// desc: the parameters' and columns' type OIDs; encode the parameters for them.
EncorePostgresRows *rows;
rc = encore_postgres_query(stmt, cancel, params, params_len, &rows, &server_err, &err, block);
for (bool done = false; !done;) {
    EncoreBuf batch; uint64_t affected;
    rc = encore_postgres_rows_next(rows, cancel, &batch, &done, &affected, &server_err, &err, block);
    // decode batch's rows, then encore_buf_free(batch)
}
encore_postgres_rows_free(rows);

// The next time, with the parameter types from desc: one call.
rc = encore_postgres_run(db, NULL, ENCORE_POSTGRES_ACCESS_READ_WRITE, parent_ctx, cancel,
                         query, query_len, true, param_oids, nparams, params, params_len,
                         false /* exec */, &stmt, &desc, &rows, &batch, &done, &affected,
                         &server_err, &err, block);
// ENCORE_OK: desc, the first batch, and rows to read on unless done.
// ENCORE_POSTGRES_DESCRIBED: stmt and desc, as encore_postgres_prepare gives.
```

(`block` is a zeroed `EncoreCompletion`: see [Threading](#threading--the-async-bridge).)

`ENCORE_POSTGRES_SERVER_ERROR` carries the server's error, fields and all;
`ENCORE_POSTGRES_UNAVAILABLE` and `ENCORE_POSTGRES_CANCELED` say the database
could not be reached, or the call's cancel handle (`encore_postgres_cancel_new`,
`encore_postgres_cancel` from another thread) ended it. Transactions are
`encore_postgres_begin` / `_commit` / `_rollback`, and `encore_postgres_prepare`
takes the transaction instead of the pool. `encore_postgres_begin` takes an
`ENCORE_POSTGRES_ISOLATION_*` level and `ENCORE_POSTGRES_TX_*` flags
(`READ_ONLY`, `DEFERRABLE`, …).

A statement or transaction run on the pool says what the handle running it may
do: `ENCORE_POSTGRES_ACCESS_READ_WRITE`, `_READ` or `_READ_PRIMARY`. A read one
runs on the database's read-only pool if its runtime config has one (on a read
replica, for `_READ`), and otherwise on a connection of the database's pool
made read-only, so its writes fail with SQLSTATE 25006 and its transactions are
read-only. One pool serves every access: a connection is switched between
read-only and read-write as handles take it, a round trip only when its mode
changes.

For a client of its own, a host connects to the runtime's local PostgreSQL
proxy, with any ordinary PostgreSQL driver, through the connection string for
the handle's access. The proxy listens on a Unix socket, in a directory only
the process's user may enter, which the string names in its `host` parameter
(its host left empty): a round trip over it costs a fraction of one over
loopback TCP, and the proxy is one on every query. On Windows, or should the
socket fail to open, it listens on loopback TCP instead. The proxy connects a read one as the handle's statements
run: through the read-only pool's role and server if they would run on that
pool, and otherwise to the primary; either way its session is read-only
(`default_transaction_read_only` is on), which SQL on it may turn off.

```c
char *conn = NULL;
encore_postgres_proxy_conn_string(rt, "mydb", ENCORE_POSTGRES_ACCESS_READ, &conn, &err);
// e.g. postgresql://encore_read:...@/mydb?host=/tmp/encore-pg-123-ab12cd34&sslmode=disable
// (a Unix socket's directory; on Windows postgresql://encore_read:...@127.0.0.1:54321/mydb?sslmode=disable)
encore_string_free(conn);
```

### ClickHouse databases

Each call is one request over ClickHouse's HTTP interface, made as the user
of the access level it names (`ENCORE_CLICKHOUSE_ACCESS_READ`, `_WRITE`,
`_ADMIN`); the runtime records its span. Values cross as tagged `Value`s:
the host encodes parameters and inserted rows, and decodes rows. The
encodings are documented in `src/ffi/clickhouse.rs`. Parameters are bound on
the server (`{name:Type}` in the SQL), and a value is fitted to the type the
SQL declares for it first: a timestamp for a `Date` parameter is its UTC date.

```c
EncoreClickHouseDb *db = encore_clickhouse_open(rt, "events", &err);   // once

EncoreClickHouseRows *rows; EncoreBuf cols, server_err;
int rc = encore_clickhouse_query(db, ENCORE_CLICKHOUSE_ACCESS_READ, parent_ctx, cancel,
                                 sql, sql_len, params, params_len, settings, settings_len,
                                 /*query_id*/ NULL, &rows, &cols, &server_err, &err, block);
// cols: the query id, and each column's name and type.
for (bool done = false; !done;) {
    EncoreBuf batch;
    rc = encore_clickhouse_rows_next(rows, cancel, &batch, &done, &server_err, &err, block);
    // decode batch's rows, then encore_buf_free(batch)
}
encore_clickhouse_rows_free(rows);   // early: a read's query stops on the server

EncoreBuf summary;   // query id, rows/bytes read and written, elapsed
encore_clickhouse_exec(db, ENCORE_CLICKHOUSE_ACCESS_WRITE, parent_ctx, cancel, sql, sql_len,
                       params, params_len, NULL, 0, NULL, &summary, &server_err, &err, block);
encore_clickhouse_insert(db, ENCORE_CLICKHOUSE_ACCESS_WRITE, parent_ctx, cancel, "events",
                         rows_buf, rows_len, NULL, 0, NULL, &summary, &server_err, &err, block);
```

(`block` is a zeroed `EncoreCompletion`: see [Threading](#threading--the-async-bridge).)

A failure returns its kind: `ENCORE_CLICKHOUSE_SERVER_ERROR` (the exception's
code and name in `out_server_err`), `_UNAVAILABLE`, `_CANCELED`, `_DECODE` or
`_INVALID_ARGUMENT`, with its message in `out_err`. A cancel handle
(`encore_clickhouse_cancel_new`, `encore_clickhouse_cancel` from another
thread) ends a call at once, dropping its request. `encore_clickhouse_conn_string`
is the URL for an access level's user, for a client of the host's own, and
`encore_test_clickhouse` the handle of a test's instance.

### Pub/Sub

Publish takes the raw payload, a JSON object of string attributes, or NULL,
and the message's ordering key: one for an ordered topic, NULL for any other.

```c
char *msg_id = NULL;
encore_pubsub_publish(rt, parent_ctx, "orders", body, body_len, attrs_json,
                      ordering_key, &msg_id, &err);
encore_string_free(msg_id);
```

A batch of up to 1000 messages is one call. It is not atomic: each message
gets an id or an error, in the order given. `ENCORE_ERR` means the whole
batch was refused (an invalid argument, or more than 1000 messages) and
nothing was published.

```c
EncorePublishEntry entries[2] = {
    {body1, len1, NULL, NULL},
    {body2, len2, "{\"source\":\"import\"}", NULL},
};
char *ids[2], *errs[2];
if (encore_pubsub_publish_batch(rt, parent_ctx, "orders", entries, 2,
                                ids, errs, &err) == ENCORE_OK) {
    for (int i = 0; i < 2; i++) {
        /* ids[i] != NULL: published; otherwise errs[i] says why */
        encore_string_free(ids[i]);
        encore_string_free(errs[i]);
    }
}
```

Subscribe registers a callback invoked once per message. It runs on one of the
runtime's threads, so it must not block: it copies what it needs, hands the
message to the host's handler (a goroutine, a thread pool) and returns. When
the handler is done, the host reports its outcome with
`encore_pubsub_delivery_done`, from any thread: `0` acks, any other value
nacks for redelivery. Until then the message is in flight, counting against
the subscription's concurrency limit, and holds no thread.

```c
void handle(void *ud, const char *id, int64_t pub_ns, uint32_t attempt,
            const char *attrs_json, const char *ordering_key /* or NULL */,
            const uint8_t *data, size_t len,
            const uint8_t *span_ctx /* 25 bytes */,
            const char *span_tracestate /* or NULL */,
            EncoreDelivery *delivery) {
    enqueue(copy_of(data, len), delivery);   // later: encore_pubsub_delivery_done(delivery, ok ? 0 : 1)
}
encore_pubsub_subscribe(rt, "orders", "order-worker", handle, user_data, &err);
```

In Go, the callback is an exported cgo function (`//export`); `user_data`
carries a handle into a Go-side registry so the trampoline can find the real
handler, which runs on a goroutine of its own.

Once the app has subscribed its handlers, it says so, and shortly after the
runtime logs a warning for each subscription the runtime config gives the
process's service that has no handler: its messages would pile up unhandled.
The runtime also checks 30 seconds after it starts, for an app that never
says so. Not under `encore test`.

```c
encore_pubsub_subscriptions_started(rt);
```

### Cache (Redis)

Open a client per database and reuse it. Any command runs through one
function: the caller encodes it, marking which arguments are keys so the core
can prefix them with the database's own, and decodes the reply. The encodings
are documented in `src/cache/wire.rs`.

```c
EncoreCacheClient *c = encore_cache_client(rt, "sessions", &err);

EncoreBuf reply;
EncoreCompletion block = {0};   // blocks; see Threading
int rc = encore_cache_execute(c, NULL, cmd, cmd_len, NULL /* cancel */, &reply, &err, block);
if (rc == ENCORE_REDIS_ERROR_REPLY) { /* err: "WRONGTYPE Operation …" */ }
else if (rc == ENCORE_OK) { /* decode reply.data[0..reply.len] */ encore_buf_free(reply); }

encore_cache_client_free(c);
```

A command the app names itself (`DB.Command("OBJECT")`) is encoded with the
raw flag, and the core checks it against Redis's command table before sending
it: a refused one returns `ENCORE_REDIS_REFUSED` with the reason. A command
that blocks (`BLPOP`, `XREAD … BLOCK`) gets a connection of its own; pass a
cancel handle (`encore_cache_cancel_new`) to end its wait from another thread,
which returns `ENCORE_REDIS_CANCELED`.

`encore_cache_execute_each` runs a batch in one round trip, as a transaction
if asked, each command failing alone. `encore_cache_acquire` takes a
connection out of the pool, for watching keys (`encore_cache_conn_watch`) and
then a transaction that depends on them; `encore_cache_subscribe` opens a
subscription, read with `encore_cache_subscription_next`.

A handle that only reads runs on the client `encore_cache_client_access`
makes from the database's, given `ENCORE_REDIS_ACCESS_READ` or
`ENCORE_REDIS_ACCESS_READ_PRIMARY`: on the database's read-only pool where its
runtime config has one (on a read replica, or for `READ_PRIMARY` only one on
the primary), and otherwise on the database's own pool. Either way it refuses
every command that writes with `ENCORE_REDIS_REFUSED`. Free it on its own.

### Object storage

Single-shot and streaming forms are provided. Streaming upload mirrors Go's
`Uploader` and streaming download mirrors an `io.ReadCloser`:

```c
// Streaming upload
EncoreUploader *up = encore_objects_upload_open(b, NULL, "report.csv",
                                                "text/csv", false, &err);
encore_objects_uploader_write(up, chunk, chunk_len, &err);   // repeat
EncoreObjectAttrs attrs;
encore_objects_uploader_complete(up, &attrs, &err);
encore_object_attrs_free(attrs);
encore_objects_uploader_free(up);

// Streaming download (-1, -1 = whole object; see byte ranges below)
EncoreDownloader *dl = encore_objects_download_open(b, NULL, "report.csv", NULL,
                                                    -1, -1, &err);
size_t n;
while (encore_objects_downloader_read(dl, buf, sizeof buf, &n, &err) == ENCORE_OK && n > 0) {
    /* consume buf[0..n] */
}
encore_objects_downloader_free(dl);
```

Both download entry points take a byte range as a `(range_offset,
range_length)` pair of `int64_t`s. A negative `range_offset` means "no range,
read the whole object"; a negative `range_length` means "read to the end of the
object". A zero `range_length` is rejected with an invalid-argument error.

```c
// The 256 bytes starting at offset 1024.
encore_objects_download_open(b, NULL, "report.csv", NULL, 1024, 256, &err);
// From offset 1024 to the end.
encore_objects_download_open(b, NULL, "report.csv", NULL, 1024, -1, &err);
```

Also available: `encore_objects_download` (buffered), `encore_objects_attrs`,
`encore_objects_exists`, `encore_objects_delete`, `encore_objects_list_open`
(+ `encore_objects_lister_next` / `_free`), `encore_objects_signed_upload_url`,
`encore_objects_signed_download_url`, and `encore_objects_public_url`.

### Tests

In test mode (`encore_test_scopes_enabled` is 1) each test can have
infrastructure of its own: a scope in the core, named by an id. A host begins
one per test and passes the id to the calls that act for the test. A process
the host found is a test runner's (`go test`'s) is built with
`encore_runtime_new_for_test_runner`, which is then in test mode without
`encore test`, as the core decides; `encore_test_dotenv` is what the app's
`.env` files set, for the host to set those its environment lacks.

```c
char *id = NULL;
encore_test_begin(rt, "TestSignup", &id, &err);
encore_test_use_fixture(rt, id, "users.seeded", &err);   // or NULL: none

// The test's instances, provisioned on first use: the same handle types as
// encore_postgres_open, encore_cache_client and encore_objects_bucket.
EncorePostgresDb *db = encore_test_postgres(rt, id, "users", &err);
EncoreClickHouseDb *events = encore_test_clickhouse(rt, id, "events", &err);

// Publishing under test records the message; it is not sent.
encore_test_publish(rt, id, "signups", body, len, attrs_json, NULL, &msg_id, &err);
encore_test_published(rt, id, "signups", &json, &err);   // JSON array

// Delivering: the next message a subscription has not handled, then settle it.
int found;
while (encore_test_next_delivery(rt, id, "signups", "welcome", &found, &msg, &err) == ENCORE_OK
       && found) {
    int ok = handle(msg);
    encore_buf_free(msg);
    encore_test_settle_delivery(rt, id, "signups", "welcome", ok, &err);
    if (!ok) break;    /* handed over again next time, as its next attempt */
}

encore_postgres_close(db);   // free the test's handles first
encore_clickhouse_close(events);
encore_test_end(rt, id);     // then its instances are released
encore_string_free(id);
```

Messages cross as JSON, their payloads base64. A fixture is built in a scope
of its own: `encore_test_fixture_acquire` gives the id of one to run the
setup in (or NULL when the fixture is built), then `encore_test_fixture_save`,
or `encore_test_fixture_fail` and `encore_test_end`. `encore_test_set_secret`
and `encore_test_set_config` give the test values of its own; the config's is
checked against its schema.

A process whose tests are system tests (`encore_test_system` is 1) runs
against its app's test session. What a test publishes is then sent, with
`encore_pubsub_publish`, and its calls and messages carry the test: the
host adds what `encore_test_carried` gives, where their context has none.

```c
int found;
EncoreBuf carried;   // JSON: the field, a call's headers, the test's span
encore_test_carried(rt, id, &found, &carried, &err);

encore_test_settled(rt, id, 0, &err);    // the app has done what was asked of it
encore_test_telemetry(rt, id, /*settle*/ 1, 0, &json, &err);   // what it recorded

encore_test_set_outcome(rt, id, ENCORE_TEST_OUTCOME_FAILED);   // before encore_test_end

EncoreBuf browser;   // JSON: ws_endpoint, urls, recording, steps_url
encore_test_browser(rt, id, /*options, JSON or NULL*/ NULL, &browser, &err);
```

`encore_test_settled` and `encore_test_telemetry` block until the session
answers. `encore_test_system_url` is the URL of a gateway or frontend in the
session.

`encore_test_browser` is the test's browser, which the session runs for it:
a headless Chromium for a tool of the test's own to drive over the DevTools
Protocol, at `ws_endpoint`. It blocks until the browser has started. `urls`
is where a page reaches each gateway and frontend, by name, and `steps_url`
where the test says which of its statements is running (`POST
<steps_url>/stepBegin`, then `/stepEnd`).

### Tracing and logs

The host keeps span state; the runtime keeps none. A span crosses twice:

```c
// Start: ids and clocks. parent: 25 bytes (trace_id[16] span_id[8] flags[1])
// or NULL for a root; packed: the span's instrumentation scope, start
// attributes, and links.
uint8_t ctx[25];
char *tracestate = NULL;
uint64_t start_unix, start_mono;
encore_span_start(rt, "load user", /*INTERNAL*/ 0, parent_ctx, parent_tracestate,
                  /*start_unix_nanos, 0 = now*/ 0, start_buf, start_len,
                  ctx, &tracestate, &start_unix, &start_mono, &err);
encore_string_free(tracestate);

// End: everything else, including the scope, ctx, and the clocks, in one buffer.
encore_span_end(rt, end_buf, end_len, &err);
```

The buffers use the packed layout documented in `../encore_telemetry/src/packed.rs`;
`../encore_telemetry/src/testdata/golden.hex` is the shared fixture every host encoder
must reproduce. `encore_telemetry_dropped` reports items lost to a full queue.

Infra operations (Pub/Sub publish, cache, object storage) take `parent`, the
active span's 25-byte context or NULL, and parent their spans on it. Under
test, a host whose context holds the Request Context field `encore-test`
sets `ENCORE_SPAN_PARENT_TEST` in the flags byte and lets the bytes go on,
with a length byte and the field's wire form, so that the spans the core
records for the operation carry the test's id as the host's own do. A
subscription callback receives `span_ctx`, the delivery span's context, to
parent the handler's spans, and `span_tracestate`, the `tracestate` the
handler's context carries, or NULL: with the runtime config's
`check_propagation` on, it holds the propagation mark, which the handler's
spans inherit and its calls send on. See `../encore_telemetry/src/CONTEXT.md`.

The core prints the host's log records and the runtime's own lines on stderr,
in the Encore log format, through one console writer: the Rust programs' own,
so `ENCORE_LOG_FORMAT` and `ENCORE_NOLOG` choose the format as for them. A
line is written on the calling thread, in order with the process's other
output: a host cannot wait for a queue on its way out. These calls need no
runtime handle, so records logged before the runtime starts print too.
A host can call `encore_log_enabled()` before preparing a record. The
first check or emission selects the console format for the process. The
result is safe to cache and is zero when console output is off.

```c
// From now on, and the up to 256 logged before: the runtime's own lines.
encore_log_print_runtime_lines();

// Strings are {ptr, len}, empty for none; level: OTel severity number 1-24
// (0 none); time 0: now; span_ctx: 25 bytes or NULL; attrs_json: a JSON object
// of the user's attributes.
EncoreLogRecord r = {
    .level = 17, .time_unix_nanos = now_ns,
    .message = {msg, msg_len}, .logger = {logger, logger_len},
    .span_ctx = span_ctx,
    .exception_type = {type, type_len}, .exception_message = {err, err_len},
    .code_file = {file, file_len}, .code_line = lineno,
    .attrs_json = {attrs, attrs_len},
};
encore_log_emit(r);
```

The record is passed by value, so a cgo caller points its strings at Go
memory without pinning. The core writes its fields under the format's keys
and the semantic conventions': hosts spell none. `runtime_target` marks one
of the runtime's own lines, which logs under the runtime's logger (the host
SDK's own lines use it too). A user attribute named like a reserved key is
that field when valid, `raw.<key>` otherwise; one named like a key of the
record's own fields is `raw.<key>`; `attrs_json` that is not a JSON object is
the attribute `raw.attributes`. It never fails.

### Metrics

The host's OpenTelemetry meter provider is backed by the runtime's, which
aggregates and exports. Register each instrument once, in its meter's scope,
and keep the handle; each measurement is one call:

```c
// Strings are {ptr, len}, empty for none; scope_attrs: encoded attributes.
EncoreInstrumentDesc d = {
    .scope_name = {scope, scope_len}, .scope_version = {ver, ver_len},
    .kind = ENCORE_INSTRUMENT_HISTOGRAM, .number = ENCORE_NUMBER_F64,
    .name = {"http.server.request.duration", 28}, .unit = {"s", 1},
    .boundaries = bounds, .boundaries_len = n, // NULL: none
};
uint32_t id;
EncoreInstrument *h = encore_metrics_instrument_new(rt, d, &id, &err);

// attrs: encoded attributes; span_ctx: the active span's 25 bytes or NULL.
encore_metrics_record_f64(h, 0.042, attrs, attrs_len, span_ctx);

encore_metrics_instrument_free(h);
```

Recording never fails and is safe from any thread; it drops what the
instrument cannot take (a negative value for `ENCORE_NUMBER_U64`, attributes
that are not a JSON object). Identical registrations share one aggregation;
an invalid name or unit records nothing. Without a metrics destination (and
under `encore test`) every instrument records nothing. A host can check
`encore_metrics_enabled(rt)` once at registration and skip preparing and
sending measurements when it returns zero. The result is fixed for the
lifetime of the runtime.

**Encoded attributes** are the UTF-8 text of one JSON object, each member an
attribute: a string is a string, `true`/`false` a bool, a number without
fraction or exponent within `int64` an `int64`, any other number a double
(write `1.0`, not `1`, for a double); an array of strings, bools or numbers
is an array (of `int64`s when every number is one); `null`, objects, empty
and mixed arrays are dropped; a repeated key takes its last value; empty
text is no attributes. The runtime finds a measurement's series by the
text's bytes, parsing only text it has not seen, so the encoder must be
deterministic: equal attribute sets in the same order must encode to equal
bytes. Sets that differ only in order still name one series, at the cost
of a parse the first time each order is seen.

**Exemplars**: a measurement whose `span_ctx` is sampled may be kept as an
exemplar of its series, with that trace and span id.

**Observable instruments** register like the others (`ENCORE_INSTRUMENT_OBSERVABLE_*`);
recording to them does nothing. Their callbacks run in one collector the host
sets; each collection calls it once, and it pushes every observation, naming
its instrument by the id `encore_metrics_instrument_new` wrote:

```c
void collect(void *ud, EncoreObserver *o) {
    // run every observable callback ...
    encore_metrics_observe_i64(o, id, value, attrs, attrs_len);
}
encore_metrics_set_collector(rt, collect, user_data, &err);
```

The collector is set once; setting another fails. It runs on a thread of the
runtime's own, never concurrently with itself, and may call into the host's
runtime. A collection waits for it at
most `ENCORE_METRICS_COLLECT_TIMEOUT_MS`, then exports without its
observations, as do later collections until it returns; shutdown's last
collection too. A host whose collector needs a thread a blocking call into
the runtime holds (an event loop, an interpreter lock) loses those
observations, never deadlocks; release such locks across blocking calls.

### Gateway Middleware

In the gateway variant only. A gateway program registers its Middleware,
each stated in JSON with its Interest (`MiddlewareSpec::from_json` in
`encore_gateway`), serves its gateway, and then **pulls** the hook events:
a few threads block in `encore_gateway_next` for a batch, and answer each
`request` and `response` event with a non-blocking `encore_gateway_reply`.
The runtime never calls into the host per hook.

```c
uint32_t id;
encore_gateway_register(rt, "{\"name\":\"auth\",\"interest\":{\"hooks\":[\"request\"],"
                            "\"reads\":{\"headers\":[\"authorization\"]}},\"timeoutMs\":2000}",
                        &id, &err);
encore_gateway_serve(rt, &err);  // where ENCORE_GATEWAY_LISTEN says; returns once listening

// On each pulling thread:
for (;;) {
    EncoreBuf batch;
    int rc = encore_gateway_next(rt, 64 /* max events */, 1000 /* ms */, &batch, &err);
    if (rc == ENCORE_GATEWAY_CLOSED) break;      // stopped; no more events
    if (rc == ENCORE_GATEWAY_TIMEOUT) continue;
    // decode the batch; for each event awaiting a reply, once answered:
    encore_gateway_reply(rt, event_id, reply, reply_len, &err);  // or ENCORE_GATEWAY_EXPIRED
    encore_buf_free(batch);
}
```

- Events are `request`, `request_body`, `response`, `response_body`,
  `complete` and `finish`, each naming its Middleware (by the id
  `encore_gateway_register` wrote), its request and, for `request` and
  `response`, the event id a reply answers. `finish` is the last event of a
  request for a Middleware: the time to drop its state.
- Events are queued in the order they happen, so a request's reach a
  Middleware in its lifecycle's order. Batches carry sequence numbers: a host
  pulling with several threads hands their events on in sequence order to
  keep it.
- A hook waits for its reply as long as the Middleware's timeout; after that
  the hook has failed, by its `onError`, and a late reply is
  `ENCORE_GATEWAY_EXPIRED`.
- A Middleware that takes `response` or a body hook but not `request` still
  gets a `request` event, which awaits no reply, so it knows the request.
- Body chunks and `complete` events are dropped, counted and logged, when a
  host falls far behind; the other events never are.
- The graceful shutdown stops the gateway taking requests as it begins, and
  cleanup waits for the requests in flight and their `complete` events; then
  `encore_gateway_next` reports `ENCORE_GATEWAY_CLOSED`, once every event has
  been taken. A host that handles events after taking them makes its
  shutdown cooperative until it has.

Batches and replies are packed binary buffers rather than JSON: a request
crosses twice, and body chunks are bytes. The layout is documented in
`crates/encore_sdk_core_gateway/src/packed.rs`.

The process contract (`ENCORE_GATEWAY_LISTEN`, `ENCORE_SIGNING_SOCKET`,
`ENCORE_GATEWAY_BEHIND_FRONT`) is `encore_gateway::program`'s.

## Notes for the Go (cgo) consumer

* Build the static library with `--features ffi` and link it; set
  `CGO_ENABLED=1`. Point cgo at `include/` for the header and at the
  `target/<profile>` directory for `-lencore_sdk_core`.
* Construct the runtime with `encore_runtime_new_from_env` (or, in a test
  binary, `encore_runtime_new_for_test_runner`), and read the
  configuration from the core rather than decoding it in Go: the metadata
  (`encore_app_meta_json`), components (`encore_components_json`) and
  service URLs (`encore_service_url`) reflect the
  effective configuration, which under
  `encore test` / `encore exec` never reaches the environment.
* On SIGTERM / SIGINT, drive the shutdown with `encore_shutdown_begin`,
  `encore_shutdown_mark_application_drained` and `encore_shutdown_wait`;
  `encore_shutdown_force_cleanup` on a second signal, and
  `encore_shutdown_result` for the outcome.
* Wire each currently-stubbed provider to the matching calls: the pubsub
  `TopicImplementation` to `encore_pubsub_publish` / `encore_pubsub_subscribe`,
  the objects `BucketImpl` to the `encore_objects_*` functions, the redis
  package to `encore_cache_*`, the secrets `Load` to `encore_secret_get`,
  the OpenTelemetry meter provider to `encore_metrics_*` instruments and
  collector, and SQL queries to the `encore_postgres_*` functions.
* For subscriptions, export a single cgo trampoline (`//export`) matching
  `EncoreSubscriptionCallback`; route via the `user_data` pointer to the
  registered Go handler. Per cgo rules, do not retain any C pointer the callback
  receives past the call — copy bytes/strings into Go memory first — but for
  the delivery, which the goroutine running the handler completes with
  `encore_pubsub_delivery_done`.
