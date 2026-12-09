# Invalid expose rule

An expose rule in `encore.service.json` (`api.expose`), `encore.gateway.json` (`expose`), or an Encore API framework service references an unknown target, rewrites a gRPC route, accidentally exposes a private endpoint, or cannot be mapped cleanly to a Gateway Client.

## Why this happens

Expose rules map public gateway routes to service endpoints:

```json
{
  "api": {
    "expose": [
      { "gateway": "api", "path": "/users/{id}" },
      { "gateway": "api", "src": "/api/{*rest}", "dst": "/{*rest}" },
      { "gateway": "api", "grpc": ["shop.v1.ProductService"] }
    ]
  }
}
```

`ENC0068` covers both hard **errors** and actionable **warnings**:

### Errors

- **Unknown service**: a rule in a gateway's own `expose` list names a `"service"` that does not exist in the app.
- **Unknown gRPC service or method**: a `"grpc"` rule names a fully-qualified gRPC service (`shop.v1.ProductService`) or method (`shop.v1.ProductService.List`) not served by the service's `grpc` entries in `api.specs`. (A service defined in `.proto` files but omitted from the entry's `services` filter list is not served.)
- **Rewritten gRPC method**: gRPC clients always send requests to canonical paths (`/package.Service/Method`), so a `src`/`dst` path rewrite cannot target a gRPC method.
- **Private API framework endpoint shadowed by an exposed route**: a private endpoint on the same service has a route template matched by another endpoint's exposed route on the same gateway (for example, private `/items/admin` under exposed `/items/{id}` — a URL-encoded request like `/items/%61dmin` could reach it).

### Warnings

- **Unmatched `dst` path**: `dst` points to a path that does not match any route declared in the service's `api.specs` (often a typo or missing leading prefix).
- **Endpoint omitted from generated Gateway Client**: a rule only exposes a *subset* of an endpoint's route (such as exposing `/users/me` when the endpoint is `/users/{id}`), or binds a parameter in `src` that is unused in `dst`, so Encore cannot compute a single unambiguous public URL for the generated Gateway Client.

## How to fix

1. **Unknown service / gRPC symbol**: check the exact service name or fully-qualified protobuf `<package>.<Service>` / `<package>.<Service>.<Method>` name, and verify the service is included in the `grpc` spec entry's `services` list (if set).
2. **gRPC rewrite**: replace the `src`/`dst` rule with a `"grpc": ["shop.v1.ProductService"]` rule.
3. **Private endpoint shadowed by an exposed route**: either expose the shadowed endpoint explicitly on the gateway too (and authenticate/authorize inside it), or move it to a non-overlapping path (such as `/internal/items/admin`).
4. **Unmatched `dst` or omitted Gateway Client endpoint**: align `dst` with the route path declared in your spec, and match the full route template (`src` parameters mapped 1-to-1 to `dst`) so the Gateway Client can generate a typed method for it.

## Workarounds

- **Intentionally exposing a single static path of a parameterized endpoint** (such as `/users/me` without exposing `/users/{id}`): the warning only affects typed Gateway Client generation for that endpoint — gateway routing still forwards `/users/me`. If you also want a typed Gateway Client method, add a dedicated `/users/me` operation to your API spec.

## Related

- [ENC0022: Unknown gateway](https://encore.dev/docs/errors/ENC0022) — naming an undeclared gateway in an expose rule
- [ENC0028: Endpoint exposed without a named gateway](https://encore.dev/docs/errors/ENC0028) — exposing an API framework endpoint without naming a gateway
- [ENC0029: Conflicting gateway routes](https://encore.dev/docs/errors/ENC0029) — two expose rules colliding on the same gateway
- [ENC0021: Client generation failed](https://encore.dev/docs/errors/ENC0021) — typed client generation failures
