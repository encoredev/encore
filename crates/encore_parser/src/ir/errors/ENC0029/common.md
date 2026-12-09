# Conflicting gateway routes

Two expose rules targeting the same gateway match the same incoming request paths.

## Why this happens

All expose rules targeting a gateway — whether declared in services' `api.expose` lists, in Go API framework `//encore:api expose=...` directives, or in the gateway's own `expose` list — compile into a single route table per gateway. Because a gateway dispatches requests to backend services by path, every public path must resolve unambiguously to one service and one destination path. (Declaring the exact same rule twice is deduplicated and allowed.)

Conflicts occur whenever two path patterns cannot be distinguished structurally:

- **Identical paths**: two services both exposing `/health` or `/webhooks/stripe` on the same gateway.
- **Parameter-shape collisions**: `/users/{id}` and `/users/{userId}` conflict because parameter names do not affect route matching.
- **Overlapping rewrites**: two `src`/`dst` rules with the same `src` shape pointing to different services or destinations.
- **Non-conflicts**: literal segments take precedence over parameters and wildcards, so `/users/me` alongside `/users/{id}` and `/api/users` alongside `/api/{*rest}` do **not** conflict.

## How to fix

1. **Namespace paths on the gateway using a rewrite rule (`src`/`dst`)**: keep each service's internal routes untouched and mount them under distinct public prefixes on the gateway:

```json
{
  "api": {
    "expose": [
      { "gateway": "api", "src": "/billing/users/{id}", "dst": "/users/{id}" }
    ]
  }
}
```

2. **Split across separate gateways**: route tables are independent per gateway, so one service can expose `/users/{id}` on `api` while another exposes `/users/{id}` on `admin`.
3. **Remove unnecessary public exposure**: if one of the endpoints is only called by other backend services, remove its `api.expose` rule.

## Workarounds

- **Different HTTP methods at the same path served by two different services**: because gateway expose rules route by path rather than method, two services cannot split `GET /items` and `POST /items` on the same gateway. Either handle all methods for `/items` in the owning service (which can call the other service internally), or expose distinct public paths using `src`/`dst` rewrites.

## Related

- [ENC0015: Conflicting endpoint routes](https://encore.dev/docs/errors/ENC0015) — overlapping routes within a single service
- [ENC0068: Invalid expose rule](https://encore.dev/docs/errors/ENC0068) — other expose rule errors and warnings
- [ENC0022: Unknown gateway](https://encore.dev/docs/errors/ENC0022) — declaring gateways
