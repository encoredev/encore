# Duplicate endpoint name

Two endpoints in the same service resolved to the same name.

## Why this happens

Within a service, every endpoint must have a unique name because Encore keys the service's endpoint map, distributed traces, service catalog, and generated client methods by endpoint name.

Endpoint names are derived from each API source:

- **OpenAPI**: each operation's `operationId`.
- **GraphQL**: the spec entry's `name` field (default `"graphql"`).
- **gRPC**: the fully-qualified service and method name (for example, `users.v1.UserService.GetUser`).
- **HTTP passthrough**: the spec entry's `name` field (defaulting to the last segment of `prefix`).
- **Encore API Framework** (`"type": "encore-api"`): the exported endpoint or method name.

Collisions happen when two operations in one OpenAPI file share an `operationId`, when two separate specs in `api.specs` define the same endpoint name, or when an API framework endpoint collides with a spec entry.

## How to fix

1. Inspect both locations reported in the diagnostic.
2. Rename one of the colliding operations:
   - In **OpenAPI**, give each operation a distinct `operationId` (for example, `getUser` and `updateUser`).
   - In **GraphQL** or **HTTP passthrough**, set a distinct `"name"` on the `api.specs` entry.
   - In **Encore's API framework**, rename one of the colliding endpoint functions/methods.

## Related

- [ENC0055: Duplicate API entry name](https://encore.dev/docs/errors/ENC0055) — two entries in `api.specs` sharing the same entry `name`
- [ENC0015: Conflicting endpoint routes](https://encore.dev/docs/errors/ENC0015) — distinct endpoints claiming overlapping HTTP paths
- [ENC0012: Invalid API specification](https://encore.dev/docs/errors/ENC0012) — OpenAPI `operationId` validation rules
