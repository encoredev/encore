# Metrics are recorded through the OTel Metrics API and exported straight to their destinations

Apps record metrics through their language's official OpenTelemetry Metrics API, backed by Encore's meter provider. Encore metrics, declared resources with a scope (service, shared, global) and typed labels in every language, are a facade over that API offering its synchronous instruments (counter, up-down counter, histogram, gauge), with no path of their own to the core. Every measurement crosses to the telemetry pipeline with its attributes, and the pipeline aggregates (one implementation of sums, gauges, histograms, exemplars, and the cardinality limit for every language). Runtimes export OTLP metrics straight to each of their metrics destinations, any number, each sent every collection independently of the others, as the OpenTelemetry SDK's metric readers on one meter provider; no Encore collector sits in between, since metrics need no sampling decision. Ecosystem instrumentation (`otelhttp`, runtime metrics) works unchanged once given Encore's meter provider (ADR 0011), and vendor-specific exporters are not built into the core: a backend without OTLP is reached through an OpenTelemetry Collector.

## Considered Options

- **Only the OTel API, no Encore metrics**: rejected — loses declared metrics in app metadata, scopes, and typed labels.
- **Encore metrics with their own path to the core**: rejected — two recording paths; the facade keeps one.
- **Aggregation in each host, the core reading totals (v1)**: rejected — four aggregators to keep equal; measured 15–25 ns per measurement faster in Go and TypeScript, slower in Python.
- **A shared-memory measurement ring drained by the core**: rejected — no faster than host aggregation single-threaded, slower under contention (Go, 8 goroutines: 57 vs 23 ns), and the drainer fell behind.
- **Metrics through the tail sampler**: rejected — a proxy with nothing to decide.
- **Vendor exporters in the core (GCP, CloudWatch, Datadog, Prometheus remote write)**: rejected — one export path; the OpenTelemetry Collector covers them.

## Consequences

- Attribute lookup dominates a measurement's cost; TypeScript passes attributes as a string, never as an object (382 vs 192 ns on Node).
- Observable instruments' callbacks run in one call into the host per collection; in TypeScript a collection waits for one event-loop turn.
- Each metrics destination chooses its export interval (60s by default) and temporality (cumulative by default). Readers with the same interval and temporality share conversion; each reader accumulates collections until its deadline. `OTEL_METRIC_EXPORT_INTERVAL` and `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE` override every destination's settings. Temporality is how points travel, not part of a metric's definition.
- Collections never wait on delivery. Each destination drops an export it has not received within the export timeout (`OTEL_METRIC_EXPORT_TIMEOUT`, 30s), retries included, counted as a failed export; the last export at shutdown is waited on up to that timeout.
- A histogram's buckets are part of its definition: the explicit boundaries it declares (Encore metrics' `buckets`, the OTel API's advisory boundaries), else OpenTelemetry's defaults. No setting changes them.
- Encore metrics record through the OTel API; the resource names the service rather than a `service` label.
- Each instrument keeps at most 2000 attribute sets per collection interval, and a cumulative destination at most 2000 of a synchronous instrument's over their lifetime; the rest go to the `otel.metric.overflow` series.
- A service metric is exported as `<service>.<name>`, a shared or global one as declared: an Encore metric's name is unique in the app, so `encore metrics` merges a shared or global one's series across the services recording it. Every other metric, the built-in ones in the meter `encore` too, is each service's.
- Locally the daemon's OTLP endpoint receives metrics into its store, beside directly stored spans and payload events, keeping a bounded window; `encore metrics` reads it. The tail sampler never receives metrics.
