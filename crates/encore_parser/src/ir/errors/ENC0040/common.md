# Unsupported config type

A config's type (or a nested type inside it, or a Request Context field's type) cannot be represented in the schema Encore derives to validate config files and wire payloads.

## Why this happens

Encore generates a strict validation schema directly from your config type so `<name>.config.toml` / `.json` files (and overlays for `local`, `test`, `development`, `preview`, and `production`) are checked before deployment. Rather than generating a loose schema that could silently accept values your code fails to decode at runtime, Encore rejects types it cannot model accurately.

Common cross-language restrictions:

- **Top-level nullable/optional config**: a config's root type cannot be nullable/optional (`T | null`, `*T`, `Option<T>`, `Optional[T]`); declare the non-null inner type directly and make individual fields optional instead.
- **Bare `Secret` as root config, or secret inside a recursive type**: a config cannot be a bare `Secret` (put it inside a config object/struct field, or declare a standalone `Secret` resource instead), and recursive types cannot contain secret fields because secrets must reside at fixed paths.
- **Request Context fields**: follow the same JSON schema rules, except they **cannot contain secret fields** because Request Context values propagate across service boundaries with every request.
- **Opaque/external/runtime-only types**: functions, channels, sets, tuples, arbitrary unions, custom JSON deserializers, `std::time::Duration` / Go `time.Duration` (use Encore's `Duration`), and external library types are rejected.

## How to fix

1. Check the diagnostic message for the exact field path and rejected type.
2. Replace unsupported types with supported primitives, structs/interfaces/dataclasses, lists/slices, string-keyed maps, or Encore's `Duration` type.
3. Move any bare top-level `Secret` into a struct/object field or use a standalone `Secret` declaration.

## Workarounds

- **Third-party value types (e.g., URLs, regexes, decimals, `time.Time`, UUIDs, or custom enums)**: store the value as a `string` in the config type (optionally constrained with a regex `pattern` or `min_len` marker) and parse it into the rich runtime type inside your service — for example, in an `onChange` / `OnChange` / `on_change` callback so hot-reloaded configs rebuild derived clients cleanly.
- **Maps with non-string keys (e.g., integer or enum keys)**: represent them as a list of `{ key, value }` structs/objects (or a string-keyed map) and build the lookup map in memory.
- **Binary data (`[]byte` / `bytes`)**: store as a base64-encoded `string` and decode on read.

## Related

- [ENC0039: Config declared outside a service](https://encore.dev/docs/errors/ENC0039) — service vs. shared vs. global config scopes
- [ENC0036: Reference to an unknown resource](https://encore.dev/docs/errors/ENC0036) — config secret fields referencing undeclared secrets, or mismatched `reqctx` named field shapes
- [ENC0006: Invalid resource name](https://encore.dev/docs/errors/ENC0006) — identifier rules for config names
