# Payloads and exceptions are log-based events

OpenTelemetry deprecates the span event API (OTEP 4430), defines no body
attributes, and carries content as opt-in log events correlated to the span.
Captured request and message content is therefore emitted as **payload events**
(`event.name = encore.payload`, body in the log record,
`encore.payload.kind`/`truncated` attributes; the size is the span's
`content-length` header), captured inline up to a fixed max size, with the
Sensitive Values the endpoint's API Spec declares redacted (ADR 0009).
Exceptions are app log records with `exception.*` attributes, printed by the
app and collected by the log collector (ADR 0007); backends receiving both
traces and logs correlate them.

## Considered Options

- **Bodies as span attributes**: rejected — no upstream convention, bodies blow
  attribute limits, and content cannot be routed or capped separately from the
  span.
- **Bodies as span events**: rejected — the API is deprecated, and events ride
  inside the span so cannot be dropped independently.
- **A reference capture mode** (`none | inline | reference`): rejected —
  sampling and the max size bound payload volume; external object storage adds
  complexity for no gain.

## Consequences

- Whether and how a body is recorded is decided per endpoint from its API spec
  and redaction rules (ADR 0009).
- Headers use stable opt-in `http.*.header.<key>` attributes, with credentials
  and headers in `Telemetry.redacted_headers` redacted in deployed environments
  and kept locally (where the dashboard replays requests from traces). DB query
  text uses stable opt-in `db.query.text` with sanitized parameters.
- Payloads can be routed, capped, or dropped independently of trace structure;
  in tail samplers they follow their trace's tail decision (ADR 0003).
