# Proxy-spined request feed over a structured daemon event stream

Tracing is optional in the SDK, so the run UI cannot assume every request emits
spans. Instead, the **local proxy is the spine**, and the **daemon streams
structured, correlated run events** (`RunMessage` over `Workspaces.Attach`,
workspace ADR 0003) that both the TUI and the plain/NDJSON renderers consume.

## Proxy spine and trace correlation

- For every incoming HTTP request, the local proxy continues an incoming W3C
  `traceparent` or allocates a 16-byte W3C trace id and root span id, injects
  `traceparent` upstream, and emits `RequestStarted` / `RequestEnded` events
  (method, path, status, latency, service, and cold-start hold time).
- If the service emits OpenTelemetry spans or trace-tagged logs, they share the
  same trace id and correlate onto that request in `encore_run_model` (with
  single-in-flight inference as a fallback for untagged logs). If tracing is off
  or the request fails at the proxy (404, 502), the request still renders from
  the proxy spine alone.
- Pub/Sub subscription deliveries follow the same pattern using the local broker
  as their tracing-independent spine, linked to the publishing trace via OTel
  links; cron triggers enter over HTTP through the proxy.

## Push compact, pull full

- The daemon does all server-side correlation (procmgr unit state, reload
  brackets, problems, proxy records, log records) and pushes compact events
  without request/response bodies.
- When the user opens the trace inspector on a request, the TUI pulls the full
  trace (span tree, attributes, headers, payloads) on demand from the daemon's
  telemetry store.

## Considered alternatives

- **Pushing full payloads inline on the run stream**: rejected — ships large
  bodies that are rarely opened.
- **Raw stdout/stderr byte streams with client-side parsing**: rejected — keeps
  business logic in the CLI instead of the daemon and duplicates correlation
  across renderers.

## Consequences

- Every client (TUI, `--ui=plain`, `--json`, dev dashboard, `encore logs`
  replaying from the telemetry store) consumes the same semantic event model.
- Request detail degrades gracefully when tracing is disabled or incomplete.
