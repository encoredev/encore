# Overlapping roots

Two component root directories (`encore.service.json`, `encore.frontend.json`, `encore.gateway.json`, or `encore.systest.json`) are nested inside one another.

## Why this happens

Encore assigns every source file in a directory subtree to its enclosing component so that resource permissions, service dependencies, build inputs, hot restarts, and policies have a single unambiguous owner. When one component manifest sits inside another component's directory tree, ownership of files in the inner directory is ambiguous.

The one deliberate exception: a standalone **`encore.gateway.json`** may sit in the **exact same directory** as an `encore.service.json` (for example, in a single-service app rooted at the repository root), because a stock gateway has no source code of its own. However, it still cannot sit in a subdirectory or parent directory of a service.

## How to fix

Place separate components in sibling directories rather than nesting them:

```text
encore.app.json
services/
  users/
    encore.service.json     <- service "users"
    handlers/               <- part of "users"
  orders/
    encore.service.json     <- service "orders" (sibling)
web/
  encore.frontend.json      <- static frontend "web" (sibling)
gateway/
  encore.gateway.json       <- stock gateway "api" (sibling)
systests/
  encore.systest.json       <- system test suite (sibling)
```

For combined roles, use a service section instead of a nested manifest:

- **Service serving a frontend (SSR)**: add `"frontend": { ... }` to `encore.service.json` and remove the nested `encore.frontend.json`.
- **Service running gateway middleware**: add `"gateway": { ... }` to `encore.service.json` and remove the nested `encore.gateway.json`.
- **Single-service app with a stock gateway at the root**: place `encore.gateway.json` in the *same* directory as `encore.service.json` (not in a subdirectory or parent directory).

## Workarounds

- **Monorepo with an existing root `encore.service.json` when adding a second service**: move the first service's code and `encore.service.json` into a subdirectory (such as `services/api/`) so the app root holds only `encore.app.json` (plus any shared libraries) and each new service, frontend, or test suite sits cleanly as a sibling.

## Related

- [ENC0057: Invalid domain definition](https://encore.dev/docs/errors/ENC0057) — domains (`encore.domain.json`) can wrap services, but cannot be nested inside a service
- [ENC0064: Invalid system test suite definition](https://encore.dev/docs/errors/ENC0064) — system test suites must live outside service directories
- [ENC0010: Invalid service definition](https://encore.dev/docs/errors/ENC0010) — configuring `frontend` and `gateway` sections inside a service
