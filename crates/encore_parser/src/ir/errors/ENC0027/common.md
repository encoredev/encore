# Infrastructure resource declared in a gateway

An infrastructure resource (such as a database, topic, bucket, cache, config, or secret) is declared in source code inside the directory of a standalone gateway (`encore.gateway.json`).

## Why this happens

A standalone `encore.gateway.json` runs Encore's built-in gateway binary with no user application process, so it cannot execute application code or own infrastructure resources.

## How to fix

1. **You need custom gateway code that accesses infrastructure** (such as a JWT signing secret, an API-key Postgres database, a Redis rate-limit store, or a `reqctx` Field): convert the standalone gateway into a **service-hosted gateway** by replacing `encore.gateway.json` with an `encore.service.json` that includes a `"gateway"` section:

```json
{
  "$schema": "https://encore.dev/schemas/service.schema.json",
  "name": "api",
  "lang": "typescript",
  "gateway": {}
}
```

   A service-hosted gateway can declare infrastructure resources, read secrets/configs, call other services, set Request Context fields, and subscribe to Pub/Sub topics (though it cannot declare its own `api` endpoints or cron jobs — see [ENC0042](https://encore.dev/docs/errors/ENC0042)).

2. **You want a stock gateway with no custom code**: move the source file declaring the resource into a backend service directory, and expose that service's endpoints on the gateway via `api.expose`.

## Related

- [ENC0042: Gateway service declares endpoints or cron jobs](https://encore.dev/docs/errors/ENC0042) — what a service-hosted gateway can and cannot declare
- [ENC0041: Gateway name conflicts with a service](https://encore.dev/docs/errors/ENC0041) — migrating a standalone gateway into a service of the same name
- [ENC0019: Infrastructure resource declared in a frontend](https://encore.dev/docs/errors/ENC0019) — the same rule for standalone frontends
