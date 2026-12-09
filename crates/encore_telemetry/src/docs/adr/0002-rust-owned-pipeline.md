# Rust owns the telemetry pipeline behind the official OTel API

Spans originate both in host code (user spans, instrumentation libraries, the API tier) and in `encore_sdk_core` (infra operations). We decided the SDK core owns one **telemetry pipeline** per process — resource, validation, limits, encoding, OTLP export, configured from runtime config — and each **host bridge** exposes its language's official OTel API backed by **Encore implementations** of its tracer provider. No language uses an official OTel SDK; the Rust host bridge implements the API traits directly on the pipeline.

- **Spans**: the host span holds only identity and accumulated attributes. Start and end each cross to Rust once; Rust generates IDs, reads clocks, encodes, and exports the span once it ends. Start returns everything the span needs, so Rust keeps no per-span state. At end, attributes cross packed into one pointer-free host buffer (offsets/lengths plus typed scalars): per-field marshalling, not the crossing, dominates FFI cost, and the buffer satisfies cgo's pointer rules without C copies.
- **Context** crosses by value (`trace_id`, `span_id`, `trace_flags`, `tracestate`): hosts pass their active context to infra operations; Rust-created entry spans (deliveries, cron) are handed to hosts as local parents.

Measured host CPU (Apple M5 Pro, single thread; Encore prototypes omit limits, events, and links, so they are lower bounds):

| | Node | Python | Go |
|---|---|---|---|
| span, 10 attributes, OTLP-encoded — official SDK + host encoding | 2511 ns | 21867 ns | 3281 ns |
| span — official SDK + Rust reading SDK spans | 3275 ns | 8696 ns | — |
| span — Encore, attributes field by field | 1591 ns | 1746 ns | 1950 ns |
| span — Encore, packed attributes | 976 ns | 1448 ns | 1117 ns |

## Considered Options

- **Two independent pipelines (host + Rust)**: rejected — duplicated resource and export config; host processors never see infra spans.
- **Host owns the pipeline**: rejected — every language re-implements Encore's export setup.
- **Official SDKs, with host encoding or a Rust processor/reader**: rejected — see table; SDK bookkeeping stays in the interpreter.

## Consequences

- **In-process SDK processors and exporters cannot attach.** The official API is the compatibility contract: user spans and instrumentation libraries nest into Encore traces, and Encore's telemetry reaches any backend only through the **telemetry destination** (ADR 0003). Anything that needs an SDK hook (custom processors, vendor exporters, in-process sampling plugins) is unsupported.
- Host SDKs depend only on the OTel API packages.
- The `opentelemetry` API crate is the only OpenTelemetry dependency; its version is part of the Rust SDK's public contract until it reaches 1.0. OTLP types come from vendored protos (`crates/encore_otlp`).
- Encore owns SDK-spec conformance for traces, verified by a conformance suite per language.
- Crash durability is best effort: unexported records die with the process; crashes surface via stderr and the platform. A span that never ends is never exported.
- Parent-based sampling: the runtime records what the edge decided. A span continuing a trace keeps its `traceparent` sampled flag; under `00` it is non-recording (valid IDs that propagate, no export, no infra spans), decided in the core alone: hosts cross at start and end as for any span and report `isRecording` from the returned flags, and the core records nothing of a `00` span. The runtime decides only for traces it roots itself (pub/sub deliveries, cron, operations with no active span), with the edge's ratio and rule (ADR 0003). A payload event of an unsampled trace is dropped at emit.
- One service per process: `service.name` is the hosted service; test/exec processes use the app name plus `encore.process.mode`.
- Host bridges never read `OTEL_*`. The pipeline honours a fixed subset as overrides on runtime config: `OTEL_RESOURCE_ATTRIBUTES`, span and attribute limits, export intervals, and the head ratio (`OTEL_TRACES_SAMPLER=parentbased_traceidratio` with `OTEL_TRACES_SAMPLER_ARG`, or `parentbased_always_on`). `OTEL_EXPORTER_*`, `OTEL_SERVICE_NAME`, and other samplers are rejected: the runtime config names the only destination, the service name is the hosted service, and the runtime is always parent-based.
