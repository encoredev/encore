# Secret declared outside a service

A service-scoped secret is declared in source code outside any service directory (no enclosing directory contains an `encore.service.json`).

## Why this happens

By default, secrets in Encore are **service-scoped**: each service owns its own secret values (`[<service>]` in `secrets.user.toml`, set with `encore secret set <service>.<Name>`), allowing two services to each have their own `APIKey` without sharing credentials. Because a service-scoped secret must belong to one specific service, Encore rejects declaring one in shared library code outside any service root.

## How to fix

Choose the approach that matches who needs the secret:

1. **Only one service needs the secret**: move the secret declaration into that service's directory (or add an `encore.service.json` if the directory is meant to be a service).
2. **Multiple services legitimately share one credential**: declare it as a **shared** secret (one app-wide value under `[shared]` in `secrets.user.toml`, granted only to services that actually read it), or **global** if every service in the app should receive it.

> **Prefer service-scoped secrets when possible**: a shared secret couples every service that reads it (rotating it affects all of them), and widening a secret's scope later is easier than narrowing it.

## Workarounds

- **Shared helper library that calls a third-party API**: instead of declaring or reading a service-scoped secret inside the shared package, declare the secret inside each calling service and pass the secret's string value as a function argument (or constructor parameter) into the shared library at call time.

## Related

- [ENC0039: Config declared outside a service](https://encore.dev/docs/errors/ENC0039) — the same scoping rule for typed configs
- [ENC0035: Infrastructure resource used outside a service](https://encore.dev/docs/errors/ENC0035) — reading secrets or other resources in shared library code
- [ENC0005: Duplicate resource](https://encore.dev/docs/errors/ENC0005) — secret names cannot mix service and shared/global scopes
- [ENC0063: Unknown secret referenced in `.env` file](https://encore.dev/docs/errors/ENC0063) — referencing secrets with `${secret:NAME}` in `.env`
