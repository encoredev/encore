# Duplicate API entry name

Two entries in a service's `api.specs` list resolve to the same entry `name`.

## Why this happens

Encore generates one typed client module per `api.specs` entry (named `<service>.<entryName>`), and GraphQL and HTTP passthrough entries also use their entry name as the endpoint name. Every entry in `api.specs` within a service must therefore have a distinct name.

When an entry omits `"name"`, Encore assigns a default:

- **OpenAPI / GraphQL / gRPC**: defaults to the entry's `"type"` (`"openapi"`, `"graphql"`, or `"grpc"`).
- **HTTP passthrough (`"type": "http"`)**: defaults to the last path segment of `"prefix"` (for example, `"/v1/web"` defaults to `"web"`).

Declaring two entries of the same type (such as two gRPC proto directories or two OpenAPI files) or two HTTP prefixes ending in the same segment without explicit `"name"` fields causes a collision.

## How to fix

Set a distinct `"name"` (valid identifier) on at least one of the colliding entries under `"api"."specs"`:

```json
{
  "name": "catalog",
  "lang": "typescript",
  "api": {
    "specs": [
      { "type": "grpc", "protos": "proto/public" },
      { "type": "grpc", "protos": "proto/internal", "name": "internal" }
    ]
  }
}
```

Consuming services then import and call each API entry separately (for example, `catalog.grpc` and `catalog.internal`).

## Related

- [ENC0014: Duplicate endpoint name](https://encore.dev/docs/errors/ENC0014) — duplicate endpoint names across or within specs
- [ENC0012: Invalid API specification](https://encore.dev/docs/errors/ENC0012) — OpenAPI, GraphQL, and gRPC spec validation
- [ENC0010: Invalid service definition](https://encore.dev/docs/errors/ENC0010) — `"api"."specs"` manifest structure
