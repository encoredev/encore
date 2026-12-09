# Multi-tenant tail sampler

Run `encore-tail-sampler` with [the multi-tenant TOML example](src/bin/config.multi-tenant.example.toml).
It listens on `127.0.0.1:14337` and forwards to the collector on `127.0.0.1:14327`.
Terminate TLS at nginx and forward `Authorization` on the gRPC trace/log
export routes and OTLP/HTTP protobuf `/v1/traces` and `/v1/logs`. Keep health,
ordinary logs, and metrics off the sampler route.
The token issuer must issue policy-bearing tokens before using a JWT policy source.

## Signed JWT contract

Clients send exactly one `Authorization: Bearer <JWT>` header. The entire token
must fit 4,096 bytes, including base64/signature overhead, matching the existing
collector's limit. Only EdDSA with the configured Ed25519 key is accepted; remote
key URLs, key selection and critical/unknown header extensions are rejected.

Example payload (both sampling and destination selection from JWT):

```json
{
  "iss": "telemetry-ingestion",
  "aud": ["telemetry-ingestion"],
  "app_id": "app_0000000000000000000g",
  "env_id": "env_0000000000000000000g",
  "env_type": "production",
  "telemetry_policy": {
    "version": 2,
    "revision": 42,
    "sampling": {
      "rules": [
        {
          "filter": {"and": [
            {"comparison": {"field": "span.kind", "op": "eq", "value": 2}},
            {"comparison": {"field": "resource.attributes.service.name", "op": "eq", "value": "orders"}},
            {"comparison": {"field": "trace.duration", "op": "gte", "value": 0.5}}
          ]},
          "rate": 1
        },
        {"rate": 0.05}
      ]
    },
    "destinations": [{"id": "collector"}]
  }
}
```

Audience may also be the single string `telemetry-ingestion`; multiple audiences
are refused. App/environment IDs must be canonical, nonzero Encore EIDs with
correct resource prefixes and base32 padding. Unverified headers and telemetry
attributes never establish tenancy.

Optional `exp`, `nbf` and `iat` are integer Unix seconds and checked when present,
without clock leeway. Non-expiring tokens are accepted. Other payload fields,
duplicate credential fields and invalid version-2 policies are rejected.

`env_type` is optional signed metadata, not part of tenant identity. The claim
`telemetry_policy` is required if either source is `jwt`. Its `version` must be
`2`, and `revision` is an unsigned integer. JWT sampling requires `sampling`;
JWT destination selection requires a nonempty `destinations` array. Each entry is
`{"id":"collector"}` or `{"protocol":"otlp_grpc","endpoint":"https://otel.example.com"}`.
Every selection must exactly match an operator allowlist entry. Duplicates, unknown
targets and claim-supplied credentials are rejected. Fields for static sources are
not used and may be omitted. With both sources static, `telemetry_policy` may be omitted (revision 0).

For an authenticated JWT with policy version 1 or any unknown version, ignore the
entire policy body, including its revision and destination selections. With static destinations, use the
operator's sampling policy, or keep all if sampling is JWT-driven. Fallback is unrevisioned:
any supported policy takes precedence, including revision 0. JWT-driven destinations
still require a supported claim. Trace limits apply to fallback sampling.

At the same `revision`, the sampler compares the effective sampling and destination
policy and any forwarded credential. A difference in either is a conflict. A valid
refreshed JWT is accepted at the same revision if it is not forwarded and the
effective policy is unchanged. If the JWT is forwarded, changing its bytes requires
a higher revision. Valid older revisions cannot replace newer resident state. Roll
back using a higher revision. Buffered traces and cached decisions retain their
original routing and any forwarded credential, including late spans/payloads.

High-water state is **in-memory**, not durable anti-rollback: restart/idle eviction
forgets it. Offline non-expiring credentials cannot observe app/environment
deletion or per-environment revocation. Public-key rotation requires distributing
the replacement key, reissuing tokens and restarting; no old-key overlap exists.

## Ordered sampling

A rule has a required `rate` in [0, 1] and an optional `filter`. A rule without a
filter matches every trace, shadowing later rules. If no rule matches, the trace
is dropped. A filter is a `comparison` or a nonempty
`and` or `or` array of filters. A match requires one observed span to satisfy
the filter. The first matching rule samples the entire trace by trace ID,
including payload events. A drop never falls through; buffering limits apply
at every rate.

Each comparison has `field`, `op`, and a native scalar `value`:

| Field | Value |
| --- | --- |
| `span.kind` | OTLP kind number, e.g. 2 (server), 5 (consumer) |
| `span.status.code` | `UNSET`, `OK`, or `ERROR` |
| `span.is_error`, `trace.is_error` | Boolean; the trace field tests whether any observed span errored |
| `span.duration`, `trace.duration` | Nonnegative seconds; the trace field spans the earliest observed start to latest observed end |
| `span.name`, `scope.name` | String |
| `span.attributes.<key>`, `resource.attributes.<key>` | String, Boolean, signed integer, or double, matching the OTLP type exactly. Dots in the key are literal. |

Use `eq` and `ne`, plus `gt`, `gte`, `lt`, and `lte` for durations and numeric
attributes. Missing fields or mismatched attribute types do not match, even
with `ne`. An absent span status is `UNSET`. Trace fields have the same value
for every span at decision time.

Omit unused optional keys instead of sending `null`. Limits: 256 rules and
filter nodes combined, 16 nested filter levels, and 16 KiB of UTF-8 comparison
fields and strings combined.

## Forwarding and lifecycle

The multi-tenant example forwards the verified Authorization header to the fixed
loopback collector. Tenant-sharded workers share one transport. Set `sampler.fixed_collector_workers`
(default 4); the effective count is capped by `sampler.max_active_destinations`. Tenants on the same worker share retry delays. Jobs retain the credential and revision
admitted with them. The collector must trust the same signing key. Other routes
use the operator-configured outbound auth; the JWT cannot authorize its own
forwarding. Use HTTPS for non-loopback collectors.

Ingress concurrency defaults to 32 globally and 16 per verified app/environment.
Set `sampler.max_inflight_requests` and `sampler.max_tenant_inflight_requests`
to change these at startup. The 3-second request deadline covers body receipt and admission;
tonic's 4 MiB message cap also applies. Saturation returns retryable
RESOURCE_EXHAUSTED. Health is outside admission. These are not RSS or connection
flood-rate guarantees. Shared transport and immutable library budgets are listed
in [operator defaults](README.md#operator-defaults).

Run one replica. More replicas require trace affinity; local buffering, decisions
and policy revisions are not coordinated. Delivery is volatile/best
effort, neither durable nor exactly once.

SIGTERM/Ctrl-C marks health NOT_SERVING, waits `not_serving_delay`, joins transport
and every route clone, then drains the pipeline. Runtime failures skip the delay.
Exit 0 means clean drain/help/version/check; 2 means usage/config
error; 1 means runtime failure or drain deadline. Defaults need at least 30 seconds
of orchestrator termination grace; cooperative shutdown is not a hard deadline.
Health indicates receiver/pipeline readiness, not downstream delivery success.

## Discard logs

Unexpected discards log at `WARN` by default. Set
`RUST_LOG=encore_tail_sampler::discard=debug` to also log sampling policy drops:

```text
WARN discard: app_id=app_0000000000000000000g env_id=env_0000000000000000000g reason=tenant_output_budget spans=12 logs=3
DEBUG discard: app_id=app_0000000000000000000g env_id=env_0000000000000000000g reason=sampling_policy spans=4 logs=1
```

Rejected admission policies are warnings, not sampling decisions. Delivery counts
are per destination copy.
Requests rejected before the tenant or record counts are known have no discard
line; use the OTLP response to diagnose them. Logs exclude tokens, trace IDs,
endpoints, and payloads. Optional [operational metrics](README.md#operational-metrics)
are aggregated across tenants.
