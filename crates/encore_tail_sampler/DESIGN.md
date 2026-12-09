# Tenant-aware tail sampler

`TailSampler::builder(Arc<dyn AdmissionResolver>)` accepts OTLP/gRPC traces and
traced `encore.payload` events. `spawn` owns plaintext HTTP/2 (h2c) transport and
public health, on `127.0.0.1:0` by default. It does not terminate inbound TLS.
Use external TLS termination or a caller-owned TLS server for secure ingress.
`spawn_services` returns `Result<(Pipeline, tonic::service::Routes), StartError>`
for an embedder-owned server. Transport lives in
`encore_telemetry::otlp::server`; neutral IDs, items, conversion and metadata
charging live in `otlp::items`. The CLI uses direct local storage, not sampling.
The optional [sampler binary](README.md) supports static and [JWT-derived policies](MULTI_TENANT.md).
Both serving modes resolve credentials before decoding OTLP bodies. The trace and
log routes share a 32-request budget and a 3-second request deadline; health is
outside the budget. Embedders still own TLS and connection limits.
JWT authentication and explicit verified-token forwarding stay in the binary;
the library neither verifies JWTs nor automatically relays inbound headers.

## Admission and revisions

`AdmissionResolver::resolve(&HeaderMap)` verifies once per request and returns
`Admission { tenant: TenantId, policy: ExportPolicy }`. TenantId is a stable,
credential-free opaque key. No request context or arbitrary tenant data survives
admission. Resolver rejections reach clients unchanged; messages must be safe.
Resolvers authorize destination targets, credential sources and ambient identity use: URL syntax validation is
**not** an SSRF allowlist. `allow_host_credentials` defaults to false: Env/Provider
secrets and AWS/Google workload auth are refused before lookup or setup, including
stale policies and custom factories. Inline configured headers remain allowed.
Opt-in permits process authority, not tenant authority; unsupported providers
remain unsupported.

`ExportPolicy { revision, sampling: SamplingPolicy, destinations:
Vec<encore_runtimecfg::pb::TelemetryDestination> }` snapshots concrete outbound
configuration. Its Debug redacts sampling text and protobuf values. Explicit
outbound secrets may be retained intentionally by policy/plan ownership; generated
protobuf Debug must not be used in diagnostics. Internal configuration/export
errors redact endpoints, headers, credentials and destination IDs.
`SamplerConfig::validate()` checks operator limits before binding/spawning;
`ExportPolicy::validate(&config)` checks those limits and concrete destinations without
clients, workers, binding or destination contact. Preflight reuses admission validation.
Sampling rules are validated at construction. Errors name operator fields or zero-based destination
indices with safe reasons, never configured values. Env/header references may resolve
only with host credentials enabled; preflight does not acquire workload credentials.
It cannot guarantee later construction, capacity, authorization or delivery.
There is no public admit-all helper: supply an explicit `Admission`.
An unconditional rate-one rule keeps every trace that reaches evaluation; an
empty destination list exports nothing.

The registry remembers the highest observed revision while a tenant is resident:

- Higher: install the whole validated policy atomically.
- Equal: accept identical values; reject a full-policy conflict.
- Lower: validate and accept telemetry without changing the resident policy.
- Invalid: reject without installing or evicting resident state.

Equality uses protobuf `PartialEq`, not bytes with unordered map serialization.
Unchanged sampling rules reuse immutable compiled predicates across destination/revision
changes. Exact duplicate destinations are rejected.

Static TOML, JWT v2, and embedders construct the same ordered sampling policy.
The binary ignores unsupported signed policy versions without weakening authentication;
see [JWT fallback](MULTI_TENANT.md#signed-jwt-contract).
Rules and filter nodes share a 256-entry budget; comparison fields and strings
share a 16 KiB UTF-8 budget. A filter evaluates against one span and its origin.
Trace-wide duration and the presence of errors use the entire observed trace;
both are computed on demand at most once per decision. Duration thresholds convert
from seconds to nanosecond precision before comparison. The first matching rule
supplies the deterministic trace-ID rate. A rule without a filter matches everything,
shadowing any later rules. No match drops the trace.

Destination preparation runs outside the global registry lock; installation
rechecks revision races. Validation and arbitrary factory construction also run
outside the route lock. Bounded reservations cover concurrent preparations.
A full pinned registry refuses new tenants before factory construction.

Observation precedes all-or-none ingest reservation, even for empty requests and
queue refusal. New traces read the **current resident policy during processing**,
not enqueue. Buffered traces snapshot sampling and routing together. Cached Keep
decisions retain their original plan for late spans/payloads;
cache hits neither re-decide nor extend TTL.
Malformed spans and nonpayload/untraced logs receive OTLP partial-success rejects.
Resources, scopes and schema URLs survive export.

Queued tenant handles, buffered snapshots (including superseded generations), and
export leases pin resident high-water state. Cached decisions retain routing only,
not a registry entry. Idle eviction forgets revisions; a subsequent
admission may establish a lower revision. Restart forgets everything. Rollback
requires a higher revision; there is no policy fetch, fallback or revocation feed.

## Immutable operator budgets

All capacities are validated before spawning; zero/overflowing capacities return
`StartError`, not a channel panic. Policies cannot change operator limits.

Defaults are documented on the [SamplerConfig](src/runtime.rs) and
[Limits](src/sampler/limits.rs) fields; the [operator README](README.md)
lists deployment defaults. `tenant_limits` bounds buffered traces, encoded bytes,
spans per trace, cached decisions and their TTL, idle wait and decision wait.
Limits force early decisions on the affected tenant's oldest trace; the global
byte cap selects the heaviest tenant's oldest trace.
Decision indexes use exact removal, bounding auxiliary indexes under churn.
Ingest reserves global and per-tenant bytes using the conservative standalone
OTLP request size of each item. The reservation stays live until the last
admitted item is dropped or converted into a separately charged export copy.
An undecided trace over its own byte cap is dropped and gets a cached Drop
decision, even with a rate-one rule. Items following a cached Keep do not buffer.
These limits do not bound RSS or all decoded/request allocations; the gRPC
message limit also applies. Oversized requests fail permanently; temporary
pressure fails retryably without accepting any of the request's valid items.

## Export ownership

Plans reuse routes by tenant **and complete protobuf destination value**, never
endpoint or rid alone. Each route delegates to the existing
`Destination<OtlpBatch>` and `Exporter`; `DestinationFactory::build` optionally
takes `&TenantId` and `&TelemetryDestination`, injecting construction without
bypassing validation, policy routing or budgets.
The built-in adapter is `destination_from_proto(config, Signal::Traces)`.

HTTP endpoints must have a root path. Explicit `/v1/traces`, `/v1/logs` and other
nonroot paths are rejected for this mixed traces/payload pipeline, not rewritten;
root endpoints support both signals. Existing TLS/header/workload restrictions
apply. Header secret references resolve at validation/client construction, not per request.
Unchanged destination values reuse clients across revisions: a revision bump alone
does not refresh header secrets. Rotate concrete destination values or restart to
rebuild. Workload auth refreshes per attempt; there is no secret-refresh service.

Factory calls are synchronous on the requesting task and may run concurrently,
including duplicate cache misses for the same tenant/config. Publication deduplicates
races and destroys unused clients outside locks before releasing reservations.
Resolver, factory and destination code must be cooperative/nonblocking. Shutdown
waits for builds/destruction, which synchronous code can delay beyond the deadline.
Factory `Unavailable` becomes retryable gRPC Unavailable; other refusals become
PermissionDenied. Factory messages are replaced by indexed redacted reasons.
Custom destinations follow `Destination<OtlpBatch>`: on an error mutate the batch
to contain only undelivered work, so partial retries do not resend confirmed signals.

A small private Delivery wraps only the remaining OtlpBatch plus tenant leases
and aggregate budget permits. Partial progress mutates that same batch across
SDK retries. No route is retained by a queued delivery: there is no
route→queue→policy→route cycle. Item/byte permits conservatively cover the initial
batch through all partial attempts. Tenant budgets are shared across live and
retired routes/revisions; configured workers and delivery holds retain them.
Each output copy reserves the encoded size of its standalone OTLP request, including
all resource and scope metadata. Grouping can reduce the actual batch size.
Effective tenant limits are capped by global limits. Output chunks wait for
aggregate and per-route room during sampling and drain. The sampler stops
reading ingress while it waits, so overload can lead to retryable ingress
refusal. One slow route can delay other routes, tenants and trace decisions
because the sampling loop is shared. Export workers release room independently;
the drain deadline bounds how long shutdown waits for the sampler. An individually
oversized item cannot acquire output-byte permits and is counted as delivery loss.

Last-plan release closes the route sender and starts a **tracked** drain. The
manager retains cancellation/completion controls for live and retired workers;
slots remain occupied through client destruction. Pinned capacity refuses new
plans retryably, without evicting live work. No SDK background drain escapes
sampler ownership. Weak route indexes retain only tenant IDs and weak references,
not independent configuration/secret copies; shutdown clears them. Routes have
independent queues, batching, timeouts and retries.
Delivery is best effort: cancellation/timeout can duplicate remotely completed
but unacknowledged writes, never exactly once or durable.

## Discard logs

Sampling policy drops log at `DEBUG`; unexpected discards log at `WARN`.
Both include verified tenant identity when available, reason, and per-signal counts. There are no sampler
counters or periodic summaries.

## Shutdown and affinity

`failure` waits while healthy, rather than inspecting status. It observes server,
sampling-task or destination-worker failure and marks owned-server health
NOT_SERVING. Call `stop` afterward to join remaining work; observed failure makes
its shutdown report unsuccessful and skips the owned-server NOT_SERVING delay. Awaited `TailSampler::stop` first reports
NOT_SERVING for `not_serving_delay`, closes transport with a 2s connection grace,
then drains the pipeline within `drain_timeout`. It joins all connections,
Hyper-created HTTP/2 streams, active/retired export workers and their destruction.
Shared [serve_otlp_grpc](../encore_telemetry/src/otlp/server.rs) documents connection
bounds, retirement and accept-error handling. Clients reconnect; health Watch
subscriptions must resubscribe. Shutdown's grace takes precedence. Persistent
Unix `EPERM` requires health-based supervision; descriptor exhaustion may reject
new peers. Slots are reserved before acceptance.
`Pipeline::stop` performs the pipeline portion. Both return `ShutdownReport`:
completed worker drain (not a loss-free delivery guarantee), deadline abandonment
or task/server failure, plus conservative
outstanding fanout-copy permits at the deadline (not unique input items).

Deadline/cancel/owner Drop abort active and queued exports; owner Drop completes
destruction asynchronously. Ordinary SDK Exporter Drop semantics are unchanged.
For `spawn_services`, the embedder must terminate connections and drop **every**
route clone before stopping the pipeline. Stopping acceptance alone retains
resolver/policy ownership.

All items of a tenant/trace must reach the same replica. Registry, buffers
and decisions are local, with no globally-latest-policy guarantee.
