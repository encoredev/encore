# Experimental feature not enabled (retired)

Encore no longer reports this error. Older versions of Encore reported `ENC0054` when an app used an experimental feature (such as `workers` or `clickhouse`) without opting in via `"features"` in `encore.app.json`.

## Why this happens

Both `workers` (service Workers and worker-only services) and `clickhouse` (ClickHouse analytical databases) have graduated to general availability and are now available to every Encore application automatically with no opt-in required.

## How to fix

1. Upgrade your Encore CLI and SDK to a current version to use Workers and ClickHouse directly without any feature flag.
2. Remove `"workers"` and `"clickhouse"` from `"features"` in `encore.app.json` — keeping them on newer Encore versions produces a harmless deprecation warning ([ENC0047](https://encore.dev/docs/errors/ENC0047)).

## Related

- [ENC0047: Deprecated configuration](https://encore.dev/docs/errors/ENC0047) — warning reported when stabilized features remain in `encore.app.json`
- [ENC0052: Subscription references an unknown worker](https://encore.dev/docs/errors/ENC0052) — configuring service Workers
