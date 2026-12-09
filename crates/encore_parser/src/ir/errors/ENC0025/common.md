# Invalid gateway definition

An `encore.gateway.json` file (or a `"gateway"` section in `encore.service.json`) could not be parsed as a valid gateway definition.

## Why this happens

A gateway defines a named public entry point with its own origin, routing rules, path handling, and CORS policy. Unknown and removed keys are rejected strictly so typos (such as `allow-headers` instead of `allow_headers`) cannot silently weaken security or misconfigure access.

Common causes:

- **Invalid or missing `name`** (in `encore.gateway.json`): must follow DNS-label rules (1–63 characters, lowercase letters, digits, and hyphens, starting with a letter, not ending with `-`, no `--`; `all` and `shared` are reserved). In a service's `"gateway"` section, omit `name` because the gateway inherits the service's name.
- **Removed `"default"` key**: apps no longer have a default gateway; remove `"default": true` and name the gateway explicitly in each expose rule.
- **Invalid `cors` configuration**:
  - `cors` may be an object or `false` (to disable gateway CORS and let backend services handle CORS themselves). Setting `"cors": true` is rejected because CORS is enabled by default.
  - CORS keys use `snake_case` (`allow_origins_with_credentials`, `allow_origins_without_credentials`, `allow_headers`, `expose_headers`).
  - `allow_origins_with_credentials` cannot contain `"*"` (and `{"unsafe": "*"}` is no longer supported); list trusted origins explicitly. Any frontend that lists this gateway in its `gateways` array is automatically allowed with credentials.
  - `allow_frontends` was removed — list the gateway in the frontend's `gateways` field instead.
- **Service-only keys in a standalone `encore.gateway.json`**: a standalone gateway runs Encore's built-in gateway binary with no custom code, so `lang`, `build`, `dev`, `test`, and middleware keys are rejected.

## How to fix

Use valid strict JSON matching the gateway schema:

```json
{
  "$schema": "https://encore.dev/schemas/gateway.schema.json",
  "name": "api",
  "cors": {
    "allow_origins_with_credentials": ["https://app.example.com"],
    "allow_origins_without_credentials": ["*"],
    "allow_headers": ["x-tenant"],
    "expose_headers": ["x-request-id"]
  }
}
```

## Workarounds

- **Running custom gateway middleware (auth, rate limiting, header injection)**: replace `encore.gateway.json` with a dedicated service's `encore.service.json` containing `"gateway": {}` (and any `cors` / `expose` options inside it, omitting `name`).
- **Dynamic per-tenant CORS origins**: set `"cors": false` on the gateway and implement origin validation in your service or gateway middleware (note that when gateway CORS is disabled, WebSocket browser origin checks also become the service's responsibility).

## Related

- [ENC0026: Duplicate gateway](https://encore.dev/docs/errors/ENC0026) — two `encore.gateway.json` files sharing a name
- [ENC0027: Infrastructure resource declared in a gateway](https://encore.dev/docs/errors/ENC0027) — declaring resources inside a standalone gateway directory
- [ENC0041: Gateway name conflicts with a service](https://encore.dev/docs/errors/ENC0041) — standalone gateway colliding with a service name
- [ENC0047: Deprecated configuration](https://encore.dev/docs/errors/ENC0047) — migrating from Encore v1's `global_cors`
- [ENC0067: Unknown frontend in gateway CORS (no longer reported)](https://encore.dev/docs/errors/ENC0067) — replacement for removed `allow_frontends`
