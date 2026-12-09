# Go Semantics

The language for how Go source is understood — which files form a package,
what a name refers to, what a declaration's type is — under `encore_parser`'s
Infra SDK discovery. Everything here is Encore-unaware: nothing in this context
knows what an Encore resource is.

## Language

**Workspace** (`GoWorkspace`):
The app's own Go source: its files and its module table. The one salsa input
a consumer holds. Files here are mutable (edited constantly); everything
outside lives on the Toolchain.

**Toolchain**:
Everything outside the app: the dependency index (from `go list`), the read
seam for dependency and stdlib source (`FileLoader`), and the build target.
All HIGH durability, replaced as one atomic session event — dependencies
changing always means `go list` re-ran, so no field can lag another.

**Package**:
A Go compilation unit: one directory's files, in one Variant. Identity is
`(workspace, import path, variant)`; its name, directory and file list are
independently tracked fields, so adding a file to a package does not re-run
import resolution in the packages that import it.

**Variant**:
Which of a directory's up-to-three compilation units a Package is: `Normal`
(the package proper), `Test` (plus its in-package `_test.go` files — same
name, superset scope), `ExternalTest` (the `foo_test` package, a stranger
that imports the `Test` variant). Never merged into one scope — the legacy
parser's merging let test declarations leak into production resolution.

**Item Tree**:
A file's package-level declarations, lowered span-free and body-free
(`DeclSyntax`). The firewall the whole crate is shaped around: a function
body edit re-runs no semantic query anywhere, because nothing semantic reads
anything but the item tree.
_Avoid_: AST (the item tree is a lowering, not the parse tree).

**Def**:
One package-level declaration — the unit of static identity. A resource *is*
its Def; a reference resolves *to* a Def; nothing follows values through
assignments. Identity is `(package, DefKey)` where a DefKey is
`(kind, receiver, name, disambiguator)` — span-free and index-free, so
identity survives every edit that doesn't touch the declaration itself.

**Scope** (package scope / file scope):
What a name resolves against: the package's declarations, then the file's
imports (dot imports included), then the universe. An import's name is its
package *clause* — read from the package, never guessed from the path.

**Occurrence classification** (`body_names`):
Per identifier occurrence in a file: local, package-scope, import, dot,
universe, or unresolved. The only body-level analysis — name resolution, not
type inference — and the substrate for position-precise shadowing decisions
in the frontends.

**Ty**:
A resolved Go type, interned (equality is identity). A named type carries
its Def and type arguments — identity, never contents — which is why
recursive types need no cycle machinery. `underlying` expands; `Invalid` is
a value, not an error.

**Const Value**:
A constant declaration's evaluated value: `iota`, group inheritance, and
cross-package propagation, at `i128`/`f64`/string/bool precision. Cycles
(illegal Go) fall back to `Unresolved(Cyclic)` — never fixpoint iteration.

## Boundaries

- **No `TypeOf(expr)`.** No expression type inference, anywhere. Everything
  Encore analyzes touches a declaration or an explicit type argument.
- **No type checking.** Assignability, convertibility, interface
  satisfaction, and type errors are the Go compiler's.
- **No dataflow.** Aliasing is *detected* (occurrence classification at the
  reference site), never followed.
- **No diagnostics accumulator.** Queries run lazily, so an accumulator's
  contents would depend on what else happened to run. Failures are in-band
  values (`Ty::Invalid`, `ConstValue::Unresolved`) or `diagnostics` fields
  on structural results; consumers map them at their own barrier.
- **No `Db` trait.** Queries take `&dyn salsa::Database`; consumers coerce
  by plain trait upcasting.
