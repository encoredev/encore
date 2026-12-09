# 0006 — Named Binds and Resource References in every SDK

Extends [ADR 0004](0004-usage-tracking.md).

## Context

ADR 0004 makes usage tracking strict: a resource bound to a variable (a Bind)
may only be used directly; it cannot be aliased or passed to helper functions.
Two constructs make this model ergonomic across all four SDKs (TypeScript, Go,
Python, Rust):

- **`named`** introduces a second Bind for an existing resource so a service
  can use a resource declared by another service — possibly in another language
  — without importing its code.
- **References / privilege handles** hand a resource to library or helper code
  with explicitly stated permissions; creating the reference is the Usage
  Record.

## Decision

### Which kinds get what

| Kind | `named` | Reference / handle mechanism | Records |
|---|---|---|---|
| Bucket | yes | Permission sets: `Uploader`, `SignedUploader`, `Downloader`, `SignedDownloader`, `Attrser`, `Lister`, `Remover`, `PublicURLer`, `AttrsUpdater`, `IfMatchUploader`, `IfMatchRemover`; `ReadWriter` combines all except `PublicURLer` | `BucketUsage` |
| Postgres database | yes | Privilege handles: `read()`, `read_primary()`, `write()`, `admin()` | `SQLDatabaseUsage` |
| ClickHouse database | yes | Privilege handles: `read()`, `write()`, `admin()` | `ClickHouseDatabaseUsage` |
| Redis database | yes | Privilege handles (`read()`, `read_primary()`, `write()`) + per-command group calls (`db.string().get(...)`, etc.) | `RedisDatabaseUsage` |
| Pub/Sub topic | yes | `Publisher` (`OrderedPublisher` for ordered topics) | `PubSubTopicUsage` |
| Metric | yes | Permissionless reference (`ref()` / `Ref()` / `reference()`) | `MetricUsage` (shared only) |
| Request Context field | yes | Ordinary value (grants nothing; ADR 0009) | none |
| Secret | Python `Secret.named`; otherwise `secret("Name")` | none (pass the read value) | `SecretUsage` |
| Subscription | no (belongs to declaring service) | none | `RECEIVE`, by declaration |
| Cron job | no | none | none |

- **Bucket operations:** `Uploader` grants `upload` and `uploadStream`
  (`WRITE_OBJECT`); `Downloader` grants `download`; `Lister` grants `list` and
  `listVersions`; `AttrsUpdater` grants `updateAttrs` and `extendRetention`
  (`UPDATE_OBJECT_METADATA`); `IfMatchUploader` grants `uploadIfMatch`
  (`WRITE_OBJECT_IF_MATCH`); `IfMatchRemover` grants `removeIfMatch`
  (`DELETE_OBJECT_IF_MATCH`). Revision-matched writes and deletes have their
  own permissions because AWS requires read access alongside them.
  `ReadWriter` combines all except `PublicURLer`.
- **Metrics** are shared by name across the app. A `named` Bind states the kind
  and labels (checked against the declaration); scope, unit, description, and
  buckets come from the declaration via runtime config.
- Permission names are the same nouns in every SDK, spelled per language
  convention (`PublicUrler` in TypeScript and Rust, `PublicURLer` in Go).

### `named`, per SDK

The resource name must be a string literal in every language (`ENC0003`
otherwise), and the `named` call must initialize a module-level variable or
`static` (`ENC0004` otherwise) with no configuration options chained onto it.

- **TypeScript:** static `named<N extends string>(name: StringLiteral<N>)` on
  `Bucket`, Postgres/ClickHouse/Redis `Database`, `Field`, and metric classes;
  `Topic.named<Msg>(name: string)`, `OrderedTopic.named<Msg>(name: string)`,
  and `CounterGroup.named<L>(name: string)` take plain `string` because
  TypeScript cannot infer literal types beside explicit type arguments (the
  parser enforces the literal).
- **Go:** package functions `objects.Named`, `postgres.Named`,
  `clickhouse.Named`, `redis.Named`, `pubsub.Named[Msg]` / `NamedOrdered[Msg]`,
  `reqctx.Named[T]`, `metrics.NamedCounter[V]`, etc.
- **Python:** class methods `Bucket.named`, Postgres/ClickHouse/Redis
  `Database.named`, `Topic.named` / `OrderedTopic.named`, `Field.named`,
  `Secret.named`, and service-scoped metric `named` methods.
- **Rust:** `pub const fn named(name: &'static str)` usable in `static` items
  (`static SIGNUPS: Topic<Signup> = Topic::named("signups");`).

A subscription on a named topic receives from the resolved topic; a named
topic's message type across languages is unchecked (payloads are JSON).

### References, per SDK

- **TypeScript:** `x.ref<P>()` where `P` is a permission abstract class or
  intersection (`bucket.ref<Uploader & Lister>()`).
- **Go:** generic `objects.BucketRef[P](b)` / `pubsub.TopicRef[P](t)` where `P`
  is a permission interface or embedding interface; `metrics.Ref(...)`;
  databases use privilege handle methods (`DB.Read()`, `DB.ReadPrimary()`,
  `DB.Write()`, `DB.Admin()`) returning a `DatabaseRef` (which also exposes
  `ConnectionString()` with the handle's access level).
- **Python:** `x.ref(P)` taking a single permission `Protocol` (PEP 747
  `TypeForm[P]`), or an app-declared `Protocol` subclass combining SDK
  permissions (since Python lacks intersection types). The returned proxy also
  enforces permissions at runtime. Asking an ordered topic for `Publisher` or
  vice versa is `ENC0037`; `ref()` without an argument is `ENC0037` except for
  metrics.
- **Rust:** `x.reference::<P>()` (`ref` is a keyword), a `const fn` returning a
  `Copy` handle (`BucketRef<P>`, `TopicRef<P, T, E, O>`, `OrderedTopicRef`).
  Databases use privilege handle methods (`DB.read()`, `DB.read_primary()`,
  `DB.write()`, `DB.admin()`).

### Rust permission sets

Each bucket permission is an open trait (`Uploader`, `Lister`, …) with a
companion uninhabited marker type in `perms::*`. Library code takes trait
bounds (`&impl Uploader`, `&(impl Uploader + Lister)`), enabling fakes in
tests; `Bucket` itself implements none of the traits, so passing a Bind fails
at compile time.

Because Rust lacks intersection types and overlapping tuple impls fail
coherence (E0119), `BucketPerms` encodes permissions as type-level `Yes`/`No`
flags ORed across tuple elements (up to 9-tuples), checked via a
`#[diagnostic::on_unimplemented]` `Granted<Perm>` trait so `cargo check` names
the missing permission directly. `reference` returns `BucketRef<P::Id>` (an
associated-type projection) so the compiler can never infer `P` from context —
the permissions must always appear at the call site where the parser reads
them.

Topics use the same `TopicPerms` / `type Id = Self` pattern with
`perms::Publisher`, and library code takes `&impl Publisher<T>` or
`&impl OrderedPublisher<T>`.

### Database privilege handles

SQL and ClickHouse operations differ by privilege level rather than method
name, so databases use explicit handle methods instead of generic permission
sets:

| Method | Records |
|---|---|
| `read()`, `read_primary()` | `READ_ACCESS` |
| `write()` (or direct query on Bind) | `READ_ACCESS`, `WRITE_ACCESS` |
| `admin()` | `READ_ACCESS`, `WRITE_ACCESS`, `ADMIN_ACCESS` |

In Rust, `DatabaseRef` is a single `Copy` type implementing `Queryable`
(whereas `Database` does not, catching un-referenced passing at compile time),
and constructor options chain onto `Database::new("...")` (never `named`).

### Redis command groups and handles

Redis commands are grouped by data type (`DB.string().get(...)`,
`DB.stream().xadd(...)`; struct fields `DB.String.Get` in Go). A group is a
namespace, not a usage: the command must be called in the same expression that
names the group (`let s = DB.stream();` is `ENC0034`). Passing a Redis handle
to helper code uses `read()` / `read_primary()` (recording `READ`, returning a
read-only handle type) or `write()` (recording `READ` and `WRITE`). Operations
whose commands cannot be statically inspected (`pipeline`, `transaction`,
`acquire`, `watch`, `script`, `connection_string`) record `READ` and `WRITE`.
Tests verify each SDK's Redis command list matches the parser's command table.

### Parser recognition

All `named`, reference, handle, and command-group recognizers are data-driven
tables in each language frontend (`NAMED`, `UsageTables::methods`,
`UsageTables::perms`, `UsageTables::families`). Go expands combining interfaces
via `encore_gotypes`; TypeScript, Python, and Rust list SDK combinations
explicitly and resolve app-defined permission `Protocol`s / imports locally.

## Consequences

- Every pattern ADR 0004 rejects has a statically checked alternative in every
  SDK: a `named` Bind for sharing across services/languages, and a reference or
  privilege handle for passing to helper code.
- Cross-language sharing works uniformly via `(kind, name)` resolution
  validated against the app's declared resources (`ENC0036`).
