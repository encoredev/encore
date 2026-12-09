# Invalid constructor arguments

An infrastructure resource constructor was called with the wrong argument shape — for example, a missing required argument, too many arguments, a non-literal resource name, or an unrecognized option.

## Why this happens

Unlike [ENC0002](https://encore.dev/docs/errors/ENC0002) (which concerns the *contents* of a configuration object), `ENC0003` reports problems with the constructor call itself. Encore identifies every resource statically at parse time from its constructor call, so the call must supply the exact arguments the SDK defines and express the resource name as a string literal.

Common causes:

- **Non-literal resource name**: passing a variable, constant, template literal with interpolation, or function result as the resource name.
- **Wrong arity or missing type parameter**: omitting a required argument (such as the config struct in Go or the topic reference on a subscription), passing unexpected positional/keyword arguments, or omitting a required type argument (such as `Secret[str]("ApiKey")` or `Config[Settings]("settings")` in Python).
- **Duplicate or unknown chained options**: in Rust, chaining the same option method twice (such as calling `.public().public()`) or calling an unrecognized method in the builder chain.
- **Non-literal paths or spreads**: passing a variable for `migrations`, using `*args` / `**kwargs` in Python, or spreading `...args` in TypeScript.

## How to fix

1. Pass the resource name directly as a string literal (`"orders"`, `"signups"`, `"ApiKey"`).
2. Check the constructor signature for your SDK (including required type arguments like `Secret[str]` / `Config[Settings]` in Python, or required config structs in Go).
3. Remove duplicate chained options or unknown keyword/positional arguments.

## Workarounds

- **Selecting between multiple resources dynamically**: you cannot construct a resource dynamically inside a loop or from an env var (`new Bucket(envName)`). Instead, declare each known resource statically at module scope and dispatch to the right resource handle at runtime (for example, with a `switch` / `match` that returns a permissioned reference such as `bucket.ref<Uploader>()`).

## Related

- [ENC0002: Invalid resource configuration](https://encore.dev/docs/errors/ENC0002) — malformed configuration object contents
- [ENC0004: Invalid resource binding](https://encore.dev/docs/errors/ENC0004) — declaring a resource outside module/package scope
- [ENC0006: Invalid resource name](https://encore.dev/docs/errors/ENC0006) — string literal name violating Encore's naming rules
- [ENC0008: Invalid field value](https://encore.dev/docs/errors/ENC0008) — literal option value outside allowed choices
