# Conflicting endpoint routes

Two endpoints in the same service claim overlapping HTTP routes (the same HTTP method with path templates that can match the same incoming request).

## Why this happens

When a request arrives at a service, Encore needs an unambiguous mapping to a single endpoint for routing, tracing, telemetry attribution, and client generation. Route conflicts are checked across **all** of a service's declared API sources (OpenAPI specs, GraphQL mounts, HTTP passthrough prefixes, and Encore API Framework routes).

Overlaps include more than identical strings:

- **Parameter-shape collisions**: `GET /users/{id}` and `GET /users/{username}` conflict because parameter names do not distinguish routes — both match `GET /users/alice`.
- **Cross-spec overlaps**: an OpenAPI operation at `POST /graphql` conflicts with a GraphQL spec mounted at `/graphql`, or an `http` prefix conflicts with an OpenAPI route on the same path.
- **Wildcard collisions**: two catch-all routes with the same prefix and method conflict.
- **Non-conflicts**: different HTTP methods on the same path (`GET /users/{id}` vs `DELETE /users/{id}`) and static segments alongside parameters (`GET /users/me` vs `GET /users/{id}`) do **not** conflict, because static segments take precedence.

## How to fix

1. Inspect the two conflicting endpoints shown in the diagnostic.
2. Change one of the paths or HTTP methods so the two routes are distinct (for example, `/users/by-id/{id}` vs `/users/by-name/{username}`, or move a GraphQL endpoint to a distinct mount path).
3. If the same route is declared twice across two specs (for example, both an OpenAPI file and an HTTP passthrough prefix covering the same path), narrow the passthrough prefix or remove the duplicate declaration.

## Workarounds

- **Multiple parameters with different formats on the same URL shape** (such as numeric IDs vs slugs at `/users/{id}`): HTTP routing distinguishes paths structurally, not by regex or parameter type. Combine them into a single endpoint (`/users/{idOrSlug}`) and branch inside the handler, or put them under distinct prefixes (`/users/{id}` and `/users/by-handle/{handle}`).

## Related

- [ENC0029: Conflicting gateway routes](https://encore.dev/docs/errors/ENC0029) — two services exposing overlapping paths on the same gateway
- [ENC0014: Duplicate endpoint name](https://encore.dev/docs/errors/ENC0014) — two endpoints sharing the same name within a service
- [ENC0043: Endpoint uses reserved `/__encore` path](https://encore.dev/docs/errors/ENC0043) — reserved internal path prefix
- [ENC0068: Invalid expose rule](https://encore.dev/docs/errors/ENC0068) — private endpoint shadowed by an exposed route on a gateway
