# TypeScript Semantics

The language for how TypeScript source is understood — which file a specifier
resolves to, what an exported name refers to, what a declared type's shape is.
`encore_parser`'s Infra SDK discovery uses its doc-comment reader. Everything
here is Encore-unaware: nothing in this crate knows what an Encore resource is. The TS sibling of [Go Semantics](../encore_gotypes/CONTEXT.md).

## Language

**Workspace** (`TsWorkspace`):
The app's own TypeScript source: its file set plus its app roots (longest
first). The one salsa input a consumer holds. A resolved module under a root
is an app module; anything else is a dependency module.

**Toolchain**:
Everything outside the app: module resolution (`Resolver`, Node's algorithm
run by `oxc_resolver` in the session layer), the read seam for dependency
source (`FileLoader`), and an epoch. All HIGH durability, replaced as one
atomic session event — the session bumps the epoch on any watcher event under
`node_modules`, a lockfile, or a tsconfig.

**Module** (`TsModule`):
One file, interned as `App` (a workspace `SourceFile`) or `Dep` (a path read
through the loader). Module identity is the resolved file path — TS has no
package-level scope, so there is no Package concept and no package-global
position trap: spans are file-local byte offsets.

**Item Tree**:
A module's exported declarations (interface / type alias / enum / class /
const / function) plus its import/export/re-export/`export *` edges, lowered
span-free with type annotations as `TypeExpr`. The backdating firewall
(`module_items`): a function-body edit re-runs no semantic query anywhere.
_Avoid_: AST (the item tree is a lowering, not the parse tree).

**Def**:
One exported declaration — the unit of static identity, interned as
`(module, name)`. A marker or named type *is* its Def; a reference resolves
*to* a Def; nothing follows values.

**Module Exports**:
What a module exports, re-export and star chains followed (with
`cycle_result` for cyclic re-exports). Name resolution is
`resolve_type_name`: the module's own declarations, then its imports
(including one level of `ns.Foo` namespace access).

**TypeExpr**:
A lowered type annotation, span-free, covering keyword / literal / reference /
union / intersection / array / tuple / object / keyof / typeof / indexed /
mapped / conditional; anything else lowers to `Unsupported`. Public lowering
(`lower_type`) so frontends can lower handler annotations themselves.

**Ty**:
A resolved TypeScript type, interned (equality is identity). `Named` carries
its Def and type arguments — identity, never contents — so recursive types
need no cycle machinery. Three tracked expansions: `type_of_def` (a Def's
declared type), `underlying` (one alias step), `concrete` (full expansion:
utility types evaluated, object intersections merged). `resolve_type_expr` is
a plain function over an `Env` of type-parameter bindings — only the three
expansions are salsa-tracked.

**Intersection laziness**:
`A & B` stays unexpanded in `TyKind::Intersection`; `concrete` merges the
*object* components but preserves non-object `Named` components unexpanded.
This is what lets downstream recognize marker types (`Header<>`, `MinLen<>`)
by their Def's import path after full resolution.

**Unresolved**:
A name that resolves to nothing in the workspace — a global (lib.dom /
lib.es) or an unresolvable import — is `TyKind::Unresolved{name, args}`, a
value the consumer interprets, not an error. `Date` and `Promise` (which is
transparent) are built in; everything else unknown stays Unresolved.

## Boundaries

- **No type checker.** No assignability, no inference, no expression typing:
  every type this crate resolves comes from a declaration, an annotation, or
  an explicit type argument. See ADR 0001.
- **Markers are not interpreted here.** `Header<>`/`Query<>`/`Cookie<>`/
  `MinLen<>`… are ordinary Named types; the API parser recognizes them by
  import path. This crate's only obligation is preserving their identity
  through expansion. See ADR 0002.
- **Module resolution is an input, not a query.** `oxc_resolver` runs in the
  session layer; salsa sees its answers through the Toolchain. See ADR 0003.
- **No dataflow.** Exported `const` values are read where declared (enum and
  literal evaluation); nothing is followed through assignments.
- **No diagnostics accumulator.** Failures are in-band values
  (`Ty::Invalid`, `TyKind::Unresolved`) or `diagnostics` fields on structural
  results; consumers map them at their own barrier.
- **No `Db` trait.** Queries take `&dyn salsa::Database`.
