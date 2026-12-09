# Invalid API endpoint

An endpoint declared with Encore's API framework (`"type": "encore-api"` in `encore.service.json`) has invalid options, an unsupported handler signature, or a request/response field that cannot be serialized as declared.

## Why this happens

For `"type": "encore-api"` services in TypeScript and Go, Encore statically inspects every endpoint's route template, options, handler signature, and request/response types to generate the HTTP router, request validation, OpenAPI schema, and typed clients. An invalid endpoint is excluded from the service's API until fixed.

Common causes across TypeScript and Go:

- **Path parameter mismatch**: a `{param}` / `:param` in the route has no matching request field, or a wildcard (`*rest` / `{*rest}`) is not the final path segment or is not bound to a `string` field.
- **Invalid wire-location field types**: path, header, query, or cookie fields using complex/unsupported types, or a field carrying more than one wire-location marker.
- **Reserved headers**: request or response headers starting with `X-Encore-` are reserved for Encore's internal protocol.
- **Unserializable body types**: request/response fields that cannot be encoded as JSON (such as functions, channels, or unsupported duration/tag forms in Go).
- **Invalid `bodyLimit` / `BodyLimit`**: malformed byte-size limits or unsupported units.

## How to fix

1. Read the specific field, type, or option named in the diagnostic message.
2. Match every route path parameter to a request field of a supported primitive type, and place any wildcard at the end of the path.
3. Replace unserializable types with JSON-compatible primitives or structs/interfaces, and remove any `X-Encore-` custom header names.

## Workarounds

- **Non-JSON payloads, webhooks needing raw bytes, or custom HTTP streaming**: use a raw endpoint (`api.raw` in TypeScript, `api.Raw` / `api.FuncRaw` in Go) so your handler receives the raw HTTP request/response directly without JSON schema encoding.
- **Using an existing web framework (Express, Hono, Fastify, Gin, Chi, `net/http`)**: omit `"type": "encore-api"` from `encore.service.json` and document routes with an OpenAPI or HTTP passthrough spec under `"api"."specs"` instead.

## Related

- [ENC0028: Endpoint exposed without a named gateway](https://encore.dev/docs/errors/ENC0028) — naming a gateway when exposing API framework endpoints
- [ENC0014: Duplicate endpoint name](https://encore.dev/docs/errors/ENC0014) — two endpoints sharing the same name in a service
- [ENC0015: Conflicting endpoint routes](https://encore.dev/docs/errors/ENC0015) — overlapping paths or methods within a service
- [ENC0043: Endpoint uses reserved `/__encore` path](https://encore.dev/docs/errors/ENC0043) — routes cannot start with `/__encore`
