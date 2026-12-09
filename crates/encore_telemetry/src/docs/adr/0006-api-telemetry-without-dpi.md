# API telemetry: in-process instrumentation, emitter attribution, and hop spans

Services bring their own HTTP servers, and an API framework is optional. Rather
than relying on deep packet inspection at gateways or requiring Encore's HTTP
server, API telemetry combines **hop spans at Encore's network boundaries**
with **in-process instrumentation** in each language SDK, with every span and
log attributed to the **emitting process's own resource** rather than to the
target service.

## Identity and attribution

- **Emitting resource.** Every process emits spans and logs under its own
  resource (`service.name`): built-in deployed gateways and proxies use
  `encore.supervisor`; built-in local gateways, the run proxy, and the
  workspace caller use `encore.daemon`; a custom gateway program uses its
  hosting service's name; SDK telemetry uses the executing service's name (a
  Worker retains `encore.worker.name`); whole-app `exec` and system-test
  drivers use the app identity and `encore.process.mode`.
- **Namespace and instance.** The app slug is `service.namespace` and the
  emitter instance is `service.instance.id`. Two listeners in one daemon share
  its resource; supervisors in different containers have distinct instance IDs.
- **Instrumentation scopes.** Platform instrumentation (gateways, middleware
  hooks, daemon spans) uses `encore.runtime`; Encore-owned SDK operations and
  service adapters use `encore.sdk`. User instrumentation keeps its own scope.
- **Logical destination.** `encore.target.service.name` records the logical
  destination service when known (without replacing `service.name`,
  `server.address`, or `server.port`). `encore.gateway.name` is set on spans
  selecting, serving, or forwarding for a known gateway (including its
  middleware) and omitted on plain service dispatch or when no gateway matches.

## Request traces and hops

Each instrumented handoff records an inbound `SERVER` span and a child `CLIENT`
span per forwarding attempt, propagating the `CLIENT` span's context via
`traceparent`. A failed connection leaves a `CLIENT` span with no downstream
span; a refusal before forwarding has no `CLIENT` span. A local supervisor
front that only passes traffic to its custom gateway program adds no pair.

- **Service calls:** same-container calls record at local egress;
  cross-container calls record at both source egress and destination dispatch;
  local calls record at the run proxy.
- **Relays:** for a public relay to a remote gateway, the sender forwards the
  caller's context without recording a span pair; the receiving gateway matches
  the route and applies head sampling. Authenticated platform relays record at
  both supervisors (sender's `CLIENT` parents receiver's `SERVER`).
- **Pub/Sub pushes:** the receiving supervisor records HTTP receipt and the
  Unix-socket gRPC handoff, parenting the consumer. Pull deliveries have no
  transport pair. Each delivery (retries included) starts a new trace linked to
  the publisher's valid `encore_traceparent`/`encore_tracestate`.
- **In-process instrumentation:** each SDK ships middleware for common
  frameworks that extracts `traceparent` so infra and user spans nest under the
  hop's `CLIENT` span; API framework endpoints and generated clients emit spans
  with `encore.endpoint.name` and stable `http.*` attributes.

## Conventions, headers, payloads, and errors

- **HTTP naming:** follow stable OTel HTTP conventions (ADR 0004). Name HTTP
  spans by method and a known low-cardinality route or URL template, otherwise
  by method alone — never literal dynamic paths.
- **Headers and payloads:** captured only where the destination's redaction
  rules are known (the hop handing a request to its service in its container,
  ADR 0009). A relay without destination rules omits raw URL values and records
  no bodies. Credential headers are `[REDACTED]` in deployed environments and
  kept locally for dashboard replay.
- **Durations:** every `SERVER` span records `http.server.request.duration`
  under its resource with `http.route`, `encore.endpoint.name` (when known),
  status, and `error.type`.
- **Errors:** rejected or failed requests carry `error.type`
  (`route_not_found`, `method_not_allowed`, `host_not_found`, `cors_rejected`,
  `unauthenticated`, `invalid_request`, `misdirected`, `middleware_rejected`,
  `middleware_failed`, or transport error). On `SERVER` spans only 5xx sets
  error status; on `CLIENT` spans 4xx/5xx or transport failure does.

## Sampling and trust boundary

- **External edge:** `traceparent` is continued from clients, but the entry
  gateway always re-decides the sampled flag (ADR 0003) using the trace ID
  hashed with a process-random key so clients cannot force sampling decisions.
  Client `tracestate` passes upstream with a continued trace and is dropped
  when starting a new trace.
- **Service and platform calls:** verified calls inherit the caller's sampled
  flag. Platform requests authenticated via `x-encore-auth` v2 force sampling
  only when `x-encore-force-trace-sample: true` is set; cron headers and
  unauthenticated public requests cannot force sampling.
- **Pub/Sub:** `encore_force_trace: true` forces sampling; otherwise the
  publisher's sampled bit decides, falling back to subscription/topic/default
  head rules when publisher context is missing or malformed.

## Considered Options

- **Deep packet inspection in gateways**: rejected — body parsing overhead and
  TLS incompatibility; bodies are scanned only for spec-declared redaction
  (ADR 0009).
- **Requiring Encore's HTTP server for tracing**: rejected — services on any
  framework must trace via middleware without swapping servers.
- **Attributing proxy spans to the destination service**: rejected — mixes
  proxy latency and instances with service work in OTLP backends.

## Consequences

- Group telemetry by emitting resource to measure the component doing the work;
  use the handler's `SERVER` resource for the observed handling service and
  `encore.target.service.name` for the logical destination even when no handler
  span exists.
- Endpoint identity is protocol-independent; third-party backends see
  `encore.endpoint.name` on Encore-instrumented spans and `http.route` on
  others.
