# Unknown gateway

An expose rule, frontend `gateways` list, or system test suite `gateways` list references a gateway name that is not declared anywhere in the application.

## Why this happens

Encore does not create any implicit default gateway. Every gateway your application exposes must be declared explicitly — either as a standalone `encore.gateway.json` file or as a `"gateway"` section inside an `encore.service.json`.

Gateway names are validated wherever they are referenced:

- `encore.service.json`: the `"gateway"` field in `api.expose` rules, or `"frontend"."gateways"` for a service-hosted frontend.
- Go's Encore API Framework: `//encore:api expose=<name>`.
- `encore.frontend.json`: the `"gateways"` list.
- `encore.systest.json`: the `"gateways"` list.

Gateway names are matched verbatim (hyphens and underscores are not normalized).

## How to fix

1. **Typo in the gateway name**: compare the referenced name against the declared gateways listed in the error message and fix the spelling (for example, `"public-api"` vs `"public_api"`).
2. **No gateway declared yet**: create a stock gateway in `encore.gateway.json` (at the app root alongside a single service, or in its own sibling directory such as `gateway/encore.gateway.json`):

```json
{
  "$schema": "https://encore.dev/schemas/gateway.schema.json",
  "name": "api"
}
```

Or host a gateway with custom middleware in a dedicated service's `encore.service.json`:

```json
{
  "$schema": "https://encore.dev/schemas/service.schema.json",
  "name": "api",
  "lang": "typescript",
  "gateway": {}
}
```

3. **Service does not need public exposure**: if endpoints are only called service-to-service, remove the `api.expose` rule rather than declaring a gateway.

## Related

- [ENC0025: Invalid gateway definition](https://encore.dev/docs/errors/ENC0025) — schema and CORS options for `encore.gateway.json`
- [ENC0028: Endpoint exposed without a named gateway](https://encore.dev/docs/errors/ENC0028) — exposing an API framework endpoint without naming a gateway
- [ENC0068: Invalid expose rule](https://encore.dev/docs/errors/ENC0068) — other errors and warnings in `api.expose` rules
- [ENC0016: Unknown dependency](https://encore.dev/docs/errors/ENC0016) — unknown gateway name passed to an SDK URL lookup in code
