# Undefined variable in `.env` file

A value in an `.env` or `.env.local` file references `$NAME` or `${NAME}`, but no earlier line in that directory's `.env` files defines `NAME`.

## Why this happens

`ENC0049` is a **warning** reported because Encore expands `$NAME` to an empty string when `NAME` is not defined earlier in the same directory's `.env` / `.env.local` files (`.env.local` can reference variables defined in `.env` in the same directory).

Encore deliberately **does not** read variables from the host shell (such as `$HOME`, `$USER`, `$PATH`) or from Encore's own injected runtime variables (such as `$ENCORE_ROOT`). That guarantees `.env` files evaluate identically on every developer machine, in CI, and in cloud deployments.

Common causes:

- **Unescaped `$` in a value**: a bcrypt hash (`$2b$10$...`), regex anchor, or password containing `$` in an unquoted or double-quoted value was interpreted as a variable reference.
- **Wrong ordering**: `A=$B` appears above `B=foo`.
- **Expecting host shell or parent `.env` expansion**: referencing a variable from your shell or from the app-root `.env` inside a service's `.env`.

## How to fix

1. **Literal `$` character**: wrap the value in single quotes (recommended) or escape each dollar sign as `\$`:

```dotenv
# ❌ $2b and $10 are parsed as undefined variables
HASH="$2b$10$abc..."

# ✅ single quotes disable variable expansion completely
HASH='$2b$10$abc...'
# ✅ or escape `$` in double quotes
PRICE="\$100"
```

2. **Intended variable reference**: define `NAME` on an earlier line in `.env` (or `.env.local`) in the same directory.
3. **Referencing a secret**: use `${secret:SecretName}` instead of `$SecretName` (see [ENC0063](https://encore.dev/docs/errors/ENC0063)).

## Workarounds

- **Combining values with runtime environment variables**: if you need a value derived from runtime environment variables (or per-environment values), compute it in application code at startup or use a typed [Config](https://encore.dev/docs/errors/ENC0040) file with per-environment overlays (`<name>.local.config.toml`, `<name>.production.config.toml`).

## Related

- [ENC0048: Invalid `.env` file syntax](https://encore.dev/docs/errors/ENC0048) — quoting and escape rules in `.env` files
- [ENC0062: Reserved variable name in `.env` file](https://encore.dev/docs/errors/ENC0062) — reserved `ENCORE_*` variable names
- [ENC0063: Unknown secret referenced in `.env` file](https://encore.dev/docs/errors/ENC0063) — injecting Encore secrets via `${secret:NAME}`
