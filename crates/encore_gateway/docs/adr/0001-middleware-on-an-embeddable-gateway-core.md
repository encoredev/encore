# Middleware runs in gateway programs, on an embeddable gateway core

Apps need code at the edge: authentication and authorization, rate limiting,
logging and usage billing. We decided the gateway becomes a library, the
**gateway core**, that a gateway program (a Service hosting a gateway, parser
ADR 0008) links through the SDK's language bindings and serves with its own
**Middleware**. The stock gateway is the same core with no Middleware. A
Middleware is called only for the requests, and the parts of a request, it
declared an interest in; a request no Middleware matches never leaves Rust.

## The lifecycle

The core runs first and last; Middleware fills slots between, mapped onto
pingora's phases. Middleware sees only **public, routed** requests: calls
between services, Pub/Sub pushes, healthz, CORS preflights and route misses
are the core's alone, and a public request relayed to another container is a
verified call there, so its Middleware ran once, at the first gateway.

| Pingora phase | The core, always | Middleware hook |
|---|---|---|
| `request_filter` | host → gateway, preflight, route match | `request`, in order; may respond |
| `request_body_filter` | edge-span payload | `request_body`, observe only |
| `upstream_request_filter` | strips client metadata, applies Middleware's edits and Request Context, then signs | none |
| `response_filter` | CORS, last | `response`, in reverse order; header edits |
| `response_body_filter` | edge-span payload | `response_body`, observe only |
| `logging` | access log, edge span | `complete`, queued, off the request path |

## Interest

A Middleware declares, once at startup:

- **hooks**: which of the five it takes. A billing Middleware that takes only
  `complete` costs nothing on the request path;
- **a match**: a boolean expression over service, route, method, path (exact,
  prefix, glob), header, query parameter and cookie (present, absent, equals,
  prefix, one of, regex);
- **reads**: the headers, query parameters and cookies it is shown, or all. The
  same shape as the request parameters of meta v2's `EncoreAuthHandler`, so a
  v1 auth handler is an auth
  Middleware. Encore's own headers (`x-encore-*`) are never shown: before the
  core strips them, they are the client's. A binding may read everything and
  not ask its users to declare reads, as the Go and Python ones do. Python
  keeps the view in Rust and hands Python each value only as a hook reads it,
  so what a hook does not read costs it next to nothing; Go is sent every
  header and query parameter in its batch. Both parse cookies from the
  headers as a hook reads one, so the core parses none for them.

A match is evaluated once, on the validated/normalized request path (ADR 0009)
and the request headers as the client sent them: an earlier Middleware's edits
never change which later ones are called. Path predicates ignore one trailing
slash, as the router does, so `/admin/` cannot slip past a match on `/admin`.

The core partially evaluates every match against the route table at startup,
leaving each route a list of candidate Middleware with a residual predicate
over headers, query and cookies. A request costs a lookup by its route, and
residuals only for candidates; cookies are parsed only if a candidate reads
one. A `request` hook may narrow its later hooks for the request it is
handling.

## The contracts

- `request` returns **continue**, with header edits, Request Context fields
  (parser ADR 0009), span attributes and narrowed hooks, or **respond**, with a status,
  error code and message, written as Encore errors are, with CORS applied, and
  recorded on the edge span as a rejection naming the Middleware. An answer
  also passes through the `response` hooks of the Middleware before it, as a
  service's response would.
- Request Context fields are written after the client's metadata is stripped
  and before the propagation mark and the signature, so the mark says `rc`
  and a relayed call's signature covers them.
- `response` edits headers. Body hooks observe chunks; byte counts are in
  `complete` for free.
- `complete` reaches every matching Middleware that took it, including for a
  request another Middleware answered, through a bounded, batched queue that
  drops and counts on overflow and is flushed when draining.
- Per-request state stays in the binding, keyed by request id; it never
  crosses the FFI.
- Each Middleware has a deadline, and optionally an in-flight limit, for
  `request`; a timeout, panic, exception or overload is its `on_error`
  policy: `fail_closed` (the default, 503) or `fail_open`. Neither the Go nor
  the Python binding offers an in-flight limit: the deadline bounds how long
  a hook holds a request, and a hook that should limit what waits on a
  dependency uses a semaphore (a buffered channel, an `asyncio.Semaphore`).
  Their host's bounded queue still refuses, as overloaded, hooks the binding
  has fallen too far behind to take.
- Middleware may not touch `x-encore-*`, `traceparent`, `tracestate`, the
  signature headers, CORS's `access-control-*` (the gateway's policy is
  applied last and only appends) or the message's framing headers.
  Request Context reaches services only as metadata the core writes, which is
  stripped from clients and covered by a call's signature.
- Each `request` and `response` hook call is a child span of the edge span;
  body hooks are too fine-grained for spans, and `complete` runs after the
  edge span has ended.
- `on_finish` follows `complete` for every Middleware called for a request,
  or runs at once when the queue drops the request's completion.

## Bindings

The FFI lives in its own variant of the SDK core's native library,
`encore_sdk_core_gateway` — the core's FFI plus the gateway's — so services
never link pingora; a gateway program shares one runtime, Tokio pool and
telemetry pipeline between the gateway and the SDK. It is a crate of its own
rather than a feature of `encore-sdk-core`, so that a service's build can never
link pingora; both are published, with the Gateway Core. Go links it under the
`encore_gateway` build tag, which the build and run strategies set for a
service that hosts a gateway. Python and TypeScript load a gateway variant of
their runtime, built with their binding's `gateway` feature, when
`ENCORE_GATEWAY_LISTEN` says the process is a gateway program. In Rust, the
Middleware implement the trait themselves (`encore::gateway`, the `encore-dev`
`gateway` feature), served by the variant's `serve` with no binding between,
and no C ABI. Python takes the host's events on the captured asyncio loop; in
TypeScript a thread of the binding hands each batch to the event loop over a
napi thread-safe function whose queue holds a few batches, so a loop that
falls behind leaves the events in the host's bounded queue. Go **pulls**: a few goroutines block
in `encore_gateway_next` for a packed batch of hook events and answer each
with a non-blocking `encore_gateway_reply`, rather than Rust calling into Go from a Tokio
blocking thread for every hook, as Pub/Sub does per message — too costly per
request. Interest crosses as JSON, once.

Pingora is built with **rustls**, not OpenSSL, so neither the images nor the
language packages carry OpenSSL, and the SDK core, already on rustls, gains no
second TLS stack.

## Considered Options

- **A sidecar the stock gateway calls per hook** (Envoy's `ext_proc`):
  rejected for an IPC round trip per hook. The hook contracts serialize, so a
  transport could be added for runtimes that cannot embed the core.
- **Handles with lazy accessors instead of declared reads**: rejected for the
  C ABI. A hook would cross the FFI per field, and the core could not know
  what to copy. A binding that holds the view in its own process's memory, as
  the Python one does, reads lazily without that cost; the Go one is sent
  every header and query parameter instead.
- **Middleware on every request, filtering in user code**: rejected; it is
  what Interest exists to avoid.

## Not decided

- Buffering a request body before forwarding, for body-based auth such as
  webhook signatures: it needs pingora to replay a body read in
  `request_filter`.
- Whether the parser extracts literal matches, so tooling can show which
  Middleware covers an endpoint.
