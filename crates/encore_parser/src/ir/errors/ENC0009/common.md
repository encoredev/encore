# Duplicate service

Two `encore.service.json` files in the application declare the same service `name`.

## Why this happens

A service's name is its unique identifier across the entire Encore application — it determines internal service-to-service URLs, local routing (`http://localhost:4000/<name>/...`), generated client modules (`encore_gen/clients/<name>`), IAM roles, secret/config scopes, and cloud deployments.

Common causes:

- **Copied service template**: duplicating an existing service directory to bootstrap a new service and forgetting to update `"name"` inside its `encore.service.json`.
- **Stale build or backup directory**: a copied or archived folder (such as `backup/` or a build output directory) containing an `encore.service.json` that is not excluded by `.gitignore` or `.encoreignore`.

## How to fix

1. Inspect the two file paths reported in the diagnostic.
2. Rename one of the services by changing `"name"` in its `encore.service.json`, and update any `clients` lists, `api.expose` rules, or SDK service lookups referencing it.
3. If the duplicate comes from a build output or archive folder rather than a real service, remove it or exclude the directory in `.encoreignore`.

## Related

- [ENC0010: Invalid service definition](https://encore.dev/docs/errors/ENC0010) — naming rules and schema for `encore.service.json`
- [ENC0020: Overlapping roots](https://encore.dev/docs/errors/ENC0020) — nesting one service directory inside another
- [ENC0041: Gateway name conflicts with a service](https://encore.dev/docs/errors/ENC0041) — services, gateways, and frontends share one namespace
- [ENC0050: Frontend name conflicts with a service or gateway](https://encore.dev/docs/errors/ENC0050) — name collision with a standalone frontend
- [ENC0065: Duplicate system test suite name](https://encore.dev/docs/errors/ENC0065) — name collision with a system test suite
