# Config declared outside a service

A service-scoped config is declared in source code that does not belong to any service (no enclosing directory contains an `encore.service.json`).

## Why this happens

By default, typed configs are **service-scoped**: each service owns its own `<name>.config.toml` (or `.json`) files beside its `encore.service.json`, so two services can independently define a `settings` config with different schemas and values. Without an enclosing service directory, Encore has nowhere to attach a service-scoped config.

## How to fix

1. **Config belongs to one service**: move the declaration into that service's directory (or add an `encore.service.json` if the directory is meant to be a service).
2. **Config is shared across services**: opt into **`shared`** scope (one value defined in `<name>.config.toml` beside `encore.app.json`, delivered only to services that read it) or **`global`** scope (delivered to every service without recording per-service dependencies).

## Workarounds

- **Shared library package with configurable behavior**: instead of declaring a service-scoped config inside the shared library, accept the configuration struct/object as a function or constructor parameter, and let each service declare and pass its own config snapshot (`settings()` / `settings.Get()` / `settings.value` / `SETTINGS.get()`).

## Related

- [ENC0031: Secret declared outside a service](https://encore.dev/docs/errors/ENC0031) — the same scoping rule for secrets
- [ENC0040: Unsupported config type](https://encore.dev/docs/errors/ENC0040) — supported types and validation constraints for configs
- [ENC0005: Duplicate resource](https://encore.dev/docs/errors/ENC0005) — config names cannot mix service and shared/global scopes
- [ENC0035: Infrastructure resource used outside a service](https://encore.dev/docs/errors/ENC0035) — reading configs or resources inside shared library code
