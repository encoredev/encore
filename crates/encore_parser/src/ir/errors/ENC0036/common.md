# Reference to an unknown resource

A `named` binding (or a secret field inside a config type) references a resource that does not exist with a matching kind, scope, or shape anywhere in the application.

## Why this happens

A `named` binding (`Named` in Go) connects a file or service to a resource declared elsewhere — even in another service or language — without re-declaring it or importing the owning service's code. Because `named` does not provision infrastructure itself, there must be a matching primary constructor declaration somewhere in the app.

Additional matching rules by resource kind:

- **Kind must match**: `Database.named("orders")` from Postgres only matches a Postgres `Database("orders")`, not a Redis or ClickHouse database with that name.
- **Metrics**: a `named` metric must reference a `shared` or `global` metric with the exact same instrument kind (counter, gauge, histogram), scope, and label schema.
- **Request Context fields**: a `named` (`Named` in Go) field must use a type with the **same JSON wire shape** as the primary declaration (local type names and comments may differ across languages, but field names and value types must match).
- **Secrets**: a `named` secret (such as `Secret[str].named("...")` in Python) can only bind to a **shared** secret. Service-scoped secrets belong exclusively to their declaring service, and global secrets cannot be bound by name.
- **Config secret fields**: a secret field inside a config type references a secret declared in code within the **same scope** — a service config references that service's own secret, a shared config references a shared secret, and a global config references a global secret.

## How to fix

1. Check the resource name for typos and ensure the resource is declared once with its primary constructor (`new Database`, `postgres.NewDatabase`, `Topic::new`, etc.).
2. Verify the resource kind matches (for example, `storage/postgres` vs `storage/redis` vs `storage/clickhouse`, or `Topic` vs `OrderedTopic`).
3. For **Request Context fields**, align the field names and types (JSON serialization shape) between the primary `Field` declaration and every `named` binding.
4. For **secrets and config secret fields**, make sure the secret is declared with matching scope (service-scoped in the same service, or `shared` / `global` when referenced from a shared/global config or another service).

## Workarounds

- **System tests accessing a service's resource**: system test suites (`encore.systest.json`) cannot declare new resources ([ENC0066](https://encore.dev/docs/errors/ENC0066)) and instead use `named` bindings. If `ENC0036` fires in a system test, check that the resource is declared in an active service directory (and that the service's file has no parse errors hiding its declaration).

## Related

- [ENC0005: Duplicate resource](https://encore.dev/docs/errors/ENC0005) — declaring a resource once and using `named` everywhere else
- [ENC0032: Subscription on an unknown topic](https://encore.dev/docs/errors/ENC0032) — subscribing to an unresolved topic variable
- [ENC0066: Infrastructure resource declared in a system test suite](https://encore.dev/docs/errors/ENC0066) — using `named` bindings inside system tests
- [ENC0040: Unsupported config type](https://encore.dev/docs/errors/ENC0040) — rules for config and Request Context schemas
