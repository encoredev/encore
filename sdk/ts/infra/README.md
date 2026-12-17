# Encore Cloud SDK for TypeScript (`@encore.dev/sdk`)

Use `@encore.dev/sdk` with Express, Hono, or your existing framework on
Node.js or Bun. Declare Postgres databases, Pub/Sub topics, and storage
buckets directly in TypeScript. See the [TypeScript SDK guide](https://encore.dev/docs/ts).

Apps with `encore.app` and imports from the `encore.dev` npm package use
[Encore v1](https://encore.dev/docs/v1). The Cloud SDK uses `encore.app.json`
and `@encore.dev/sdk`. See [Migrating from v1](https://encore.dev/docs/migrate-from-v1)
before changing imports.

`encore run` starts your service with local infrastructure. Use
[`encore test`](https://encore.dev/docs/ts/develop/testing) to run tests
with isolated resources. The optional [Encore Platform](https://encore.dev/docs/platform/deploy/own-cloud)
can provision the resources you declare and deploy your service in your own AWS account
or Google Cloud project. Postgres can run on Amazon RDS or Cloud SQL.
Managed deployment to your cloud requires a [paid plan](https://encore.dev/pricing)
plus your cloud provider's charges.

## Installation

```sh
npm install @encore.dev/sdk
```

## The Encore CLI

Install the CLI to run your app locally.

```sh
brew install encoredev/tap/encore              # macOS
curl -L https://encore.dev/install.sh | bash   # Linux
iwr https://encore.dev/install.ps1 | iex       # Windows
```

For a new app, the [starter](https://github.com/encoredev/examples/tree/cloud-sdk/apps/hello-world-typescript)
uses Bun and includes a service and gateway.

```sh
encore app new myapp --template hello-world-typescript
cd myapp
encore run
```

In a second terminal, run `curl http://api.localhost:4000/hello/World`
with the port printed by the CLI. Expect `{"message":"Hello, World!"}`. Use the
[quickstart](https://encore.dev/docs/quick-start) to add Postgres.

For an existing backend, [start with one service](https://encore.dev/docs/platform/migration/migrate-to-encore).
Run `encore app init` to create `encore.app.json`, add `encore.service.json`,
and configure `encore.gateway.json` for public routes.

For Express, import `run` from `@encore.dev/sdk` and replace `app.listen(...)`
with `await run(app)`.
This binds the address in `ENCORE_LISTEN_ADDR` and starts subscriptions.
Existing databases and queues can [stay external](https://encore.dev/docs/platform/migration/from-iac).
Use test connections for them locally.

## For AI coding agents

- Add Encore's MCP server to call endpoints, query databases and read traces:
  `claude mcp add --transport stdio --scope user encore -- encore mcp`
  (Claude Code) or `codex mcp add encore -- encore mcp` (Codex). See
  [AI integration](https://encore.dev/docs/ai-integration).
- Install Encore's skills with `npx skills add encoredev/skills`, or add
  instruction files to the repo with `encore llm-rules init`.
- Docs for agents: https://encore.dev/llms.txt

## Telemetry redaction

`redactor()` applies the deployed redaction policy to copies of payloads and metadata without emitting telemetry.

```typescript
import {redactor} from '@encore.dev/sdk/redaction';

const redact = redactor();
const http = redact.http('POST', '/orders/private?token=secret');
const {route, path, query} = http.requestUrl();
const request = http.request({headers: wireHeaders, body: requestBytes});
const response = http.response({headers: responseHeaders, body: responseBytes});

// method is a real @bufbuild/protobuf DescMethod.
const grpc = redact.grpc(method);
const safeRequest = grpc.request({metadata, message: protobufBytes});
const safeResponse = grpc.response({
  metadata,
  message: protobufBytes,
  trailers,
});
const published = redact.topic('submitted').publish(jsonBytes);
const delivered = redact.topic('submitted').delivery('worker', jsonBytes);
```

Headers, metadata, and trailers are iterables of `[string, string]` pairs.
gRPC binary metadata uses base64 wire values. HTTP exchanges return
`{headers, body?}`; gRPC exchanges return `{metadata, message?}` and preserve
supplied response trailers as `trailers`. Omitting `body` or `message` skips
payload capture, while passing empty bytes still requests capture. Payloads use
the `omit`, `withheld`, or `recorded` status tags; only `recorded` contains
safe `body` bytes and a `truncated` flag.

`requestUrl()` returns nullable `route`, `path`, and `query` strings. `query`
has no leading `?`. Never replace `null` fields or omitted/withheld payloads
with original values. Server spans use these safe URL fields without raw
fallbacks.

## Postgres handles

```typescript
import {Database, type Queryable} from '@encore.dev/sdk/storage/postgres';

const db = new Database('orders', {migrations: './migrations'});

async function findOrder(queries: Queryable, id: number) {
  return queries.queryRow`SELECT * FROM orders WHERE id = ${id}`;
}

const order = await findOrder(db.read(), 1);
```

Use `read({ primary: true })`, `write()`, or `admin()` to select an access mode
before passing a database handle to another function. `DatabaseRef`,
`Connection`, and `Transaction` implement `Queryable`; the `Database`
declaration itself does not. Direct operations on the `Database` declaration
infer writer access. Handles share the declaration's connection pool.

A `read()` handle runs on read-only connections, so writes fail with SQLSTATE
`25006` and its transactions are read-only. It reads from a read replica pool
if the runtime config provides one, unless `primary: true` is set.

`queryRow` and `rawQueryRow` return a single row or `null`, and reject if more
than one row is returned. `exec` and `rawExec` return `{ rowsAffected: bigint }`,
draining any `RETURNING` rows before resolving. The `bigint` preserves
PostgreSQL's full affected-row count.

```typescript
await using conn = await db.write().acquire();
await using tx = await conn.begin();
const result = await tx.exec`UPDATE orders SET paid = true WHERE id = ${1}`;
await tx.commit();
```

Transactions roll back on async disposal unless explicitly committed or rolled
back; exiting a scope cleanly does not commit. Connections return to the pool
on async disposal. An acquired connection cannot be used or closed while its
transaction is active.

Session settings and roles (`SET`, `set_config`, `SET ROLE`) are reset before
the pool lends a connection again. However, Encore only tracks statements sent
directly in queries: a setting changed indirectly by a stored function or
procedure (such as `SELECT set_tenant($1)` calling `set_config(..., false)`) is
not detected and remains in effect for the next borrower. Scope per-request
settings to a transaction using `set_config(name, value, true)`:

```typescript
await using tx = await db.write().begin();
await tx.exec`SELECT set_config('app.tenant_id', ${tenantId}, true)`;
// Row-level security policies reading app.tenant_id apply here.
await tx.commit();
```

Streaming queries exclusively borrow their connection or transaction until
exhausted or closed. `for await` closes the stream automatically if the loop
exits early; when manually advancing an iterator, call `return()` before
reusing its connection or transaction.

Run the SQL wrapper tests with `bun test storage/postgres/database.test.ts`.
The native integration test is enabled with `ENCORE_TS_POSTGRES_TEST_HOST=host:port`
and expects a dedicated PostgreSQL test server with database/user `postgres` and
password `encore-test`. Build the native runtime first and set `ENCORE_RUNTIME_LIB`
if it is not staged beside the SDK.

## Pub/Sub payloads and ordering

Subscriptions start automatically when declared. JSON messages are decoded into
`Message<T>.data`, while `rawData` always contains the original bytes. The
message wrapper also exposes `id`, `attributes`, `deliveryAttempt`,
`publishTime`, and `orderingKey` (`null` for messages without a key).

```typescript
import {OrderedTopic, Subscription, Topic} from '@encore.dev/sdk/pubsub';

interface Order {
  id: string;
}
export const orders = new OrderedTopic<Order>('orders');
export const processOrder = new Subscription(orders, 'process', {
  handler: async message => {
    console.log(message.data.id, message.orderingKey);
  },
});

await orders.publish({id: 'order-1'}, 'customer-123');

export const files = new Topic<Buffer>('files');
export const processFile = new Subscription(files, 'process', {
  encoding: 'raw',
  handler: async message => {
    console.log(message.data.length);
  },
});
await files.publish(Buffer.from([0, 255]));
```

`Topic.publish` accepts JSON values (including primitives and `null`) or raw
`Buffer`/`Uint8Array` bytes. Both topic constructors default to at-least-once
delivery; pass `{ deliveryGuarantee: "exactly-once" }` to request exactly-once.
`OrderedTopic.publish(payload, orderingKey, attributes?)` requires an explicit,
non-empty ordering key, which is sent as the provider's native ordering key
rather than an attribute. Use `OrderedTopic.named<T>("name")` to reference a
topic declared elsewhere (including in Python or Rust). A `Topic` is unordered;
declare an `OrderedTopic` when you need ordered delivery.

TypeScript types do not validate incoming JSON at runtime. Supply
`decode: (data) => ...` to validate or transform parsed JSON into your message
type. Use `encoding: "raw"` for byte subscriptions, or combine it with a
`decode` callback for a custom format. Invalid JSON, decoder errors, and
handler failures reject the delivery so the runtime can apply its retry policy.

`message.data` is decoded JSON by default rather than raw bytes. Handlers that
parse JSON manually should use the decoded value directly or explicitly select
`encoding: "raw"`. When a consumer stops, it is no longer restarted on a timer:
failures are logged, and normal completion leaves the consumer stopped.

## Tracing

```typescript
import {span} from '@encore.dev/sdk/tracing';
import log from '@encore.dev/sdk/log';

const items = await span(
  'place_order',
  {attributes: {'order.id': orderId}},
  async current => {
    const count = await span('validate_order', () => validate(orderId));
    current.setAttribute('order.items', count);
    log.info('Order placed', {order_id: orderId});
    return count;
  },
);
```

`span(name, callback)` creates a span without attributes. The callback receives
an OpenTelemetry `Span`; the helper manages the span's lifecycle, so do not
call `end()`. Synchronous callbacks return or throw synchronously.
`PromiseLike` results return a `Promise`, and the span ends once it settles.
Thrown errors and rejections record an exception and set the span status to
`ERROR`, rethrowing the original error. OpenTelemetry's `OK` status is final:
setting it prevents a later `ERROR` status. Successful callbacks leave the
status `UNSET` unless the callback sets it explicitly.

Use bounded span names and place order IDs or other high-cardinality values in
attributes. Nested spans, logs, metric exemplars, and service calls inherit the
active context across `await` boundaries and timers. Detached background work
must manage its own lifecycle.

Encore always uses its own cached tracer provider, independent of OpenTelemetry
globals, and native `span` works without any OpenTelemetry setup. Importing or
using tracing registers no OpenTelemetry global. `run` and `start` register
Encore's tracer provider, propagator and context manager as the global ones,
each only when your app has registered none, so the OpenTelemetry API and
instrumentation libraries record into your app's traces:

```typescript
import {span, tracerProvider} from '@encore.dev/sdk/tracing';

const tracer = tracerProvider().getTracer('orders');
await tracer.startActiveSpan('order_request', async current => {
  try {
    await span('place_order', () => placeOrder());
  } finally {
    current.end(); // OTel callbacks own their span lifetime.
  }
});
```

OpenTelemetry takes the first registration of each global: an app with its own
tracer provider, propagator or context manager registers it before it calls
`run` or `start`, and Encore keeps it. Pass `tracing: false` to either to
register none; the meter and logger providers are never registered.
`tracerProvider` is also exported from `@encore.dev/sdk`.

The [Express example](../../../tests/ts/express-hello-world) shows Encore's
tracing, logging, and metrics APIs.

### HTTP handlers

Wrap a Web `Request` → `Response` handler with `instrumentHTTP` from
`@encore.dev/sdk/tracing`. For Bun, call `instrument` once to cover
all callable routes and the `fetch` fallback without patching `Bun.serve`:

```typescript
import {instrument} from '@encore.dev/sdk/tracing/bun';

Bun.serve(
  instrument({
    routes: {
      '/health': {GET: () => new Response('ok')},
      '/hello/:name': {
        GET: request => new Response(`Hello, ${request.params.name}!`),
      },
    },
    fetch: () => new Response('Not found', {status: 404}),
  }),
);
```

Static routes and WebSocket messages are not traced by the Bun adapter.
Apply the wrapper to new options if you reload the server.

`instrumentHTTP` extracts W3C trace context and Encore Request Context, then
runs the handler inside an Encore-owned `SERVER` span. Nested spans, logs,
metrics, and service calls inherit this context. Extra handler arguments and
`this` are preserved, and no OpenTelemetry globals are registered or replaced.

Span names are `METHOD /template` when a deployed policy supplies a route, or
`METHOD` with no `http.route` otherwise; unknown methods use `HTTP`. Recorded
URL paths, queries, and user agents come only from the deployed policy. Response
status codes are recorded, and 5xx responses or thrown errors mark the span as
`ERROR` (errors are rethrown). The original `Response` and its body are
untouched, so the span ends when the handler returns a `Response` rather than
when a streaming body finishes. Handlers must return a `Response`; WebSocket
upgrades require a runtime-specific adapter. Only accept Encore Request Context
headers from trusted Encore ingress — the wrapper decodes them without
authenticating them.

### Node HTTP handlers

```typescript
import {createServer} from 'node:http';
import {instrumentHTTP} from '@encore.dev/sdk/tracing/node';

createServer(
  instrumentHTTP((request, response) => {
    response.writeHead(200);
    response.end('ok');
  }),
).listen(3000);
```

The Node adapter wraps native `IncomingMessage`/`ServerResponse` listeners
without converting or buffering request or response bodies. It shares trace and
Request Context extraction with the Fetch wrapper and preserves `this`. During
response processing, request and response event callbacks run in the request's
context.

The span ends on response `finish`, premature `close`, response error, or a
thrown/rejected handler error. Returning from a handler before a streamed
response finishes does not end the span. Premature closes mark the span as
`ERROR`. The adapter records and rethrows handler failures; your application
remains responsible for writing error responses and handling rejected async
listeners. Failures occurring before headers are sent do not record an HTTP
response status. Synchronous return values are preserved; `PromiseLike` results
return a `Promise`. HTTP `upgrade` and `CONNECT` events require separate
instrumentation.

### Framework instrumentation

The Node and Fetch wrappers use the deployed route template, or just the
method if no route matches. For framework-specific routes, use the framework's
OpenTelemetry instrumentation with Encore's providers instead. Do not install
two server tracers for the same requests.
