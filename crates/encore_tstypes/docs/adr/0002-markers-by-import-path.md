# Marker types are recognized by import path, never structurally resolved

Encore's wire markers (`Header<"X-Foo">`, `Query<T>`, `Cookie<T>`,
`HttpStatus`) and validation markers (`MinLen<N>`, `Max<N>`, `IsEmail`, …)
from `@encore.dev/framework` (and config constraints from `@encore.dev/sdk`)
are, structurally, aliases intersecting the payload type with branded phantom
types. This crate treats them as ordinary `Named` types and *preserves their
identity through expansion*; the API analyzer (`encore_tsapi`) recognizes them
by their Def's module path and lowers them into encoding or validation facts.

Two mechanisms carry the rule:

- `TyKind::Intersection` stays **unexpanded**: `string & MinLen<3>` keeps the
  `MinLen` component as a `Named` even through `concrete`, which merges only
  the *object* components of an intersection.
- `concrete` expands *through* a `Named` alias, while the one-step `underlying`
  ladder lets a frontend walk expansion levels and inspect each `Named` it
  passes.

A type the framework gives special meaning is identified by *where it comes
from*, not *what it looks like*.

## Considered Options

- **Structural recognition** (detect the brand fields the markers compile
  to): rejected. The brands are private implementation details of the SDK
  packages — structural coupling breaks on refactors, and user types could
  collide.
- **Resolve markers in this crate**: rejected. The semantic layer is
  Encore-unaware by design; teaching it framework vocabulary would couple its
  cache to framework releases and its tests to framework fixtures.
- **A marker registry input** (frontend feeds marker Defs in): rejected as
  needless indirection — the import-path match is a single function owned by
  each consumer.

## Consequences

- Aliasing markers works (`type ID = Header<"X-ID">` — identity is the
  chain's *origin* Def), provided the consumer walks `underlying` to find it.
- A user-defined type literally named `Header` in application code is never
  special: its module path is not `@encore.dev/framework`.
- The SDK packages must keep markers as *named* declarations — re-exporting
  them as anonymous structural types would erase the identity this rule
  depends on.
