# API specs are stored in their native formats; endpoint extraction is a lossy inventory

A service's declared API specs (OpenAPI, GraphQL SDL, Protobuf) are stored in app
metadata **losslessly in their native forms** — canonical-JSON OpenAPI text,
verbatim SDL, compiled `FileDescriptorSet` — in `api.v1.TypeSet`. The uniform
per-endpoint entries in `Service.endpoints` are deliberately a **lossy
inventory** (name, route, methods, protocol encoding, doc/tags, provenance) and
nothing more. Any consumer that needs types, payloads, response codes, auth, or
other spec detail follows the endpoint's `api_spec` reference to the native
document; client generation reads *only* the native forms.

## Considered Options

- **Full proto model of each spec** (gnostic-style `openapi.v3` mirror; extending
  `schema.v2`/`api.v1` to OpenAPI parity): rejected. Protobuf field numbers and
  GraphQL field arguments don't fit `schema.v2` at all, and OpenAPI parity means
  a ~10× proto surface that must chase JSON Schema's evolution forever, with
  `x-*` extensions forcing embedded arbitrary JSON anyway. Meanwhile every mature
  codegen ecosystem consumes the native formats directly.
- **Best-effort typed extraction** (populate `TypedHTTPEncoding` from a partial
  JSON-Schema→`schema.v2` conversion): rejected. The runtime and gateway treat
  `TypedHTTPEncoding` as authoritative for request validation; a half-true
  encoding ("no query params" when the spec declares five) is worse than an
  honest `RawHTTPEncoding` that says "route it, don't interpret it".

## Consequences

- Do not "fix" extraction by enriching it toward spec parity — that recreates a
  second, lossy copy of the spec and reintroduces the half-truth problem.
  Enriching `schema.v2` is a separate, dashboard-driven decision if it ever
  earns its keep.
- OpenAPI-described endpoints appear as `raw_http` in metadata; the signal that
  types exist lives in the `api_spec` provenance field, not the encoding.
- Cross-protocol uniform consumers (dashboards, trace attribution) get exactly
  the inventory; anything richer must be format-aware per protocol.
