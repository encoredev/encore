# Duplicate frontend

Two frontends in the application declare the same name.

## Why this happens

Frontend names must be unique across the application because Encore uses them for local URLs (`http://<name>.localhost:4000/`), domain configuration, Gateway CORS origin allowlisting, and deployment targets.

A service hosting a frontend (`encore.service.json` with a `"frontend"` section) automatically contributes a frontend under the **service's** name, so an `encore.frontend.json` cannot reuse that name either.

## How to fix

1. Inspect both manifest locations reported in the diagnostic.
2. Give one of the frontends a distinct `"name"` (for example, `web` and `admin-web`).
3. If you intended a single SSR/service-hosted frontend, delete the standalone `encore.frontend.json` and keep the `"frontend"` section in `encore.service.json`.

## Related

- [ENC0050: Frontend name conflicts with a service or gateway](https://encore.dev/docs/errors/ENC0050) — a frontend colliding with a service or gateway name
- [ENC0017: Invalid frontend definition](https://encore.dev/docs/errors/ENC0017) — valid `encore.frontend.json` fields and naming rules
- [ENC0020: Overlapping roots](https://encore.dev/docs/errors/ENC0020) — nested component directories
