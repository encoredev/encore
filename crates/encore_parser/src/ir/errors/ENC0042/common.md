# Gateway service declares endpoints or cron jobs

A service with a `"gateway"` section in its `encore.service.json` also declares an `"api"` section (or `"type": "encore-api"`) or a cron job.

## Why this happens

A service-hosted gateway runs gateway middleware (such as authentication, rate limiting, or header rewriting) on public traffic routed to other services — its process runs `gateway.serve(...)` rather than an application HTTP server. Because it does not serve application HTTP routes of its own, it cannot declare `api` specs/endpoints or host HTTP paths for cron jobs to invoke.

A gateway service **can** still declare and use infrastructure resources (databases, Redis, buckets, topics), read secrets and configs, set Request Context fields, call other backend services, and subscribe to Pub/Sub topics.

## How to fix

1. **Move endpoints and cron jobs into a backend service**: put your HTTP/gRPC/GraphQL endpoints and cron jobs in a regular service (without `"gateway"`), and expose its public routes on the gateway via `api.expose`.
2. **If the service is meant to be an ordinary backend service (not custom gateway middleware)**: remove the `"gateway"` section from `encore.service.json`, and create a standalone `encore.gateway.json` (with a different name — see [ENC0041](https://encore.dev/docs/errors/ENC0041)) to route public traffic to it.

## Workarounds

- **Periodic work for gateway state (e.g., refreshing JWKS or revoking cached tokens)**: either trigger refreshes from a cron job in a backend service that publishes to a Pub/Sub topic subscribed to by the gateway service (or updates a shared Redis/Postgres store), or run a background refresh loop inside the gateway process using your SDK's shutdown signal.

## Related

- [ENC0027: Infrastructure resource declared in a gateway](https://encore.dev/docs/errors/ENC0027) — why custom gateway code uses a service-hosted gateway
- [ENC0041: Gateway name conflicts with a service](https://encore.dev/docs/errors/ENC0041) — naming a standalone gateway alongside services
- [ENC0053: Cron job or main-process subscription in a worker-only service](https://encore.dev/docs/errors/ENC0053) — cron jobs also cannot live in worker-only services
