# Frontend name conflicts with a service or gateway

A standalone frontend declared in `encore.frontend.json` has the same `name` as a service or a gateway in the application.

## Why this happens

Services, gateways, and frontends share a single application-wide namespace so every component has one unambiguous identity across local URLs (`http://<name>.localhost:4000/`), CLI commands, dashboards, policies, and cloud deployments.

## How to fix

1. **The frontend is served by that service's process (SSR / Next.js / full-stack app)**: delete `encore.frontend.json` and add a `"frontend"` section directly to the service's `encore.service.json` — the frontend automatically inherits the service's name:

```json
{
  "$schema": "https://encore.dev/schemas/service.schema.json",
  "name": "web",
  "lang": "typescript",
  "frontend": {
    "gateways": ["api"]
  }
}
```

2. **They are separate components**: rename either the frontend in `encore.frontend.json` (for example, `"web-app"`) or the conflicting service/gateway.

## Related

- [ENC0018: Duplicate frontend](https://encore.dev/docs/errors/ENC0018) — two frontends sharing the same name
- [ENC0041: Gateway name conflicts with a service](https://encore.dev/docs/errors/ENC0041) — gateway colliding with a service name
- [ENC0017: Invalid frontend definition](https://encore.dev/docs/errors/ENC0017) — valid `encore.frontend.json` structure
