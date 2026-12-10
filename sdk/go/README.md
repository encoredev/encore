# Encore Infra SDK

This is the Encore Go runtime module (`sdk.encore.dev/v2`), providing
infrastructure APIs and runtime components for Encore applications.

## Running a service

`encore.Run` runs a service from `main` until Encore shuts it down, returning
once shutdown is complete (`nil` if it completed in time, else
`shutdown.ErrTimeout` or `shutdown.ErrFailed`):

```go
func main() {
    mux := http.NewServeMux()
    mux.HandleFunc("GET /orders/{id}", getOrder)
    if err := encore.Run(mux); err != nil {
        log.Fatal(err)
    }
}
```

It listens where Encore assigns the service (`ENCORE_LISTEN_ADDR`; outside
Encore `PORT`, or 8080) over HTTP/1.1 and h2c, starts the Pub/Sub subscriptions
as `encore.Start` does, and traces every request with `tracing.Middleware`:
a server span named after the `ServeMux` pattern the request matched, or the
route a handler named with `tracing.SetRoute`. On SIGTERM or SIGINT
the server drains its in-flight requests before Encore closes the
infrastructure, and `Run` returns so `main`'s deferred calls and cleanup run.
`encore.Run(nil)` runs a worker, a process with no HTTP server. A service's
main process must serve, since `encore run` waits for it to accept
connections, so a service that only handles Pub/Sub messages sets
`"api": false` and consumes them in a worker. `encore.WithServer` configures the `http.Server`;
`encore.WithoutTracing` leaves tracing to the handler.

## Telemetry

Most Go services need no manual OpenTelemetry setup:

```go
ctx, span := tracing.Start(ctx, "place_order")
defer span.End()
span.SetAttributes(tracing.String("order.id", id))
if err := save(ctx); err != nil {
    span.RecordError(err) // Records an exception event and marks the span as errored.
    slog.ErrorContext(ctx, "Order failed", "err", err)
    return err
}
```

Import `sdk.encore.dev/v2/tracing` and `log/slog`, and pass the returned
context to infrastructure calls, nested work, and `slog`'s context-aware
methods. The default `slog` handler automatically records active trace and span
IDs; use `env.NewLogHandler` to configure custom loggers. Counters, gauges, and
histograms are in `sdk.encore.dev/v2/metrics`.

For `net/http`, `encore.Run` traces every request with `tracing.Middleware`. If
`main` serves HTTP directly, wrap the router once:

```go
srv := &http.Server{Handler: tracing.Middleware(mux)}
```

`tracing.Middleware` extracts W3C Trace Context and Encore Request Context,
records server spans and response statuses, and names each span using the HTTP
method and matched `ServeMux` pattern (stripping any method and host prefix, so
`GET example.com/orders/{id}` becomes `GET /orders/{id}`). Requests that match
no pattern (such as 404 or 405 responses) are named by HTTP method only. When
using another router, call `tracing.SetRoute(ctx, "/orders/{id}")` from its
middleware once a route matches; that route takes precedence over the mux
pattern. Spans never use raw paths or query strings: the URL path, query, and
`User-Agent` are recorded only as redacted by your deployed redaction policy.
5xx responses, write errors, and panics mark the span as errored, and panics
continue to propagate. If a handler panics before writing a response, no HTTP
status is recorded.

Use `http.ResponseController` for flush, hijack, deadline, and full-duplex
operations. It unwraps to the underlying writer and returns
`http.ErrNotSupported` when an operation is unavailable. Because the wrapper
has a fixed method set, optional-interface type assertions do **not** reflect
the underlying writer's capabilities. Direct `Flush`, `FlushError`, `Hijack`,
`Push`, `ReadFrom`, and `WriteString` methods remain available:

- `Flush` calls the underlying `http.Flusher` directly when present, or falls
  back to `ResponseController`, ignoring errors.
- `FlushError` and controller flush prefer an underlying `FlushError` over
  `Flush`.
- Unsupported flush, hijack, and push calls return `http.ErrNotSupported` where
  the signature permits.
- `ReadFrom` and `WriteString` delegate to the underlying methods when present
  and fall back to standard writes otherwise. Uncommitted `ReadFrom` sources
  are wrapped so non-empty reads count as write attempts even if rejected,
  which can disable zero-copy paths.
- The deprecated `http.CloseNotifier` interface is not exposed; use
  `Request.Context()` for cancellation.

`encore.Run` and `encore.Start` register `tracing.TracerProvider()` and
`tracing.Propagator()` as OpenTelemetry's global tracer provider and
propagator, so OpenTelemetry instrumentation records into the app's traces.
Each is registered only when the app has registered none by then, and neither
with `encore.WithoutTracing()`. Encore registers no other OpenTelemetry global:
pass `metrics.MeterProvider()` to OpenTelemetry libraries, or install it as the
global yourself. Native and OpenTelemetry spans share parent-child
context in both directions, so avoid wrapping HTTP handlers with both native
and OpenTelemetry server instrumentation. `Propagator` injects only trace
context; service transports handle forwarding Encore Request Context.

The [hello-world app](../../tests/go/hello-world/) uses Encore's tracing,
logging, and metrics APIs.

## Public API generation

The [encore.dev Public API](https://github.com/encoredev/encore.dev) is
generated from this package using the
[Public API generator tool](../tools/publicapigen). The following are excluded
from the generated public API:

- The [runtime](./runtime) package, which is an internal implementation detail
  with an unstable API.
- Any `internal` packages, such as `pubsub/internal`, which cannot be imported
  outside the Encore runtime.
- Any files ending in `_internal.go`, which contain internal implementation
  details not intended for application code.
- Any files ending in `_test.go`, which make up the runtime test suite.
- Unexported functions, types, and variables (unless marked with
  `//publicapigen:keep`).
- Function bodies, which are replaced with `panic()` stubs.

## Telemetry redaction

`redaction.New()` applies your deployed redaction policy to telemetry copies,
never to live traffic. Import `sdk.encore.dev/v2/redaction`:

```go
view := redaction.New().HTTP(r.Method, r.URL.RequestURI())
url, err := view.RequestURL() // Route, Path, and Query are independently nullable.
if err != nil {
    return err
}
_ = url
safe, err := view.Request(redaction.HTTPInput{Headers: r.Header, Body: body})
if err != nil {
    return err
}
_ = safe // Record only safe.Headers and safe.Body.
```

`Response(HTTPInput)` redacts response headers and body together. Passing a
`nil` body skips body capture and returns a `nil` `Body`, while a non-nil empty
slice captures an empty body. Each captured `Payload` has a disposition of
`recorded`, `withheld`, or `omit`. Never fall back to original values when a
field is absent or redaction returns an error.

`GRPC(methodDescriptor).Request(GRPCInput{Metadata: metadata, Message: message})`
returns redacted metadata and an optional message payload.
`Response(GRPCResponseInput{Metadata: metadata, Message: message, Trailers: trailers})`
also returns redacted trailers. Metadata and trailers use `http.Header` in HTTP
wire form (including base64 encoding for binary entries). Messages are unframed
protobuf bytes: `nil` skips capture, while a non-nil empty slice captures an
empty message. Descriptors provide the service name, method name, and streaming
direction; streaming messages are withheld by policy. `Topic(name).Publish(bytes)`
and `Topic(name).Delivery(subscription, bytes)` return a `Payload`.
