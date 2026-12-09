# Sampling and signal destinations

`encore_tail_sampler` is an OTLP-native library for tenant-aware tail sampling.
One `AdmissionResolver` verifies request headers and returns a credential-free
`TenantId` plus `ExportPolicy`: sampling rules and concrete protobuf telemetry
destinations versioned together. The highest resident revision controls new
traces at processing time; buffered traces and cached late Keep decisions retain
their original delivery plan. Equal-revision conflicts compare whole values,
not protobuf bytes. Unchanged sampling rules reuse immutable compiled predicates across
routing changes. Invalid and stale policies are validated before any installation.

Tenant-scoped, complete-configuration routes adapt the shared OTLP Exporter and
clients, retaining partial-signal progress across retries. No second destination
DTO or retry loop exists. Outbound secrets are intentional snapshot ownership;
incoming request context is never retained. Resolvers authorize destination
allowlists; syntax checks alone do not prevent SSRF. Mixed traces/payload HTTP
plans require root endpoints, rather than silently dropping a signal at an
explicit signal-only path.

The operator owns immutable global/per-tenant buffer and decision budgets,
aggregate output-copy/byte limits, bounded active client configurations, and
independent bounded statistics. Pinned route capacity refuses admission
retryably. Export leases pin revision residency without cycles; cached decisions
retain routing only. Active and retired workers remain owned through destruction.
Awaited stop reports completed drain, deadline abandonment or failure; Drop and
cancellation abort all owned work. Statistics distinguish sampling drops, ingest
refusal and destination losses; fanout counts copies, not unique items.

Tail sampling evaluates received spans and makes one decision for the trace and
its payload events. Policies select by status, latency, deterministic probability,
or span match, with trace-wide AND/OR. A span match correlates kind and exact
attribute constraints on one span and its own resource. Buffer limits may decide
a trace early; late items follow cached decisions. All items for a trace must
reach the same replica. Policy revisions, buffers, and decisions are local.

Head sampling decides whether a trace is recorded, once at its root: the edge for external requests, the runtime for traces it starts. The most specific matching rule wins: endpoint over service, subscription over topic, otherwise the default ratio. The ratio defaults to 1; locally it is configured in `[run.telemetry.sampling.head]`. The decision uses OpenTelemetry's ratio algorithm over the trace ID's low 56 bits `R` (W3C Trace Context Level 2 randomness): keep iff `R >= (1 - ratio) * 2^56`. At the external edge, client trace IDs are first hashed with a process-random key to prevent client-chosen decisions. Descendants follow `traceparent`'s sampled flag without re-deciding, even without export destinations. A head-dropped error cannot be recovered by tail sampling.

Runtime-configured signal destinations are independent: `Observability.tracing`, `.logs`, and `.metrics` each name any number of OTLP/gRPC or OTLP/HTTP destinations. Each receives the whole signal; absent destinations export nothing. `TracingProvider.sampling_config` holds process-wide head rules. In `infra.config.json`, `tracing.destinations` configures trace export, `tracing.sampling.ratio` and `.rules` configure head sampling, and `logs.destinations` configures log export. Logs leave through the [log collector](./0007-logs-from-process-output.md), with its own egress destinations, not through the tail sampler. Metrics export independently from each process.

The CLI owns a direct OTLP receiver, with no tail sampler. It acknowledges valid spans and traced payload events after writing them to the persistent local telemetry store; metrics are stored directly too. Process logs reach the same store through the daemon's separate log collector. The devdash reads this OpenTelemetry-native data. Local payload events follow head sampling only.

## Considered Options

- **Tail sampling left to each destination**: rejected — policy behavior would depend on each vendor.
- **Upstream OTel Collector as the tail sampler**: rejected — it cannot handle payload events; `encore_tail_sampler` provides the required policy engine.
- **Head sampling as the only sampler**: rejected — a head-dropped error cannot be retained by tail sampling.

## Consequences

- The tail sampler is an embeddable library with bounded tail buffering and a policy engine.
- Head sampling applies the most specific root rule once; descendants propagate its flag.
- Runtime config and infra config name signal destinations independently.
- Logs use the log collector's egress; metrics bypass trace collection.
- Payload events follow their trace's sampling decision.
- Local collection keeps every recorded trace in a persistent, OpenTelemetry-native store for the devdash.
