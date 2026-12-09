# Client generation failed

A service listed in another component's `clients` (or exposed on a gateway listed in `gateways`) has a valid API specification, but Encore could not generate a typed client from it for at least one consuming language.

## Why this happens

Client generation runs after spec parsing ([ENC0012](https://encore.dev/docs/errors/ENC0012)). Even when an OpenAPI, GraphQL, or gRPC spec is syntactically valid, some shapes cannot be represented cleanly as typed client calls in a target language.

Common causes:

- **GraphQL schema without a `Query` root type**: a partial schema fragment or federation subgraph parses as valid SDL, but typed client generation requires root query fields (or matching `.graphql` operation documents) to generate callable methods.
- **gRPC method using a bare well-known protobuf type**: using a Google well-known type such as `google.protobuf.Timestamp` or `google.protobuf.Struct` directly as a top-level RPC request or response message rather than wrapping it inside your own message type.
- **Unsupported OpenAPI schema constructs** for a target language's type generator (such as unrepresentable anonymous compositions or conflicting generated symbol names).

The diagnostic message names the target service, the `api.specs` entry index, and the consuming language whose generator failed.

## How to fix

1. Read the specific reason in the diagnostic message and update the target service's spec:
   - **GraphQL**: ensure the schema declares a `type Query { ... }` root type with at least one field, and check that consumer `.graphql` query files validate against the schema.
   - **gRPC**: wrap well-known protobuf types in a named request/response message (for example, `message GetTimeResponse { google.protobuf.Timestamp now = 1; }`).
2. Re-run `encore gen clients` (or `encore run`) to verify client generation succeeds across all consuming languages.

## Workarounds

- **Calling the service without a generated client**: remove the service from `"clients"` in the consumer's `encore.service.json` and call it directly through the SDK's HTTP service client (`serviceClient("service-name")` in TypeScript, `clients.NewServiceClient("service-name")` in Go, `encore.clients.httpx.service_client("service-name")` in Python, or `encore::clients::ServiceClient::new("service-name")` in Rust). This preserves service discovery, trace propagation, and Request Context while bypassing typed code generation.

## Related

- [ENC0012: Invalid API specification](https://encore.dev/docs/errors/ENC0012) — syntax or schema errors in OpenAPI, GraphQL, or gRPC specs
- [ENC0013: API spec file not found](https://encore.dev/docs/errors/ENC0013) — missing spec files or GraphQL query globs
- [ENC0055: Duplicate API entry name](https://encore.dev/docs/errors/ENC0055) — colliding generated client module names within a service
- [ENC0068: Invalid expose rule](https://encore.dev/docs/errors/ENC0068) — endpoints omitted from generated Gateway Clients due to partial route exposure
