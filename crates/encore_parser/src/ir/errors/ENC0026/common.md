# Duplicate gateway

Two `encore.gateway.json` files declare a gateway with the same `name`.

## Why this happens

Gateway names must be unique across the application so that service `api.expose` rules, frontend `gateways` lists, SDK gateway lookups (`env.gateway(...)`), local URLs (`http://<name>.localhost:4000/`), and cloud domain assignments unambiguously identify one gateway.

(If a standalone `encore.gateway.json` shares its name with a service, Encore reports [ENC0041](https://encore.dev/docs/errors/ENC0041) instead.)

## How to fix

1. Inspect the two `encore.gateway.json` paths reported in the diagnostic.
2. Rename one of the gateways (for example, `api` and `admin`) if you want two distinct public entry points with separate route tables and CORS policies.
3. Otherwise, delete the duplicate `encore.gateway.json` and consolidate any `expose` rules and `cors` settings into the single remaining gateway manifest.

## Related

- [ENC0041: Gateway name conflicts with a service](https://encore.dev/docs/errors/ENC0041) — gateway colliding with a service name
- [ENC0050: Frontend name conflicts with a service or gateway](https://encore.dev/docs/errors/ENC0050) — gateway colliding with a frontend name
- [ENC0025: Invalid gateway definition](https://encore.dev/docs/errors/ENC0025) — valid `encore.gateway.json` fields
