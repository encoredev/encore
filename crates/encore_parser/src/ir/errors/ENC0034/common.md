# Invalid use of an infrastructure resource

An infrastructure resource bound to a variable is used in a way Encore cannot statically map to a specific infrastructure operation and permission set.

## Why this happens

Encore automatically provisions **least-privilege IAM permissions** per service (read-only vs. write-only database roles, bucket uploader vs. downloader permissions, topic publisher permissions) by analyzing every place a service uses a resource. That analysis requires every access to name the operation directly at the use site.

Common causes:

- **Aliasing or passing the resource variable itself**: assigning `b = uploads`, returning `db` from a function, putting resources in a map/array, or passing `uploads` directly to a helper function hides which operations will run on it later.
- **Taking a method or field as a value without calling it**: passing `db.query` as a callback or storing `cache.string` in a variable instead of calling `cache.string.get(...)` directly.
- **Calling an unrecognized method or dynamic Redis command**: invoking a dynamic raw Redis command name from a variable (instead of a string literal) or mutating a resource's fields.
- **Ambiguous service-scoped config read in a system test suite**: reading a service-scoped config directly inside an `encore.systest.json` suite when multiple services could own it.

## How to fix

1. **Call methods directly on the resource binding** (for example, `db.queryRow(...)`, `uploads.upload(...)`, `cache.string.set(...)`, `topic.publish(...)`).
2. **To pass a resource into a helper, repository, or dependency-injection container**, create a **permissioned handle or reference** at the call site inside your service:
   - **Postgres / ClickHouse / Redis**: pass `db.read()`, `db.write()`, or `db.admin()` (`db.Read()` / `db.Write()` in Go).
   - **Object storage buckets**: pass a bucket ref (`uploads.ref<Uploader>()` in TypeScript, `objects.BucketRef[objects.Uploader](Uploads)` in Go, `uploads.ref(objects.Uploader)` in Python, `UPLOADS.reference::<objects::perms::Uploader>()` in Rust).
   - **Pub/Sub topics**: pass a publisher ref (`topic.ref<Publisher<T>>()` / `pubsub.TopicRef[...]` / `topic.ref(pubsub.Publisher[T])` / `TOPIC.reference::<pubsub::perms::Publisher>()`).
   - **Metrics**: pass `metric.ref()` (`metric.Ref()` in Go).
   - **Secrets / Configs**: read the value inside the service (`apiKey()`, `key.Value()`, `api_key.value`, `KEY.value()`) and pass the plain value.
3. **If you just need a second variable for the same resource**: declare it as its own top-level `named` binding (`Named` in Go), which Encore tracks identically to the original.

## Workarounds

- **ORMs and third-party database drivers**: pass `db.write().connectionString` (or `db.read().connectionString` for read-only replicas; `db.Write().ConnectionString()` in Go; `db.write().connection_string` in Python; `DB.connection_string()?` in Rust) rather than passing the `Database` binding around.
- **Wrapping callbacks (e.g., passing a query function to a higher-order helper)**: wrap the method call in a closure (`(sql) => db.queryRow(...)`) instead of passing the bare method reference `db.queryRow`.

## Related

- [ENC0037: Invalid resource reference](https://encore.dev/docs/errors/ENC0037) — how to specify and combine permission types on `ref` / `BucketRef` / `reference`
- [ENC0035: Infrastructure resource used outside a service](https://encore.dev/docs/errors/ENC0035) — passing permissioned references into shared library code
- [ENC0004: Invalid resource binding](https://encore.dev/docs/errors/ENC0004) — declaring resources at module/package scope
