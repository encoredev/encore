# Request Context travels with requests, trusted because Encore owns the entry points

v1 carried a request's auth data to every call made for it without the app's
help: its runtime owned the request, and every outgoing call went through it.
v2 apps own their HTTP, so nothing ties a call to the request it is made for
unless the app carries a context through its code — the cooperation tracing
already asks of it. We decided to generalize auth data into **Request
Context**: typed **fields** the app declares, set by gateway Middleware or by
a service for the calls it makes, read by the services a request reaches, and
moved between them on the same channel as the trace context. They are trusted
because no client can set them: Encore strips them wherever a request enters
the app, and signs them between containers.

## Declaring a field

A field is a resource: declared once in the app with a name and a type, in Go
`reqctx.NewField[T]("user", reqctx.FieldConfig{...})`, and referenced
elsewhere — another language included — with `reqctx.Named[T]("user")` (ADR
0006). Python declares `reqctx.Field[T]("user", pubsub=…, trace=…)` and binds
`reqctx.Field[T].named("user")`; TypeScript `new Field<T>("user", {pubsub,
trace})` and `Field.named<T>("user")`; Rust `static USER: Field<T> =
Field::new("user").pubsub().trace()` and `Field::named("user")`. The name is kebab-case and unique within the app. Its type becomes a
schema in the metadata, which a `Named` reference's type is checked against.
Unlike other resources a field grants nothing, so only its declaration is
tracked: how it is used is not (ADR 0004 does not apply). A field is an
ordinary value — passed to functions, stored, used from any code, a shared
`auth.UserID(ctx)` helper or a gateway Middleware handing it to its request
(`req.set(field, v)` in Python) — and the metadata records no usages of it.

`FieldConfig` has:

- `PubSub`: the field also travels on Pub/Sub messages published with it
  set, to the context of the handlers that receive them. Off by default, as v1
  carried no auth data on messages. A message's attributes are its
  publisher's to write, and nothing signs them: who may publish to the topic
  is the trust boundary, and a subscriber takes only fields declared with
  `PubSub`, well-formed and within the limits, so a forged attribute can at
  most claim a field the app chose to carry on messages.
- `Trace`: the value is put on the request's spans as an attribute, for
  identifiers worth finding traces by (a tenant id); never for secrets.

Any service may set any field for the calls it makes, as v1's
`auth.WithContext` let it: the trust boundary is the app, not each service.
Restricting who may set a field is left for later.

## On the wire

- One header per field: `x-encore-meta-ctx-<name>: base64url(JSON)`. Base64,
  because a value may be non-ASCII; v1 sent raw JSON and needed UTF-8 header
  reads for it.
- A field encodes to at most 4 KiB, and all of a request's fields to at most
  8 KiB, checked where a field is set. That fails at the code that made a
  value too big, rather than as a 431 at some later hop: Node's HTTP server
  takes 16 KiB of headers in all by default, and nginx 8 KiB per line.
- On a Pub/Sub message, the attribute `encore_ctx_<name>` holds the same
  encoding. A field declared with `PubSub` encodes to at most 1 KiB instead,
  GCP Pub/Sub's limit on an attribute's value.

## Trust

- Every entry point strips `x-encore-meta-*`, Request Context included: the
  container's edge and the gateways for public requests and pushes, and
  locally the daemon's gateways. The runtime proxy also carries services' own
  calls, so it strips nothing; the daemon's front for a gateway program
  forwards only to that program, which strips what its client sent.
- Between containers the call's signature covers every `x-encore-meta-ctx-*`
  header, sorted by name, as it covers the user and the caller.
- Within a container, a call goes as it is: services trust loopback, as they
  already do for the rest of a call's metadata.

## Inside a service

- **In**: each SDK's OpenTelemetry propagator extracts the fields into the
  request's context alongside the trace context, so any server instrumented
  for tracing has them. Where the SDK installs no global propagator, as in Go,
  the app installs Encore's (`otel.SetTextMapPropagator(tracing.Propagator())`)
  with the rest of its tracing setup. Others use `reqctx.Handler` or
  `reqctx.Extract`. Each field is its own concern, as it is where an app sets
  or removes one: extracting sets the fields a request carries over the values
  the context held for them, and keeps the fields it does not carry, so a
  request carrying none leaves the context as it was. The limits on size are
  checked where a field is set, not where a request's are read: what it
  carries is taken as it is, so the fields of a context may then total more
  than 8 KiB. Encore's own servers read a request into a context without
  fields, so it gets exactly the fields it carries: never one set where the
  server was started. Go's read it into the request's own context
  (`r.Context()`), which holds only what the app's middleware set for that
  request.
- **Out**: only toward the app's own services, never through the global
  propagator. An app instruments every client, its calls to third-party APIs
  included, and a `traceparent` reaching them is harmless where a user's
  identity is not. The SDKs inject on requests to the egress endpoint, where
  every service URL points: `services.Transport` in Go, and `reqctx.Inject` to
  do it by hand.

## Considered Options

- **The supervisor recovering a call's request by its trace id**: rejected. It
  needs the trace propagated anyway — the same cooperation — a trace is not a
  request (batch work, and a service acting for another user, mix users in
  one), and it needs per-trace state across containers.
- **OpenTelemetry Baggage**: rejected. Baggage is untrusted and untyped, and
  instrumented clients send it everywhere.
- **Auth data only, as in v1**: rejected. Tenants, plans and feature flags
  have the same need and the same trust, and one typed mechanism covers them.

## Consequences

- The gateway's `SetAuth` becomes setting fields: `gateway.Set(req, field, v)`
  (`encore_gateway` ADR 0001).
- Calls whose context was lost are found by the propagation check
  (`encore_gateway` ADR 0003).
- A v1 TypeScript runtime verifying a call that carries fields hashes only the
  headers it knows, and refuses it; v1 Go hashes every `x-encore-meta-*`
  header, as v2 does now.
