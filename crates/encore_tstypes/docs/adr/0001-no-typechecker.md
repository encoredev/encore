# There is no type checker; types are resolved from declarations only

The type layer answers "what is the type *declared* here" — an exported
declaration's type (`type_of_def`), alias expansion (`underlying`), full
structural expansion with utility-type evaluation and object-intersection
merging (`concrete`), generic substitution by explicit type arguments, and
enum/const-literal evaluation — and deliberately cannot answer "what is the
type of this *expression*". There is no assignability, no contextual typing,
and no inference of call return types (`const x = f()`, `ReturnType`). A
handler's request/response types come from its type annotations or its
`api<Req, Resp>(...)` type arguments; if neither is written, the frontend
reports it rather than inferring a return type.

This is the line that keeps the crate from becoming a port of `tsc`'s checker
(~50k lines and a moving target): inference needs contextual types,
control-flow narrowing, overload resolution, and eventually the whole checker.
Everything Encore analyzes is a declaration site — an endpoint's signature, a
marker in a field's type, a resource constructor's options literal — and
option literals are handled syntactically by `encore_litparser`, not by typing
expressions.

## What is evaluated over declarations

Without a full type checker, `encore_tstypes` evaluates the declaration-level
TypeScript type system that API schemas and config types rely on (verified
against `tsc` with differential type-equality assertions):

- **Deferred type operators & lazy members.** `keyof T`, `T[K]`, mapped types
  over `T`, and utility types (`Partial`, `Required`, `Pick`, `Omit`,
  `Record`, `Exclude`, `Extract`, `NonNullable`, `Awaited`) over an unbound
  type parameter are kept as closures (`TyKind::Deferred`) and evaluated by
  `concrete` once substitution binds the parameter. Within an object type's
  members, the same operators stay lazy so recursive types such as
  `interface Node { children: Partial<Node>[] }` do not cycle during
  declaration resolution.
- **Conditional types and structural `infer`.** `TyKind::Conditional` waits
  until its type parameter is bound, distributing over unions for bare
  parameters and dropping `never`. `extends` tests structural compatibility
  over JSON-representable types (primitives, literals, unions, arrays, tuples,
  objects, `any`/`unknown`/`never`). `infer` matches structurally over arrays,
  tuples, objects, index signatures, and identical generic applications;
  patterns requiring expression inference (e.g. function return types) report
  as undecidable at the use site.
- **Homomorphic mapped types.** Mapped types over `keyof T` preserve
  optionality and docs, distribute over unions, map primitives to themselves
  and arrays to arrays (terminating `DeepPartial<T>`), and support `as`
  remapping / `never` filtering and numeric literal keys.
- **`typeof` over declarations.** `typeof name` reads a binding's annotation
  or widens a literal initializer (`const n = 3` → `3`, object properties
  widen, `as const` preserves literals, `x as T` → `T`). `typeof Enum`
  produces the enum's object type (so `keyof typeof Enum` yields member
  names), and `typeof a.b.c` reads member chains. Initializers requiring
  inference (calls, operators) report as unsupported at the use site.
- **Namespaces and merged declarations.** `namespace Ns { ... }`,
  `export * as ns from`, `export default interface`, and declaration-merged
  interfaces all resolve. `TyKind::Unresolved` records whether an import binds
  the name so frontends distinguish an installed package's type from an
  undeclared identifier.
- **Explicitly unsupported:** expression/call inference (`const x = f()`,
  `ReturnType`) and template literal types lower to `Invalid::Unsupported`,
  surfaced at the use site rather than crashing.

## Considered Options

- **Port `tsc`'s checker subset**: rejected. Narrowing, unions, and contextual
  typing are entangled; declared-type resolution is sufficient for Encore's
  entire surface.
- **Drive `tsc` as an oracle process**: rejected for the edit loop —
  out-of-process, seconds-scale startup, and not a pure function of
  salsa-visible inputs.

## Consequences

- Wrong-but-well-typed code (a handler whose body returns something other
  than its annotation) is `tsc`'s problem, reported by the user's own
  typecheck; Encore trusts the declaration.
- Utility types are an explicit allowlist (`Pick` / `Omit` / `Partial` /
  `Required` / `Record` / `Exclude` / `Extract` / `NonNullable` / `Awaited` /
  `keyof` / mapped / indexed); anything outside it stays `Unresolved` by name.
- Unknown globals (`lib.dom` / `lib.es` names) are `TyKind::Unresolved`, not
  errors — the frontend decides whether a name like `Blob` is permitted.
- A consumer that inspects a member's type by kind must call `concrete` first,
  since member operators are left lazy.
