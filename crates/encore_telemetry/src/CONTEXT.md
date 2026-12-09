# Telemetry Context

How Encore apps produce traces, logs, and metrics as OpenTelemetry signals. Encore's domain is modeled on top of OpenTelemetry; OTLP is the only transport. (_Avoid_: trace3.)

## Language

### Pipeline

**Telemetry pipeline**:
The single per-process owner of resource, processing, and OTLP export of spans, payload events, and metrics, living in `encore_telemetry` (re-exported by the SDK core as `telemetry`); gateways record edge spans with it too. Never carries log records. OTLP types come from vendored protos (`encore_telemetry::otlp`); the `opentelemetry` API crate is its only OpenTelemetry dependency.
_Avoid_: Tracer, exporter (for the whole)

**Host bridge**:
The per-language adapter that exposes that language's official OpenTelemetry API to app code, backed by Encore implementations installed as the API's globals: the tracer provider and propagator by the SDK entrypoints `start` and `run` unless the app has its own or opts out, the meter provider by the app, and offloads processing, encoding, and export to the telemetry pipeline. Every measurement crosses to the pipeline with its attributes, which aggregates it; at each collection the pipeline calls the host once to run all its observable instrument callbacks.
_Avoid_: Binding, shim

**Encore implementation**:
Encore's implementation of an OpenTelemetry API tracer provider and meter provider in a host language; there is no logger, used instead of the official SDK. Encore records through its own instances, never the API's globals; apps reach them through accessors (`tracerProvider()`, `meterProvider()`, per language). Apps record metrics through the official OpenTelemetry Metrics API, directly or through Encore metrics. In Rust it is the telemetry pipeline itself implementing the API traits.
_Avoid_: Encore provider, thin provider

**Encore metric**:
A metric declared through Encore's metrics API in a host language: a typed facade over that language's OpenTelemetry Metrics API, offering its synchronous instrument kinds (counter, up-down counter, histogram, gauge; observable instruments are the OpenTelemetry API's), recording through Encore's meter provider, under the meter `encore`, with its exported name as the instrument name: a service metric's `<service>.<name>`, a shared or global one's its declared name, so one name is one metric in the app. A declared resource, so app metadata lists it with its kind, unit, description, labels, and histogram buckets before it has data. Declared in one of three scopes, in every language. Handed to other code by reference (`ref()` in TypeScript, `reference()` in Rust), which counts as recording to it. A plain metric records without attributes; a group declares a label type whose fields are its attributes, listed in app metadata; free-form attributes are the OpenTelemetry API's.
_Avoid_: Custom metric, Encore counter

**Metric scope**:
Who records to an Encore metric. A service metric belongs to its declaring service, its name unique within that service, exported as `<service>.<name>`; only that service records to it. A shared metric has one name in the app, declared once, as a shared secret is: code in its language imports the declaration, and a service in another language binds it by name (`named`), taking the declaration's kind, labels, unit, description, and buckets; each service recording to it is tracked as using it. A global metric is declared and reused likewise, and may be recorded from any code, a library outside every service too, untracked. Every series still names the recording process's service through the resource.
_Avoid_: Metric visibility

**Export policy**:
A tenant's sampling rules and concrete outbound destinations, versioned together. New traces use the current resident revision; buffered traces retain their selected policy. Incoming authentication context is not outbound configuration.

**Delivery plan**:
The immutable outbound routing selected for a trace. Kept late arrivals retain that plan until their cached decision expires or is evicted, independent of subsequent policy revisions.

**Tenant statistics**:
Read-only per-tenant observations of admission, ingest, sampling and delivery, with independent bounded retention. Delivery counts measure destination copies, not unique input items. Unverified failures are unattributed.

**Log collector**:
The Encore-run component, a task in each supervisor, through which every app log leaves: it reads the process log files, takes records directly from components in its own process, and re-emits each record, labeled with its process, in the deploy target's console encoder on the stream it was read from, also sending it to the runtime config's logs destinations. Reads every file to the end at shutdown. Locally, in the daemon, it stores records with the locally received traces instead of printing.
_Avoid_: Log shipper, log agent

**Process log file**:
The file the process manager writes a child process's stdout and stderr to (a service, a frontend dev server, a local infra process, any other child) in CRI log format (each line stamped with its read time, stream, and partial flag), which the log collector reads at its own pace. A slow log collector never blocks the process. The process manager writes nothing else.
_Avoid_: Service log file, log buffer, spool

**Tail sampler**:
The embeddable OTLP-native library that resolves verified tenant and export-policy admissions, makes tail-sampling decisions over head-sampled spans and payload events, and delivers kept items through tenant-separated delivery plans. Export policies version sampling and concrete destinations together; the operator owns resource limits. The CLI uses a direct local receiver instead.
_Avoid_: Sampling gateway, agent

**Telemetry destination**:
An OTLP endpoint (gRPC or HTTP) one signal is sent to: traces (spans and payload events, from each process's telemetry pipeline), logs (from the log collector) and metrics (straight from each runtime, through no Encore collector) to any number the runtime config names for that signal, each sent everything, independently of the others. The provider lists are `Observability.tracing`, `.metrics`, and `.logs`; each accepts OTLP/gRPC and OTLP/HTTP variants. Native v1 metric provider fields are reserved. Legacy Encore tracing retains its wire format for sampling fallback; the OTLP runtime does not export through it. `Telemetry` holds recording controls. `TracingProvider.sampling_config` holds process-wide head rules; the first configured provider wins, falling back to legacy Encore rules or rate. A metrics provider has its own `collection_interval` (60s by default), temporality (cumulative by default), and export timeout, as an OpenTelemetry metric reader: each reader accumulates collections until its export interval, and an export it has not received within the timeout, retries included, it drops. Served by an OTLP receiver: ingestion, the daemon's local endpoint (traces, payload events, and metrics directly into its store), a vendor, or the user's receiver. Authenticated by static headers or explicit request auth: a secret header, workload AWS SigV4 (HTTP only), or a Google access token bound to approved Google telemetry endpoints (ADR 0010). A tail sampler delivers kept traces to destinations in its verified export policy.
_Avoid_: Backend, sink

**Local telemetry receiver**:
The CLI-owned OTLP server that writes valid spans, traced payload events, and metric points directly into the persistent local telemetry store. Acknowledges spans and payload events after storage, without tail sampling. Process logs use the separate log collector.
_Avoid_: Gateway, agent

**Head sampling**:
The decision whether a trace is recorded at all, made once where the trace starts (the gateway for an external request, or the runtime for traces it roots) at the ratio of the most specific **sampling rule** matching the trace's root (an endpoint over its service, a subscription over its topic, else the default ratio), deterministic on the trace ID, and carried in `traceparent`'s sampled flag. For a client's trace the gateway continues, the trace ID is first hashed with a random key of the gateway process, so a client cannot choose its trace's decision. Optional volume control in front of tail sampling, the only sampling where no tail sampler runs; ratio 1 by default, as in v1. Decided when nothing is exported too, so the flag propagates. The gateway serving a relayed public request decides after matching the route; the relay sender does not sample it.
_Avoid_: Probabilistic sampling (a tail policy)

**Sampling rule**:
A head-sampling ratio for one scope of trace roots: a service, an endpoint, a topic, or a subscription. Set per environment.
_Avoid_: Sampling policy (a tail-sampling rule)

**Tail sampling**:
A tail sampler's keep-or-drop decision over a recorded trace's spans and payload events, by its policies. Sees only head-sampled traces. Runtimes export directly to their configured destinations; an environment can route traces through a tail sampler to tail-sample them.

**Parent-based sampling**:
Runtimes following the sampled flag of the context a span continues instead of deciding: under an unsampled parent a span is non-recording.

**Non-recording span**:
A span of an unsampled trace: valid IDs that propagate, no export. Hosts report it as not recording; the core drops what they send for it.

**Encore semantic conventions**:
The Weaver registry defining every attribute, span, and event Encore emits. Stable upstream OpenTelemetry conventions are referenced as-is, and a span that is exactly a stable upstream one is imported, not re-declared; the `encore.*` namespace covers only concepts that are Encore-specific or not yet stable upstream. It lives in `crates/encore_telemetry/semconv` (`model/cloud/`, `model/local/`, `weaver.sh`) and generates `encore_telemetry::semconv` (re-exported as `telemetry::semconv`) and each host logging integration's log attribute names (the `encore.log` attribute group).
_Avoid_: Encore attributes, custom attributes

**Declared name**:
A resource's name as declared in app code (topic, subscription, bucket, Redis database). The identity Encore telemetry uses; the provider's physical name is recorded separately.
_Avoid_: Resource ID, cloud name

**Infra provider**:
The concrete backend implementing a resource (e.g. GCP Pub/Sub, SQS/SNS, NSQ, S3, GCS), recorded as a dimension alongside the declared name.
_Avoid_: Provider (ambiguous with OpenTelemetry providers)

**Log record**:
One log entry a process prints, read by the log collector. Every JSON object line is read in the Encore log format (severity, body, attributes, trace and span ids, sampled flag), whatever printed it, holding only the fields its line has; anything else is a raw record, the text as body, severity unset. One line, one record. Only a line with valid `trace_id` and `span_id` is correlated to a span. Never sampled. An exception is a log record with `exception.*` attributes.
_Avoid_: Log line, log event (for a record without an event name)

**Encore log format**:
The documented JSON line format the log collector reads every JSON object line in: no marker, one variant, reserved keys for time, severity, body, logger, trace and span ids and sampled flag, and service, and `exception.*`/`code.*` attributes following OpenTelemetry semantic conventions. Any program may print it. A reserved key whose value is not valid for it is kept as `raw.<key>`; every other key is an attribute. Encoders apply the same rule to a record's attributes: one named like a reserved key with a valid value is that field.
_Avoid_: Encore JSON, structured format

**Console writer**:
The Rust writer (`encore_telemetry::console`) printing log records on stderr in the Encore log format, used by Rust programs: the Rust SDK's logging integration, the supervisor, the gateway, and the infra proxy. Never blocks.
_Avoid_: Log sink, logger (for the writer)

**Logging integration**:
A per-language adapter for the language's logging facade (`slog.Handler`, a `log` logger, a `logging.Handler`; an Encore logger in TypeScript, which has no facade) that prints records in the Encore log format, with the current span's ids: the simple way to log in Encore's format. The integration builds the record natively and the SDK core encodes it, one encoder for every language, needing no runtime. In Python and TypeScript the app prints the line, and the runtime's own lines reach the host's logging facade through the bridge. In Go, the SDK core prints both, through the console writer Rust programs print with (`encore_log_emit`, `encore_log_print_runtime_lines`), and the adapter is installed as `slog`'s default.
_Avoid_: Log bridge, OTel log appender

**Console encoder**:
How the log collector formats a record it re-emits for the deploy target, chosen by `Environment.cloud`: `gcp` (Cloud Logging keys, output only, never parsed) on GCP, `json` (the Encore log format) elsewhere. `pretty` renders records for a terminal. `ENCORE_LOG_FORMAT` overrides it.
_Avoid_: Log format, field config

**Payload event**:
An OTel log record carrying captured content (message body, request/response body, stream chunk) correlated to its span, inline up to a fixed max size. Captured for a request matching a known endpoint whose recording is a redaction: with its Sensitive Values redacted in the first format its direction lists that its content reads as, as sent where it lists none, or locally, unless `--redact`, as sent; not captured for an endpoint with no recording (a passthrough's, a GraphQL endpoint's until its rules exist); withheld, its reason recorded without content, when redaction cannot be applied, and never captured for a Sensitive Endpoint (but locally, unless `encore run --redact`), a passthrough, or a request matching no endpoint; exported through the telemetry pipeline with spans, following its trace's sampling decision (one without a trace is dropped), to every destination; never printed. Not a log record.
_Avoid_: Body span event, payload attribute

### Environments

**Encore Cloud**:
The platform: dashboard, deploys, and the telemetry it stores. Not where an app runs.
_Avoid_: Encore Cloud (for an environment's hosting)

**Encore-hosted environment**:
An environment Encore Cloud runs in Encore's own cloud account.
_Avoid_: Encore Cloud environment

**Customer-cloud environment**:
An environment Encore Cloud provisions in the customer's own cloud account (AWS, GCP).
_Avoid_: BYOC, self-hosted (that is an environment Encore Cloud does not operate)

### Scope

**Infra telemetry**:
Telemetry describing operations on infrastructure resources (databases, topics, caches, buckets, …). The primary model. Infra spans parent on the OpenTelemetry current context, read when the operation is called, so core operations start their span before spawning any task (the current context is task-scoped).

**API telemetry**:
Telemetry describing API framework concerns (requests, auth, service-to-service calls), layered on top of infra telemetry.

**Instrumentation scope**:
Encore-owned platform instrumentation (gateway, proxy, middleware hooks, supervisor and daemon) uses `encore.runtime`; in-process SDK operations and service adapters use `encore.sdk`. User instrumentation keeps its own scope. Scope identifies the instrumentation, not the emitter or the destination. See [ADR 0006](docs/adr/0006-api-telemetry-without-dpi.md).

**Emitting resource**:
The process that recorded the telemetry: `encore.supervisor` for deployed built-in gateways and proxies, `encore.daemon` for local built-in gateways, the run proxy and workspace calls, the gateway's name for a custom gateway program, and the executing service's name for SDK telemetry (including its Workers). Logs and spans keep this identity through routing. `service.namespace` is the app slug; `service.instance.id` distinguishes instances of the same logical emitter. Exec and system-test drivers use the app identity and carry `encore.process.mode`.

**Hop**:
An instrumented gateway or proxy handoff. It records a `SERVER` span on receipt and a child **upstream span** per forwarding attempt. Local egress records one pair for a colocated call; cross-container calls record pairs at source egress and the destination listener. Platform calls relayed to other containers record both sides. A public relay sender does not add a pair. A supervisor front that only passes a request to its local custom gateway program does not add a pair.

**Edge span**:
The standard HTTP `SERVER` span at the serving public gateway, including a refusal. The serving gateway decides head sampling even when the caller supplied a sampled flag. If the request was relayed, it can continue the caller's context. Use `encore.gateway.name` on spans selecting, serving or forwarding for a known logical gateway, including its middleware, not on plain service dispatch or when no gateway matches. Health checks and allowed CORS preflights have no request spans.

**Service-to-service span**:
The HTTP `SERVER` span at egress, the destination listener, or the local run proxy. It also describes plain service dispatch for public forwarding and authenticated platform calls. It continues valid caller context; missing context starts a trace using the applicable local rule. An unverified request does not establish a logical target. Where the handler's rules are known, the proxy can record matched endpoint identity and redacted exchange data; only the handoff with those rules captures payloads. Relays without those rules omit raw URL values and do not capture bodies. For service-addressed calls, the container supervisor names the receiving span `egress to SERVICE` at egress and `ingress for SERVICE` at the destination listener.

**Upstream span**:
The standard HTTP `CLIENT` span for one forwarding attempt, under the same resource as its `SERVER` span. Its context is injected for the next hop or handler; a retry is a sibling with `http.request.resend_count`. A failed attempt can have no downstream `SERVER` span. For service-addressed calls, the container supervisor names cross-container attempts `relay to SERVICE` and local attempts `forward to SERVICE`. Other HTTP client spans use the method and a known low-cardinality URL template, otherwise the method alone. `server.address` and `server.port` describe the actual upstream peer; they do not identify the logical target.

**Logical target**:
The Encore service to which an operation is addressed, recorded as `encore.target.service.name` when known, independently of the emitting resource and the network peer. A relay addressed only to a gateway names that gateway, not an inferred service. A handler's own `SERVER` span identifies the handling service by its resource; a proxy's target can identify the intended service even when no handler span exists, but does not prove that the service was reached.

**Built-in metrics**:
The metrics Encore records without app code, each by the component observing the operation: `http.server.request.duration` by each instrumented gateway or proxy under its emitting resource in `encore.runtime`, with `http.route` and `encore.endpoint.name` where known (never the run proxy's service prefix in `http.route`); `db.client.operation.duration` by the SDK core in `encore.sdk`; child process CPU and memory by the supervisor or local daemon in `encore.runtime` (`encore.*` until upstream is stable). Messaging, cache, and bucket operations have none until upstream conventions are stable. Language runtime metrics (GC, event loop, goroutines) come from ecosystem instrumentation, not Encore.
_Avoid_: System metrics, predefined metrics

**Tracing middleware**:
A host-library adapter for an HTTP framework that extracts the gateway's context, records the service's SERVER span, and makes it active for the handler.
_Avoid_: instrumentation (that is the upstream auto-patching approach)

## Status

Stage delivering each ADR's consequences. Stages: 1 core pipeline + TS bridge; 2 tail sampler, local store + daemon; 3 folded into 2; 4 API instrumentation + payload events; 4a head sampling; 5 logs; 6 metrics; 7 Go bridge; 8 Rust + Python bridges; 9 deployed gateways; 10 devdash, semconv hardening; 11 destinations per signal, opt-in tail sampler, sampling rules, endpoint identity; 12 protobuf end to end + capture rule; 13 OpenAPI end to end; 14 GraphQL end to end; 15 auth handler credentials; 16 telemetry attribution.
| ADR | Consequence | Stage |
|---|---|---|
| 0001 | OTLP spans, exported once ended | 1 |
| 0001 | trace3 crates deleted | 2 |
| 0002 | Pipeline in SDK core, no sampling, resource, limits | 1 |
| 0002 | Parent-based sampling, non-recording spans, sampler env overrides | 4a |
| 0002 | TS bridge on `@opentelemetry/api` | 1 |
| 0002 | Go bridge | 7 |
| 0002 | Rust, Python bridges | 8 |
| 0002 | Conformance suites | 10 |
| 0003 | Tail sampler OTLP-native, tail sampling | 2 |
| 0003 | Direct local receiver, persistent store | 2 |
| 0003 | Payload events follow the trace decision | 5 |
| 0003 | Head sampling ratio, `[run.telemetry.sampling.head]` | 4a |
| 0003 | Destinations per signal, runtime config and `infra.config.json` | 11 |
| 0003 | Sampling rules | 11 |
| 0003 | devdash OTel-native | 10 |
| 0004 | Weaver registry, stable refs only | 1 |
| 0004 | `live-check` against captured OTLP | 10 |
| 0005 | Payload events, payload capture switch, `exception` events | 4 |
| 0006 | Request, auth, service-call spans; trust boundary | 4 |
| 0006 | Host middlewares | 4 |
| 0006 | Gateway edge span and edge sampling for external requests, local and deployed | 9 |
| 0006 | Gateway service-to-service span at the target, local and deployed | 9 |
| 0006 | Gateway upstream span for each attempt, local and deployed | 9 |
| 0007 | Console writer, console encoder per cloud (`json` locally) | 5 |
| 0007 | Process log files (CRI), log collector in supervisor and daemon, local store | 5 |
| 0007 | Logging integrations (`slog`, `tracing`, `logging`, TS logger) | 7, 8 |
| 0008 | Meter provider and aggregation in the pipeline, OTLP export to the metrics destinations, batched observable callbacks | 6 |
| 0008 | Encore metrics API, parsed metric resources, vendor exporters deleted | 6 |
| 0008 | Built-in metrics: gateway requests, database operations, supervisor processes | 6 |
| 0008 | Local metrics store, `encore metrics`, `infra.config.json` `metrics` | 6 |
| 0009 | No OTel globals installed; provider accessors per language | 6 |
| 0009 | TS API framework installs its context manager when none is registered | 6 |
| 0013 | `start` and `run` register the tracer provider and propagator, keeping the app's own | 6 |
| 0010 | Protobuf marks and redaction end to end; capture rule, Sensitive Endpoints, capture switch removed | 12 |
| 0010 | OpenAPI marks and redaction end to end: bodies, headers, query, path parameters | 13 |
| 0010 | GraphQL marks and redaction end to end | 14 |
| 0010 | Auth handler credentials | 15 |
| 0012 | Emitter resources, platform and SDK scopes, logical target attributes, and relay spans | 16 |
