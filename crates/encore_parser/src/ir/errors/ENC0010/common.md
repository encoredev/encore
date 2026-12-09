# Invalid service definition

An `encore.service.json` file could not be parsed as a valid service manifest.

## Why this happens

Every service directory contains a strict JSON `encore.service.json` file (comments and trailing commas are not allowed, unlike `encore.app.json`). Unknown top-level keys are rejected so typos fail immediately rather than silently changing runtime or deploy behavior.

Common causes:

- **Invalid JSON syntax**: trailing commas, comments, or mismatched braces.
- **Missing or invalid `name` or `lang`**: `lang` must be `"typescript"`, `"go"`, `"python"`, or `"rust"`.
- **Renamed or removed keys**:
  - `"dependencies"` was renamed to `"clients"`.
  - `"run"` was replaced by `"dev"` (and `"api": false` disables the main process for worker-only services).
  - `"api"` is now an object (`{ "specs": [...], "expose": [...] }`) or `false`, rather than an array.
  - `"expose"` on individual spec entries moved into `"api"."expose"`.
  - `"docker"` moved into `"build"` / `"start"`.
- **Worker-only service with no workers**: setting `"api": false` disables the main process, so the manifest must declare at least one entry under `"workers"`.
- **Invalid naming**: service and worker names must be valid DNS labels because Encore uses them as hostnames:
  - 1–63 characters: lowercase ASCII letters, digits, and hyphens (`-`).
  - Must start with a letter, cannot end with `-`, and cannot contain `--`.
  - Valid: `users`, `user-events`, `billing-v2`. Invalid: `Users`, `user_events`, `2fa`, `-users`, `users/v2`.
  - The names `all` and `shared` are reserved for cross-component config sections (`[all]` in env files, `[shared]` in `secrets.user.toml`).

## How to fix

Update `encore.service.json` to valid strict JSON matching the schema. Adding `"$schema"` gives real-time editor validation and autocomplete:

```json
{
  "$schema": "https://encore.dev/schemas/service.schema.json",
  "name": "orders",
  "lang": "typescript",
  "clients": ["billing"],
  "api": {
    "specs": [{ "type": "openapi", "spec": "./openapi.yaml" }],
    "expose": [{ "gateway": "api", "path": "/orders/{*rest}" }]
  }
}
```

Where an identifier is needed (such as a generated client module, Go package, Python module, or database role), Encore automatically turns hyphens into underscores (`user-events` becomes `user_events`).

## Related

- [ENC0009: Duplicate service](https://encore.dev/docs/errors/ENC0009) — two services using the same name
- [ENC0012: Invalid API specification](https://encore.dev/docs/errors/ENC0012) — errors inside a referenced OpenAPI, GraphQL, or gRPC spec
- [ENC0020: Overlapping roots](https://encore.dev/docs/errors/ENC0020) — invalid nesting of component manifests
- [ENC0053: Cron job or main-process subscription in a worker-only service](https://encore.dev/docs/errors/ENC0053) — rules when `"api": false` is set
