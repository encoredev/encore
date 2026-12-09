# Resources are tracked by static identity; aliasing is detected, never followed

A resource *is* its package-level declaration — a [`Def`], whose identity is
`(package, DefKey)`. A reference resolves to a Def through scopes and
occurrence classification. Nothing follows a value through assignments,
function arguments, struct fields, or returns: there is no dataflow, no call
graph, no per-function summary.

Aliasing (`x := svc.DB`) is therefore *detected at the reference site* — an
occurrence of the resource's name in a position the consumer's permission
model cannot express — and the consumer reports it per resource kind. The
policy follows what the reference has to yield:

- **a permission** (topic publish, bucket read/write, database access): a
  bare value reference cannot say which operation is performed, and granting
  all is worse than refusing — an error.
- **nothing** (tracked constructors): a reference declares nothing and the
  infrastructure would never be provisioned — an error.

## Considered Options

- **Dataflow tracking** (follow values through assignments so `x := svc.DB;
  x.Query(...)` attributes to the database): rejected. It is the only thing
  in the design that would require fixpoint iteration over salsa queries, it
  grows without bound (interprocedural, through struct fields, through
  interfaces), and real Encore apps declare resources at package scope and
  use them by name or pass explicit references.
- **Ignore aliases**: rejected where it causes silent permission or
  attribution loss.

## Consequences

- Identity survives edits: a `DefKey` is span-free and index-free (never a
  pre-order `NodeId`, which churns on body edits), so a body edit re-runs no
  per-declaration query.
- A dynamically-chosen resource (`dbs[i]`) is invisible to analysis by
  design; the SDK's reference/handle types (`TopicRef`, `BucketRef`,
  `DatabaseRef`) are the supported way to pass a resource with explicit
  permissions.
- Consumers own the per-kind policy; this crate only supplies resolution
  and occurrence classification, having no idea what a "topic" is.
