# Infrastructure resource used outside a service

An infrastructure resource is accessed in source code that does not belong to any service (no enclosing directory contains an `encore.service.json`) or system test suite (`encore.systest.json`).

## Why this happens

Encore grants least-privilege IAM permissions per service by attributing each resource operation to the service containing the source file where the operation occurs. When shared library code outside every service calls `db.query(...)`, `bucket.upload(...)`, or `topic.publish(...)` directly on a resource binding, Encore cannot tell which service will invoke that library function at runtime — and therefore cannot know which service should receive IAM access.

Note that **declaring** a resource (or a `named` binding) outside a service is allowed for most resources (except service-scoped secrets, configs, metrics, and cron jobs); only **performing operations** on the resource directly outside a service is rejected.

## How to fix

1. **Shared library helper**: invert control so the library function accepts a **permissioned resource handle or reference** (such as `db.read()`/`db.write()`, `Uploader`, `Publisher`, or a plain secret/config value) as a parameter, and construct that reference inside each calling service. That way, Encore attributes the exact required permission to every service that calls the helper.
2. **Code meant to be a service**: if the directory actually *is* a service and simply lacks a manifest, add an `encore.service.json` file to it.
3. **System tests**: if the code is an external test suite, add an `encore.systest.json` file to the suite directory (system tests may read/write service resources via `named` bindings without granting permissions to any service).

## Workarounds

- **Shared middleware, repository, or ORM setup**: create a factory function in the shared library that accepts a `db.write()` / `db.read()` handle (or `connectionString`), and instantiate it inside each service using that service's database binding.

## Related

- [ENC0034: Invalid use of an infrastructure resource](https://encore.dev/docs/errors/ENC0034) — creating permissioned references and handles
- [ENC0037: Invalid resource reference](https://encore.dev/docs/errors/ENC0037) — valid permission types for `ref` / `BucketRef` / `reference`
- [ENC0031: Secret declared outside a service](https://encore.dev/docs/errors/ENC0031) — declaring secrets outside a service
- [ENC0039: Config declared outside a service](https://encore.dev/docs/errors/ENC0039) — declaring configs outside a service
- [ENC0038: Invalid reference to a service, frontend, or gateway](https://encore.dev/docs/errors/ENC0038) — the same rule for service/frontend/gateway URL lookups
