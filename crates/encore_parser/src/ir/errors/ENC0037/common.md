# Invalid resource reference

A resource reference (`ref`, `BucketRef`, `TopicRef`, `reference`) specifies permission types that Encore cannot statically resolve or that do not belong to that resource kind.

## Why this happens

When passing an object storage bucket or Pub/Sub topic to helper functions or shared libraries, Encore requires you to create a **permissioned reference** that explicitly names the operations the helper may perform (such as `Uploader`, `Downloader`, `Lister`, or `Publisher`). Encore inspects the permission type argument statically at parse time to compute least-privilege IAM policies for the calling service.

Common causes:

- **Missing permission type argument**: calling `bucket.ref()` without specifying any permissions.
- **Wrong resource kind**: passing a Pub/Sub permission (like `Publisher`) on a bucket reference, or an `OrderedTopic` with `Publisher` instead of `OrderedPublisher`.
- **Non-permission or custom methods**: passing a user-defined interface/class/trait with its own methods, `any`/`unknown`, or an unresolvable type expression rather than the SDK's permission types (or a pure combination of them).
- **Generic or indirect type parameter**: passing an abstract generic type parameter `T` into `bucket.ref<T>()` so Encore cannot determine concrete permissions at the call site.

## How to fix

1. Pass one of the SDK's built-in permission types for that resource kind (`Uploader`, `Downloader`, `Lister`, `Remover`, `Attrs`, `Publisher`, `OrderedPublisher`).
2. To grant multiple permissions on one reference, combine only SDK permission types using your language's supported composition form (intersection/type alias in TypeScript, embedded interface in Go, `Protocol` subclass in Python, or a direct tuple in Rust).
3. For databases (Postgres, ClickHouse, Redis), use `.read()` / `.write()` / `.admin()` instead of `ref`. For metrics, call `.ref()` / `.Ref()` with no permission type argument.

## Workarounds

- **Generic helper functions across multiple permission sets**: keep the helper function generic or accepting a combined permission interface, and construct the concrete `ref` inside the calling service function where the exact permissions are known statically.

## Related

- [ENC0034: Invalid use of an infrastructure resource](https://encore.dev/docs/errors/ENC0034) — why Encore requires permissioned references instead of passing raw resources
- [ENC0035: Infrastructure resource used outside a service](https://encore.dev/docs/errors/ENC0035) — passing permissioned references into shared libraries
