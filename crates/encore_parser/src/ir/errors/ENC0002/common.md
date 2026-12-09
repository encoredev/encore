# Invalid resource configuration

An infrastructure resource's configuration object (or `encore.app.json`) could not be decoded into the static configuration Encore expects.

## Why this happens

Encore provisions databases, buckets, Pub/Sub topics, subscriptions, cron jobs, and caches before your code runs, so it must read every configuration option statically from source code. `ENC0002` is reported when a configuration block cannot be statically decoded — distinct from [ENC0003](https://encore.dev/docs/errors/ENC0003) (wrong constructor call shape) and [ENC0008](https://encore.dev/docs/errors/ENC0008) (a valid literal whose value is outside the allowed set).

Common causes:

- **Runtime expressions in configuration**: using a variable, environment variable (`process.env`, `os.Getenv`, `os.environ`), function call, spread (`...opts`, `**kwargs`), or computed expression where Encore requires a compile-time literal.
- **Unsupported syntax inside the config literal**: in TypeScript, ES object shorthand (`{ handler }`) or method shorthand (`decode(raw) { ... }`) instead of explicit `key: value` properties; in Python, unpacked keyword arguments (`**cfg`) or variables passed to `objects.LifecycleRule(...)` / `objects.Retention(...)`.
- **Wrong field type or missing required field**: passing a string where a boolean or integer is required, omitting a required field such as `handler` on a subscription, or passing an unsupported `migrations.source` value (must be `"drizzle"`, `"drizzle/v1"`, or `"prisma"`, or omitted for Encore's default SQL migrations).
- **Malformed `encore.app.json`**: syntax errors, invalid schema, or unknown entries in `encore.app.json`'s `features` array.

## How to fix

1. Write every infrastructure configuration value inline in the literal or statically evaluable form required by the SDK (`string`, `number`, `boolean`, array/slice, or struct/object literal). In Go fields that support constant evaluation (such as durations), compile-time constant expressions like `30 * time.Second` or `10 * cron.Minute` are also accepted; avoid runtime-dependent values.
2. In TypeScript, use explicit `key: value` properties (`{ handler: handleSignup }`, not `{ handler }`) and arrow/function expressions (`decode: (raw) => ...`) instead of method shorthand.
3. For database migrations, use a supported `source` (`"drizzle"` for Drizzle Kit's flat `.sql` layout, `"drizzle/v1"` for Drizzle v1's `{version}_{identifier}/migration.sql` layout, or `"prisma"`) or omit `source` for Encore's built-in `{version}_{name}.up.sql` format.
4. For `encore.app.json`, fix any JSON/HuJSON syntax error and remove unknown entries from `features`.

## Workarounds

- **Environment-specific behavior**: infrastructure declarations themselves must be static across environments, so you cannot branch resource config on `NODE_ENV` or environment variables. For values that legitimately vary per environment (batch sizes, timeouts, feature flags), declare a typed [Config](https://encore.dev/docs/errors/ENC0040) resource and read it at runtime instead.
- **Shared defaults across several resources**: avoid spreading a shared options object (`{ ...defaults }`). Repeat the static literal fields on each declaration — keeping infrastructure options explicit at the declaration site ensures Encore and reviewers can see every resource's exact cloud configuration.

## Related

- [ENC0003: Invalid constructor arguments](https://encore.dev/docs/errors/ENC0003) — wrong number of arguments or non-literal resource name
- [ENC0008: Invalid field value](https://encore.dev/docs/errors/ENC0008) — literal value outside the allowed range or enum set
- [ENC0004: Invalid resource binding](https://encore.dev/docs/errors/ENC0004) — resource declared inside a function or not assigned to a module-level variable
- [ENC0056: Invalid bucket lifecycle or retention config](https://encore.dev/docs/errors/ENC0056) — cloud limits on bucket lifecycle and retention rules
