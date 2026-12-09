# Deprecated configuration

A configuration file contains a deprecated setting that current versions of Encore ignore.

## Why this happens

`ENC0047` is a **warning** reported when `encore.app.json` contains settings from older versions of Encore that have been replaced or stabilized and now have no effect:

1. **`global_cors` in `encore.app.json`**: replaced by per-gateway `cors` configuration in each gateway's `encore.gateway.json` (or in a service's `"gateway"` section in `encore.service.json`). Because an app can have multiple gateways with different origins, CORS is configured per gateway rather than globally.
2. **Stabilized entries in `features` in `encore.app.json`** (such as `"workers"` or `"clickhouse"`): those features are now enabled for every app by default without an opt-in flag.

## How to fix

1. **For `global_cors`**: move the settings into the `"cors"` object of each applicable gateway manifest (using the same keys) and delete `"global_cors"` from `encore.app.json`:

```json
{
  "$schema": "https://encore.dev/schemas/gateway.schema.json",
  "name": "api",
  "cors": {
    "allow_origins_with_credentials": ["https://app.example.com"],
    "allow_headers": ["x-tenant"]
  }
}
```

   Gateways without a `"cors"` key automatically allow any origin without credentials and allow any frontend listing that gateway with credentials.

2. **For stabilized `features` entries**: remove `"workers"` / `"clickhouse"` (or the entire `"features"` array once empty) from `encore.app.json`.

## Related

- [ENC0025: Invalid gateway definition](https://encore.dev/docs/errors/ENC0025) — full `cors` configuration rules for gateways
- [ENC0054: Experimental feature not enabled (retired)](https://encore.dev/docs/errors/ENC0054) — why `workers` and `clickhouse` no longer need feature flags
- [ENC0002: Invalid resource configuration](https://encore.dev/docs/errors/ENC0002) — unknown (non-stabilized) entries in `features` are reported as errors
