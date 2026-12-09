# Invalid resource binding

An infrastructure resource was declared in a scope or syntactic position that Encore cannot statically track — such as inside a function, unbound to a variable, or outside a service when service scoping is required.

## Why this happens

Encore builds your application's infrastructure graph by statically walking module- and package-level bindings. If a resource is created inside a function, class method, conditional branch, or expression without being bound to a top-level variable, Encore cannot guarantee it exists once at startup or track which methods are called on it to compute least-privilege IAM permissions.

Common causes:

- **Declared inside a function, closure, or block**: calling `new Database(...)`, `objects.NewBucket(...)`, `secret(...)`, etc. inside a handler, factory function, or `if` statement.
- **Unbound expression**: calling a constructor without assigning it to a top-level variable (or destructuring the result instead of binding it to a single identifier).
- **Declared in a `let` or `LazyLock` in Rust**: Rust resources must be module-level `static` items built with their `const` constructors, never runtime-initialized locals or `LazyLock`/`OnceLock` wrappers.
- **Cron job or service-scoped metric declared outside a service**: cron jobs invoke an HTTP path on a specific service, and service-scoped metrics are exported under `<service>.<name>`, so neither can live outside a directory with an `encore.service.json` (metrics can opt into shared or global scope instead).

## How to fix

1. Move the resource declaration to module/package scope and bind it to a single variable (`const`/`export const` in TypeScript, package-level `var` in Go, module-level assignment in Python, module-level `static` in Rust).
2. For cron jobs, move the declaration inside the service that handles its `POST` path.
3. For metrics declared in shared code outside a service, either move the metric into a service or explicitly give it `shared` or `global` scope.
4. Make sure the file declaring the resource (especially subscriptions and cron jobs) is imported by your service's entry point so it registers at startup.

## Workarounds

- **Lazy initialization or dependency injection**: if your framework prefers injecting dependencies into constructors or handlers, still declare the resource once at module scope, then pass a permissioned handle (`db.read()`, `db.write()`, `bucket.ref<Uploader>()`, `metric.ref()`) into your constructor or DI container.
- **Factory helpers**: instead of a helper function that calls `new Database(name)`, declare each database at module scope and pass its `read()`/`write()` handle to a shared repository factory.

## Related

- [ENC0003: Invalid constructor arguments](https://encore.dev/docs/errors/ENC0003) — wrong constructor call shape or non-literal name
- [ENC0031: Secret declared outside a service](https://encore.dev/docs/errors/ENC0031) — service-scoped secrets outside a service
- [ENC0039: Config declared outside a service](https://encore.dev/docs/errors/ENC0039) — service-scoped configs outside a service
- [ENC0034: Invalid use of an infrastructure resource](https://encore.dev/docs/errors/ENC0034) — aliasing or passing a resource variable after declaration
- [ENC0035: Infrastructure resource used outside a service](https://encore.dev/docs/errors/ENC0035) — calling resource methods from shared library code
