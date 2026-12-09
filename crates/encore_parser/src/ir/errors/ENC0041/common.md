# Gateway name conflicts with a service

A standalone gateway declared in `encore.gateway.json` has the same `name` as a service in the application.

## Why this happens

Services, gateways, and frontends share a single application-wide namespace (see also [ENC0050](https://encore.dev/docs/errors/ENC0050)). A component's name scopes its secrets, configs, and metrics, forms its local URL (`http://<name>.localhost:4000/`), and identifies it as the caller in distributed traces and policies. A standalone gateway and a service therefore cannot share the same name.

## How to fix

1. **You want that service to host the gateway (custom gateway middleware)**: delete the standalone `encore.gateway.json` and move its settings into a `"gateway"` section inside the service's `encore.service.json` (omitting `name`, which is inherited from the service):

```json
{
  "$schema": "https://encore.dev/schemas/service.schema.json",
  "name": "edge",
  "lang": "typescript",
  "gateway": {}
}
```

   Note that a gateway service cannot also declare its own `api` endpoints or cron jobs ([ENC0042](https://encore.dev/docs/errors/ENC0042)).

2. **They are separate components (a stock gateway routing to a backend service)**: give them distinct names — for example, name the gateway `"api"` and the service `"backend"` (or `"orders"`).

## Related

- [ENC0026: Duplicate gateway](https://encore.dev/docs/errors/ENC0026) — two `encore.gateway.json` files sharing a name
- [ENC0050: Frontend name conflicts with a service or gateway](https://encore.dev/docs/errors/ENC0050) — a frontend colliding with a service or gateway
- [ENC0042: Gateway service declares endpoints or cron jobs](https://encore.dev/docs/errors/ENC0042) — restrictions on service-hosted gateways
- [ENC0027: Infrastructure resource declared in a gateway](https://encore.dev/docs/errors/ENC0027) — converting a standalone gateway to a service-hosted gateway
