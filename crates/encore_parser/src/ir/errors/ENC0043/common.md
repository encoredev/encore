# Endpoint uses reserved `/__encore` path

An endpoint route or HTTP passthrough prefix falls under `/__encore`, which Encore reserves for internal platform and gateway endpoints.

## Why this happens

Encore gateways intercept all paths under `/__encore` directly before forwarding requests to services — for example, health checks (`/__encore/healthz`) and Pub/Sub push delivery (`/__encore/pubsub/push/<subscription>`). Any application endpoint registered at or beneath `/__encore` would be shadowed and unreachable.

This restriction applies to every API definition mechanism:

- OpenAPI operation paths
- Encore API Framework routes
- GraphQL mount paths
- HTTP passthrough prefixes (such as `"prefix": "/__encore"`)

A broader catch-all passthrough (such as `"prefix": "/"`) is allowed: Encore still handles `/__encore/*` internally and forwards all other paths to your service.

## How to fix

Change the endpoint route, GraphQL mount path, or HTTP passthrough prefix to any path outside `/__encore` (for example, `/healthz` or `/internal/status`).

## Related

- [ENC0015: Conflicting endpoint routes](https://encore.dev/docs/errors/ENC0015) — overlapping routes within a service
- [ENC0029: Conflicting gateway routes](https://encore.dev/docs/errors/ENC0029) — overlapping routes on a gateway
- [ENC0062: Reserved variable name in `.env` file](https://encore.dev/docs/errors/ENC0062) — reserved `ENCORE_` environment variable prefix
