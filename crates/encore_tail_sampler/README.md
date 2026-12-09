# Encore tail sampler

One binary for OTLP/gRPC and OTLP/HTTP protobuf traces and Encore payload logs. Send ordinary logs and
metrics directly to their collector. Embedders need no binary feature.

```sh
cargo build --release -p encore-tail-sampler --features binary
cp crates/encore_tail_sampler/src/bin/config.example.toml sampler.toml
./target/release/encore-tail-sampler --config sampler.toml --check-config
./target/release/encore-tail-sampler --config sampler.toml
```

Static Linux builds are published as `image-bin/<platform>/encore-tail-sampler`
for `linux-amd64` and `linux-arm64`. `--check-config` checks local files and policy
syntax without binding or contacting collectors. Restart to apply changes.

## Configuration

The config is strict TOML, at most 1 MiB. `listen` defaults to `127.0.0.1:4317`.
Only numeric loopback listeners are allowed. The server uses plaintext HTTP/1.1
and HTTP/2; terminate TLS at a trusted local reverse proxy and keep health checks local.
HTTP accepts `POST /v1/traces` and `POST /v1/logs` with
`Content-Type: application/x-protobuf` (identity or gzip, 4 MiB compressed and
decoded). HTTP and gRPC share admission limits and sampling state.
`server_grace` defaults to `2s`. Unexpected discards log at `WARN` by default.
Set `RUST_LOG=encore_tail_sampler::discard=debug` to also log sampling drops.

`[auth]` selects inbound authentication:

- `type = "none"` (default): no authentication. Both policy sources must be `config`.
- `type = "static"`: set `header` and `value`. The entire value, including any
  scheme prefix, must match; missing and duplicate headers are rejected.
- `type = "jwt"`: set `public_key` to an Ed25519 PEM path relative to the config.
  See [the multi-tenant JWT contract](MULTI_TENANT.md).

Both `[sampling]` and `[destinations]` set `source = "config"` or `source = "jwt"`
independently. JWT sources require JWT authentication. Static sampling uses
`policy`; JWT sampling takes the policy from the signed claim.

`[[destinations.targets]]` specifies an `id`, `protocol` (`otlp_grpc` or
`otlp_http`) and root `endpoint`. With `source = "config"` all targets receive
retained telemetry. With `source = "jwt"` the list is an allowlist; the claim
selects by ID or the exact protocol and endpoint string. Only static targets may
use plaintext HTTP, and only on numeric loopback. OTLP/HTTP exports do not follow
redirects or use environment proxies.

Each target can set one outbound auth mode:

```toml
auth = { type = "none" } # default
# Or: auth = { type = "headers", headers = { "x-api-key" = "…" } }
# Or: auth = { type = "forward" }
```

`headers` sends the configured values as written. `forward` sends only the
header that authenticated the request. Forwarding requires inbound auth and a
static target. Claims cannot supply or change outbound credentials. Restrict
file permissions if the config contains secrets.

### Operational metrics

Opt in to a separate plaintext HTTP listener:

```toml
[metrics]
listen = "127.0.0.1:9464"
```

Only `GET /metrics` is served, in Prometheus text format. Only numeric IPv4 or
IPv6 loopback addresses are allowed. The endpoint does not use OTLP authentication;
keep it local. It is not served on the OTLP listener. Omitting `[metrics]`
disables the listener. `--check-config` validates the address without binding it.

Metrics are per sampler instance, across tenants and OTLP transports. Labels are
fixed; counters start at zero on restart.

| Metric (`encore_tail_sampler_` prefix) | Scope and units |
| --- | --- |
| `ingest_queued_items` | Gauge: admitted spans and payload logs pending in the ingest queue, in items. |
| `ingest_oldest_pending_age_seconds` | Gauge: seconds since enqueue of the oldest pending ingest item, zero when empty. |
| `retryable_ingress_refused_requests_total` | Counter: one per retryably refused OTLP export request, by reason, even before decoding or admission. These are not admitted-item losses. |
| `admitted_items_total` | Valid spans and payload logs admitted to the ingest queue, by signal. Excludes request refusals and records rejected before enqueue. |
| `sampled_out_items_total` | Spans and payload logs dropped by sampling policy, by signal, including late arrivals following a cached drop decision. |
| `unexpected_lost_items_total` | Terminal losses by reason: admitted items before fanout, destination copies after fanout. Includes limits, cancellation, and downstream rejection. Retries are not losses. |
| `downstream_accepted_items_total` | Destination copies acknowledged as accepted, excluding partial rejections. An acknowledgment is not proof of durable recording. |

Ingest gauges exclude requests waiting for queue space, items handed to the
sampler, buffered traces, and destination queues, exports, or retries. Age uses
the sampler's monotonic clock, not span timestamps.

Refusal reasons are `global_inflight`, `tenant_inflight` (when enabled),
`auth_unavailable`, `policy_unavailable`, `request_deadline`,
`ingress_rate_tenant_table_full`, `ingress_rate_requests`, `ingress_rate_bytes`,
`ingest_queue_full`, `ingest_bytes_full`, and `ingest_closed`. Permanent
rejections, partial rejections, and client cancellations do not contribute.

Fanout can produce several copies per admitted item, so these counters do not
form a single conservation equation. Embedded pipelines can read the same
metrics with `metrics().prometheus_text()` without opening a listener.

### Sampling

Static TOML and JWT version 2 use the same [ordered rules](MULTI_TENANT.md#ordered-sampling).
For example, to drop traces with a server span on `/health`, then keep errors,
traces at least 500 ms long, and 10% of the remainder:

```toml
[sampling]
source = "config"

[[sampling.policy.rules]]
rate = 0.0

[sampling.policy.rules.filter]
and = [
    { comparison = { field = "span.kind", op = "eq", value = 2 } },
    { comparison = { field = "span.attributes.http.route", op = "eq", value = "/health" } },
]

[[sampling.policy.rules]]
rate = 1.0

[sampling.policy.rules.filter]
or = [
    { comparison = { field = "trace.is_error", op = "eq", value = true } },
    { comparison = { field = "trace.duration", op = "gte", value = 0.5 } },
]

[[sampling.policy.rules]]
rate = 0.1
```

Buffering limits apply even to an unconditional `rate = 1.0` rule.

### Operator defaults

`sampler` inherits `SamplerConfig::default()`; nested `tenant_limits` inherits
`Limits::default()`. See their Rust field documentation for units and semantics.
Defaults include:

- In-flight OTLP requests: `max_inflight_requests` defaults to 32 globally;
  `max_tenant_inflight_requests` defaults to 16 per verified tenant in JWT mode.
- Ingest: `ingest_queue` defaults to 32,768 items; each OTLP request at most 4 MiB decoded protobuf bytes.
  `ingest_retry_delay` defaults to `"3s"` for a full item queue or byte budget
  (gRPC `RetryInfo`, HTTP `Retry-After` rounded up to whole seconds).
  Each tenant gets 128 requests and 32 MiB of decoded protobuf (encoded length)
  per one-second window, shared by traces and logs. The allowance counts input
  before record filtering, including requests whose records are all rejected.
  Ingest admission reserves the request's valid items together, waiting at most 1s.
- Destination: 64 queued batches, 512 items/batch, `100ms` batch-fill interval.
  The fixed collector path uses `fixed_collector_workers` (default 4), capped
  by `max_active_destinations`.
- Buffered traces: 256 MiB encoded bytes globally and per tenant (not an RSS limit),
  50,000 traces/tenant, 10,000 spans/trace, idle `5s`, maximum wait `30s`.
- Decisions: 100,000/tenant, 1,000,000 globally, TTL `60s`.
- Output including retries: 65,536 fanout copies / 256 MiB globally;
  8,192 copies / 32 MiB per tenant. These are copy counts, not unique inputs.
- Policy: 16 destinations, 64 KiB encoded destination config; 1,024 live destination
  workers globally, 10,000 tenant revisions, idle revision retention `600s`.
- Shutdown: `not_serving_delay=5s`, `drain_timeout=10s`.

Transport caps: 256 connections,
32 concurrent HTTP/2 streams/connection, 16 KiB header list, 4 KiB health messages.
Every connection retires
at `60s` from acceptance (GOAWAY for established HTTP/2), regardless of traffic or
PING responses, then has at most `10s` to finish streams before cancellation and
joining. Clients must
reconnect periodically; health Watch subscribers must resubscribe. The configured
shutdown grace takes precedence. Public health shares these bounds.

Acceptance waits for a connection slot before allocating another accepted socket.
Transient network/resource errors and Unix `EPERM` connection rejections retry
with a cancellation-aware `100ms` backoff. Other accept errors stop the receiver.
Repeated `EPERM` keeps retrying; use gRPC health probes rather than process-only
liveness. Descriptor exhaustion may reject new peers; clients must retry.
These limits bound connection occupancy, not connection-flood
rates or OS backlog/resource pressure; restrict network access and provision OS
limits independently.

## Deployment and shutdown

Send SIGTERM or Ctrl-C. The host marks health NOT_SERVING, continues receiving for
`not_serving_delay`, stops and joins transport/connections/stream tasks, then awaits
pipeline drain. Defaults allow up to **5 + 2 + 10 = 17 seconds** cooperatively;
configure an orchestrator termination grace of **at least 30 seconds**. Synchronous
code/runtime scheduling cannot be forcibly preempted, so this is not a hard
wall-clock guarantee. Stop routing new traffic when health becomes NOT_SERVING.

Exit codes: **0** clean drain (also help/version/successful offline check), **2**
usage/local configuration error, **1** runtime failure or drain deadline exceeded.
Shutdown logs report runtime failure and deadline exhaustion independently,
including both when they coincide. A clean drain
means currently owned work completed; it does **not** mean historical delivery was
loss-free. Queue/budget refusal, sampling and failed delivery remain possible.

Discard logs omit credentials, trace IDs, and payloads. See the
[multi-tenant example](MULTI_TENANT.md#discard-logs).

State and delivery are volatile/best effort, not durable or exactly once. Restart
loses buffered traces/decisions and pending deliveries. Use trace affinity when
running multiple processes: all spans and payload logs for a trace must reach the
same sampler. Provision memory above encoded-byte caps for decoded objects and
transport/export buffers. Monitor client refusals and downstream recording independently.
