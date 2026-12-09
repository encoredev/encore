# 0004 — Usage tracking is strict and precise

## Context

The parser tracks usages of infra resources, in order to grant IAM policy permissions to use
those resources at runtime. As such, usage tracking must be precise and, for every place
a resource is used, determine precisely (a) which resource is being used, and (b) which service
is using it. If those two aspects cannot be correctly determined a parser error must be emitted.

To make this a tractable problem that can be processed quickly, we enforce certain properties.
The precise way these are designed and parsed depends on the language we're parsing, but the
high-level ideas translate.

## Usage Tracking Algorithm

### Resource definitions

Infrastructure resources are treated as declarative definitions. Typically this means they are
defined as top-level objects in a file (that is, never inside a function body, never inside a conditional statement, and so on).

For example, from TypeScript:

```ts
import { Database } from "@encore.dev/sdk/storage/postgres";

const db = new Database("payments", { migrations: "./migrations" });
```

Since it is declarative, the arguments to `new PostgresDB(...)` must be compile-time constants,
including the whole configuration object, except for specific pre-defined exceptions.

For simplicity we often choose that they should be literals, but it is technically possible
to support referencing constants defined elsewhere, if desired.

### Resources and Binds

When defining a resource, say `const db = new Database("payments", ...)` from above,
we register a new Postgres database in a global resource table.

Resource names must be unique for a given resource type, so there cannot be another Postgres database named
"payments" but there can be a Pub/Sub topic with that name.

The `const db = ...` introduces a **Bind**, where the "payments" database is bound to the `db` variable.

Languages that support a "discard" name lets you skip introducing a Bind at all, like `var _ = ...` in Go.

Binds cannot be aliased. For example, `const foo = db` is disallowed.
The only way to alias a Resource is to introduce a new Bind.

This is possible via, for example `const foo = Database.named("payments")`. This introduces a separate Bind
that references the same "payments" database Resource. It is useful when you want multiple Services to
use the same Resource but don't want to import the other Service's code (or the other Service may be written
in a different language).

### Usage Tracking

Once a Bind has been introduced, we begin tracking all places in the program where that language object
is used, and ensure every expression that references that Bind can resolve what Operation it represents.

We call this a Usage Record: a particular source code range (file + line/column range) combined with the
set of Operations that usage requires to work successfully.

Valid expressions involve attribute lookups or method calls (both must be statically defined attributes/methods, so no dynamic lookups like `db.__getattr__(some_dynamic_attr))`). When resolving a method we
also require it to be a method call, so no `x = db.query`; it must be `db.query(...)`.

For the same reason we also disallow aliasing of the Bind; `x = db` is prohibited. The only way to
introduce a new Bind is via `ResourceType.named("name")` or similar.

### Resource References

In order to support passing around resources to functions (which the above rules would disallow),
we have the notion of "resource references". 

AResource reference is created by calling `x.ref<MethodSet>()`. By passing in the permissions to
the call to `.ref()` we can record the Usage Record at the `.ref()` call site, and use the MethodSet
definition to resolve which Operations to record.

How MethodSets are defined are very language-specific. In TypeScript, each Resource class provides
abstract classes, so for the Object Storage bucket:

```
export abstract class BucketPerms {
  private bucketPerms(): void { };
}

export abstract class Uploader extends BucketPerms {
  abstract upload(name: string, data: Buffer, options?: UploadOptions): Promise<ObjectAttrs>;
}

export abstract class Downloader extends BucketPerms {
  abstract download(name: string, options?: DownloadOptions): Promise<Buffer>;
}

export class Bucket extends BucketPerms implements Uploader, Downloader, ... {
  ref<P extends BucketPerms>(): P {
    return this as unknown as P
  }
}
```

Then `bucket.ref<Uploader>()` records a Usage Record with the upload operation, and returns an object which only has the `.upload()` method. Additionally you can combine multiple permissions: `bucket.ref<Uploader & Downloader>()`.

How it is done in other languages is very language-specific.

### Service Mapping

Now that we have tackled how Resources, Binds and Usage Records work, it's time to map them to services.

First, we define a service root as a folder (the "service root") containing an `encore.service.json` file.
Services cannot be nested: it is a parser error to have a service root inside another service.

All files of the appropriate file extension (for example .py files for a Python service) in that service root
(including its subdirectories) are considered part of that service.

When parsing a file, the parser keeps track of whether it is currently inside of a service.

The rule is simple: all Usage Records must be defined within a service. It is possible to define Resources and Binds outside of services, but all usages must happen from within a service. In order to write
library code that uses Resources, or helper functions that generalize to operate on multiple resources,
they must operate on References and have a service call them and passing in the reference.

## Clarifications

- **Re-exporting a Bind is not aliasing.** `export { db } from "./db"`, `export { db as payments }`,
  `export default db`, a Python package's `from .db import db`, and Rust's `pub use crate::db::DB`
  all name the same Bind, not a new object. Aliasing means assigning the resource object to a new
  runtime variable (`const foo = db`), which stays disallowed.
- **Usage Records are attributed by location.** A Usage Record belongs to the service whose root
  contains its source file, even when another service imports that file. Importing another
  service's files is the importing service's own responsibility; the parser does not reject it.
- **Database privileges.** Postgres, ClickHouse, and Redis databases expose
  explicit privilege handles (`read()`, `write()`, `admin()`, etc.) in every
  SDK ([ADR 0006](0006-named-binds-and-references.md)); direct query calls on a
  Postgres/ClickHouse Bind record read and write access.
- **Only what the SDKs expose is recognized.** `.named()`/`Named()` and `.ref()`/`XRef[P]()`/`reference::<P>()` are
  recognized in the languages whose SDK provides them. The recognizers are tables keyed by the
  SDK's own declarations, so adding a form to an SDK does not change the algorithm.
- **Kinds without Usage Records.** The metadata has no usage record for cron jobs.
  Their Binds follow the same rules, but using them records nothing.
- **A metric's usage depends on its scope**, which is a secret's: local to its declaring
  service, shared, or global. Recording to a shared metric is a Usage Record. A local metric
  is recorded to only by its own service, and a global one by any code, in a service or not,
  so neither has records; recording to a metric from where its scope does not reach is an
  error. Reading a metric back records nothing. A metric is handed to other code with
  `reference()` in Rust and `ref()` in TypeScript, which return the metric itself and count
  as recording to it. A `named` Bind ([ADR 0006](0006-named-binds-and-references.md)) records
  as the declaration's own Binds do.
- **A command family is a namespace, not a usage.** A Redis database's commands are grouped
  behind methods (`DB.string()`, `DB.stream()`), and the Usage Record is the command called
  on the group: `DB.stream().xadd(…)`, in one expression. A group that is stored or passed on
  is rejected like a method that is not called, for the same reason: nothing says what it
  will be used for ([ADR 0006](0006-named-binds-and-references.md#rust-redis-databases)).
- **Naming a service is a usage of it.** A URL lookup in code —
  `encore::env::service("users")` in Rust, `encore.env.service("users")` in Python,
  `service("users")` in TypeScript, `env.Service("users")` in Go —
  makes the calling service depend on `users`, as its config's `clients` list does, and
  follows the same rules in every language: the name is a string literal, the function
  is called directly rather than passed around as a value, and the call is in a service
  (`ENC0038`); the service named must exist (`ENC0016`). Both are one usage, of a service
  rather than a resource: the caller's `ServiceUsage` lists each service it names with
  what it does with it — a `ServiceClient` for each service its config lists in `clients`,
  recorded at the config (which has no finer span), and a `BaseUrl` at each lookup. That
  is the only record of a service's dependencies; the parsed config does not carry them
  apart from it. A service naming itself depends on nothing.
- **Naming a frontend or gateway is a usage of it too.** Its URL looked up in code —
  `encore::env::frontend("web")` and `encore::env::gateway("api")` in Rust, and their
  counterparts in every SDK — links the calling service to it, under the same rules
  (`ENC0038`), and it must exist (`ENC0016`, which lists the names the app has: a name is
  spelled one way, [ADR 0017](0017-component-names-are-dns-labels.md)). The caller's
  `ResourceUsage` has a `FrontendUsage` or `GatewayUsage` for each, with a record at each
  lookup, and the policy model's `Service` lists them (`frontend_urls`, `gateway_urls`).
  Neither is a dependency on a service, even on the one hosting it.
