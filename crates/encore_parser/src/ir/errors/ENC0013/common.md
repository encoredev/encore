# API spec file not found

A file, directory, or GraphQL query glob referenced in `encore.service.json`, `encore.frontend.json`, `encore.systest.json`, or `encore.app.json` does not exist or matched no files.

## Why this happens

Encore resolves API specification paths statically from your manifests so it can compile routes, schemas, and generated clients. `ENC0013` is reported when any of these references fail to resolve on disk:

- **Service `api.specs` entries**: `spec` (OpenAPI), `schema` (GraphQL), or `protos` (gRPC directory, or a directory containing no `.proto` files) resolved relative to the service's directory (`encore.service.json`).
- **App-level proto include roots**: a directory listed in `api.protos` in `encore.app.json` (resolved relative to the app root) does not exist or is not a directory.
- **Consumer GraphQL query configs**: a `clients` or `gateways` entry configures `"graphql"` queries, but the target service/gateway exposes no GraphQL API, exposes multiple GraphQL APIs without naming which one, names an unknown GraphQL API, or its query glob matched no `.graphql` files.

## How to fix

1. Verify the path relative to the manifest that declares it:
   - Service `api.specs` paths resolve relative to the directory containing `encore.service.json`.
   - App-level `api.protos` paths resolve relative to the directory containing `encore.app.json`.
2. For gRPC entries, point `protos` at a directory containing at least one `.proto` file (not at a single `.proto` file).
3. For GraphQL clients/gateways, verify the target service declares a `"type": "graphql"` spec (and exposes it on the gateway if consumed by a frontend), disambiguate by API name if the target has multiple GraphQL specs, and check that the query glob matches existing `.graphql` files.

```json
{
  "name": "catalog",
  "lang": "typescript",
  "api": {
    "specs": [
      { "type": "openapi", "spec": "./openapi.yaml" },
      { "type": "grpc", "protos": "./proto" }
    ]
  }
}
```

## Related

- [ENC0012: Invalid API specification](https://encore.dev/docs/errors/ENC0012) — the spec file exists, but failed to parse or validate
- [ENC0055: Duplicate API entry name](https://encore.dev/docs/errors/ENC0055) — naming multiple specs of the same type in one service
- [ENC0010: Invalid service definition](https://encore.dev/docs/errors/ENC0010) — `encore.service.json` structure and keys
