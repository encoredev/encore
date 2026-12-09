# Invalid API specification

An API spec declared in a service's `encore.service.json` under `api.specs` failed to parse or violates an Encore requirement.

## Why this happens

Encore parses OpenAPI, GraphQL, and gRPC specifications at build time to build the service catalog, configure gateway routing, validate policies, and generate typed service and gateway clients. Any syntax error or unsupported construct in the spec prevents Encore from understanding the service's API contract.

Common causes by spec type:

- **OpenAPI (`"type": "openapi"`)**:
  - The file is not valid YAML or JSON, or uses Swagger 2.0 instead of OpenAPI 3.x.
  - An operation is missing an `operationId`, or its `operationId` is not a valid identifier (Encore uses `operationId` as the endpoint and generated method name).
  - The document contains an external `$ref` pointing to another file or URL. Declared OpenAPI specs must be self-contained.
- **GraphQL (`"type": "graphql"`)**:
  - The schema file is not valid GraphQL SDL.
  - The schema contains executable definitions (`query`, `mutation`, `subscription` operations, or `fragment` definitions) instead of type-system definitions only (`type`, `input`, `interface`, `enum`, `union`, `scalar`, `schema`, `directive`).
- **gRPC (`"type": "grpc"`)**:
  - A `.proto` file failed to compile (syntax error, unknown type, invalid option).
  - An `import` could not be resolved within the entry's `protos` directory or app-level include roots (`api.protos` in `encore.app.json`), or the same import path exists in more than one root (ambiguous resolution).
  - An entry in `"services"` names a gRPC service that does not exist in the compiled `.proto` files.

## How to fix

1. Check the diagnostic message and source location for the exact spec failure.
2. **OpenAPI**: ensure `openapi: 3.0.x` or `3.1.x`, add a unique identifier `operationId` to every operation (such as `getUser` or `list_orders`), and inline external `$ref`s.
3. **GraphQL**: keep client operations/fragments in separate `.graphql` query files (referenced from a consumer's `clients` or `gateways` config) and keep only SDL type definitions in the service's schema file.
4. **gRPC**: configure shared `.proto` include roots under `"api": { "protos": ["proto/common"] }` in `encore.app.json`, ensure import paths are unambiguous across roots, and match `"services"` entries to the fully-qualified `<package>.<ServiceName>` declared in the `.proto` files.

## Workarounds

- **Multi-file OpenAPI specs**: if you author an OpenAPI spec split across multiple files with external `$ref`s, bundle it into a single self-contained file as part of your workflow (for example, `npx @redocly/cli bundle api/root.yaml -o openapi.yaml`) and point `api.specs` at the bundled file.
- **Untyped or legacy HTTP services**: if a service does not yet have a valid OpenAPI spec, you can temporarily declare an HTTP passthrough spec (`{ "type": "http", "prefix": "/api" }`) to route traffic through Encore while you migrate to a typed spec.

## Related

- [ENC0013: API spec file not found](https://encore.dev/docs/errors/ENC0013) — referenced spec file, proto directory, or query glob does not exist
- [ENC0014: Duplicate endpoint name](https://encore.dev/docs/errors/ENC0014) — duplicate `operationId` or endpoint name within a service
- [ENC0021: Client generation failed](https://encore.dev/docs/errors/ENC0021) — spec parsed, but typed client generation failed for a dependent language
- [ENC0044: Invalid sensitive annotation in API spec](https://encore.dev/docs/errors/ENC0044) — malformed `x-encore` sensitive annotations in OpenAPI
