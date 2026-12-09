# Duplicate resource

Two infrastructure resources of the same kind share the same name within the same scope.

## Why this happens

Encore uses resource names as stable identities across local development, previews, and cloud deployments, so each resource must be declared once within its scope:

- **App-wide scope**: databases (Postgres, ClickHouse, Redis), object storage buckets, Pub/Sub topics, cron jobs, and Request Context fields must be unique across the entire application.
- **Per-topic scope**: Pub/Sub subscription names must be unique on the same topic.
- **Separator equivalence**: hyphens (`-`) and underscores (`_`) are treated as equivalent when checking for duplicates — `user-files` and `user_files` conflict because some cloud providers only allow one character (for example, S3 buckets cannot contain `_`).
- **Secrets, configs, and metrics**: service-scoped secrets and configs are unique *per service* (two services can each declare their own `APIKey`), and service-scoped metrics are exported as `<service>.<name>`. However, a name cannot have multiple scopes across the app: a service-scoped secret or config conflicts with a `shared` or `global` one of the same name, and a shared/global metric conflicts if its name matches a service metric's exported `<service>.<name>`.

## How to fix

1. **Two distinct resources**: rename one of them so the names are unique even after treating `-` and `_` as equivalent.
2. **Sharing one resource across files, services, or languages**: declare the resource **once** with its constructor, and bind to it everywhere else using the SDK's `named` helper (`Named` in Go). A named binding references the existing resource — even across languages — without creating a second declaration.
3. **Conflicting secret/config scopes**: decide whether the value is per-service or shared across services. If shared, declare it once with shared (or global) scope and import or bind it with `named` rather than re-declaring a service-scoped copy.

## Workarounds

- **Polyglot sharing (e.g., Go service declaring a Postgres database read by a Python or Rust service)**: keep the single constructor declaration (with migrations) in the owning service and declare a `named` binding in the other services. Encore still grants least-privilege permissions per service based on the methods each service calls on its binding.
- **Re-importing within the same language**: within one TypeScript or Go workspace, you can also export the resource from a shared module and import it, or bind with `named` if you want to avoid cross-service code imports.

## Related

- [ENC0036: Reference to an unknown resource](https://encore.dev/docs/errors/ENC0036) — when a `named` binding does not match any declared resource
- [ENC0006: Invalid resource name](https://encore.dev/docs/errors/ENC0006) — allowed characters and length rules for resource names
- [ENC0031: Secret declared outside a service](https://encore.dev/docs/errors/ENC0031) — scoping rules for secrets
- [ENC0039: Config declared outside a service](https://encore.dev/docs/errors/ENC0039) — scoping rules for configs
