# Exposure is a gateway's routes, declared in config and naming their gateway

A service's API specs describe what it serves; where a gateway exposes it is
declared separately as **expose rules** in config. Every rule explicitly names
its gateway — an app has no implicit or default gateway.

```json
{
  "name": "blog",
  "lang": "go",
  "api": {
    "specs": [{ "type": "openapi", "spec": "openapi.yaml" }],
    "expose": [
      { "gateway": "api", "path": "/blogpost/{id}" },
      { "gateway": "api", "src": "/api/blogpost/{id}/comments", "dst": "/blogpost/comment/{id}" },
      { "gateway": "api", "grpc": ["shop.v1.ProductService", "shop.v1.OrderService.Get"] }
    ]
  }
}
```

## Expose rules

A rule takes one of three forms. Path templates use `matchit` syntax (literal
segments, `{name}`, and a final `{*name}`). Config rules route every HTTP
method:

- **`path`**: requests matching it go to the service at the same path.
- **`src` and `dst`**: requests matching `src` are rewritten to `dst` using
  parameters bound by `src` (copied as prepared, query string preserved). `dst`
  may only reference parameters bound by `src`, a catch-all fills only a
  catch-all, and `src == dst` is refused in favor of `path`.
- **`grpc`**: fully-qualified gRPC services or methods declared by the
  service's `grpc` specs, each exposed at its own path (rewrites onto gRPC
  methods are refused).

Rules may be declared in a service's `api.expose` (naming `"gateway"`) or in a
gateway's own `expose` (`encore.gateway.json` or a service's `gateway` section,
naming `"service"`). A gateway's route table merges every rule naming it:
identical rules collapse, and conflicting templates are `ENC0029`. Static
segments take precedence over parameters, which take precedence over
catch-alls. One path maps to one target service.

### Framework endpoint exposure

- Go API framework routes (`api.Service`, ADR 0023) may declare
  `Expose: []string{"api", ...}` directly in the route tree, generating a
  `path` rule restricted to that endpoint's methods (plus `HEAD` alongside
  `GET`). Merging multiple endpoints on the same path merges their methods; a
  config rule on the same path routes every method. Because the service's
  router dispatches the final path, an unexposed endpoint whose path could also
  be matched by an exposed template on the same gateway (e.g. `/items/admin`
  under `/items/{id}`) is refused (`ENC0068`) unless exposed too or covered by
  a config rule.
- Bare `expose` flags without a gateway name (such as `expose: true` in
  TypeScript `api()`) are `ENC0028`.

## Gateways and frontend CORS

- **No default gateway.** `default` is not supported on gateways. Commands
  omitting a gateway name (`encore call`, MCP `call`, system tests) target the
  app's sole gateway and require a name when multiple gateways exist.
- **Frontends list the gateways they call.** Any frontend listing a gateway in
  its `gateways` field receives that gateway's generated client and URLs (ADR
  0018) and automatically has its origins allowed with credentials by that
  gateway's CORS policy (merged with `allow_origins_with_credentials`), unless
  the gateway sets `"cors": false`. The relation is recorded on the frontend
  (`FrontendDef.gateways`).
- **CORS opt-out and credential safety.** Setting `"cors": false` disables
  gateway CORS handling so preflights and CORS headers are handled by the
  upstream service (`encore_gateway` ADR 0006). Wildcard credentialed CORS
  (`{"unsafe": "*"}`) is rejected.

## Considered Options

- **Exposure declared inside OpenAPI (`x-encore.expose`) and Protobuf
  (`(encore.expose)`)**: rejected. Specs are often generated or shared across
  deployments and describe what a service serves, not where it is exposed;
  keeping exposure in config keeps routing reviewable in one place (`x-encore`
  and `encore/annotations.proto` retain only `sensitive`).
- **Separate `cors.allow_frontends` list on each gateway**: rejected.
  Frontends are first-party components of the same app, so duplicating the
  frontend→gateway list on both sides was pure boilerplate.
- **Whole-document exposure rules and spec mount prefixes**: deferred until
  needed.

## Consequences

- `meta.v2` `GatewayRoute.service_path` and runtime `Gateway.Route.service_path`
  carry rewrite targets (`dst`); `methods` is empty except for routes generated
  solely from Go framework `Expose` declarations.
- Gateway Clients reverse-map exposed service endpoints through rewrite rules;
  endpoints whose rewrites cannot be inverted unambiguously are omitted with a
  warning.
- Partial-segment parameters (`/{id}.json`) await `matchit` suffix support.
