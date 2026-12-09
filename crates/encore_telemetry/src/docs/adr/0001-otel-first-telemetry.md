# OpenTelemetry is the telemetry model end to end

Traces, logs, and metrics are OpenTelemetry signals end to end, with OTLP as the
only wire transport, and Encore's domain is modeled on top of OpenTelemetry
rather than beside it behind a bespoke trace protocol. Consistent with OTLP, a
span is exported once it ends; Encore gives no wire semantics to an unfinished
span.

## Considered Options

- **A bespoke trace protocol internally with OTel at the edges**: rejected —
  keeps a custom protocol, parser, and translation layer alive for one
  capability (live in-progress spans) that standard OTLP backends cannot
  represent.
- **In-progress spans to Encore receivers** (exporting an OTLP span without an
  end time at start and replacing it at end): rejected — tail sampling cannot
  retract previously forwarded spans over OTLP, crashed processes leave stale
  unfinished spans, and third-party OTLP backends display duplicates.
- **Log record at span start**: rejected — a custom convention third-party
  backends see as noise.
- **Pulling in-flight spans from the process**: rejected — requires per-span
  state in Rust and is lost on crash.
- **Periodic snapshots of long-running spans**: deferred — requires per-span
  state in Rust; attributes set after start appear only on the finished span.

## Consequences

- OTLP/gRPC is used between apps and tail samplers and by default from tail
  samplers; OTLP/HTTP exporters support destinations that require HTTP.
- `encore_tail_sampler` is OTLP-native (ADR 0003).
- A request appears once its spans end; a crashed process's unfinished spans
  are never exported.
