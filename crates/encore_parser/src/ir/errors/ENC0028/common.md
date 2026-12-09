# Endpoint exposed without a named gateway

An endpoint declared with Encore's API framework is marked as exposed without naming a gateway.

## Why this happens

Encore applications have no implicit default gateway — an app can have zero, one, or multiple gateways (for example, `api` for public clients and `admin` for internal operators). Marking an endpoint with `expose: true` (TypeScript) or bare `//encore:api expose` (Go) leaves Encore unable to decide which gateway should route traffic to it.

## How to fix

1. Make sure at least one gateway exists in your app (an `encore.gateway.json` such as `{ "name": "api" }` or a service's `"gateway": {}` section).
2. Explicitly name the gateway:
   - **In `encore.service.json`** (works in both TypeScript and Go): add an `"api"."expose"` rule naming `"gateway": "api"` and remove the boolean `expose: true` from code.
   - **In Go's API framework**: specify the gateway name directly in the directive (`//encore:api expose=api`), or route it via `api.expose` in `encore.service.json`.

```json
{
  "name": "users",
  "lang": "typescript",
  "type": "encore-api",
  "api": {
    "expose": [
      { "gateway": "api", "path": "/users/{id}" }
    ]
  }
}
```

3. If the endpoint should only be called service-to-service, remove the `expose` flag altogether — internal service calls do not require gateway exposure.

## Workarounds

- **Exposing a whole group of endpoints at once**: instead of listing every route individually in `api.expose`, use a wildcard rule such as `{ "gateway": "api", "path": "/users/{*rest}" }` (note that every endpoint matching that path becomes reachable on the gateway — Encore checks for accidentally shadowed private endpoints via [ENC0068](https://encore.dev/docs/errors/ENC0068)).

## Related

- [ENC0022: Unknown gateway](https://encore.dev/docs/errors/ENC0022) — referencing a gateway that has not been declared
- [ENC0068: Invalid expose rule](https://encore.dev/docs/errors/ENC0068) — expose rule errors, rewrites, and private-endpoint shadowing
- [ENC0029: Conflicting gateway routes](https://encore.dev/docs/errors/ENC0029) — two services exposing the same path on one gateway
- [ENC0045: Invalid API endpoint](https://encore.dev/docs/errors/ENC0045) — other Encore API framework endpoint rules
