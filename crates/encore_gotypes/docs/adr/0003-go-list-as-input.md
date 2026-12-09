# Dependency structure comes from `go list`, injected as a HIGH-durability input

Cross-module package structure — each dependency's directory, package
clause, and build-constraint-filtered file list — comes from
`go list -e -deps -json`, run by the *session layer* and injected into the
[`Toolchain`] input at HIGH durability. Queries never spawn the subprocess;
they read `Toolchain.packages`. Dependency and stdlib *files* are then
parsed on demand, through the `FileLoader` seam, only when resolving a type
actually requires them — `fmt` in the import list costs nothing until
something asks for a `fmt` declaration.

The whole `Toolchain` — package index, file loader, build target, epoch —
is one input, replaced atomically. Dependencies changing always means
`go list` re-ran, so no field can lag another; `file_text` for a dependency
file reads `epoch` first, making the disk edge explicit and re-readable.

## Considered Options

- **Resolve dependencies inside queries** (spawn `go list`, or walk
  `GOMODCACHE`, from a tracked function): rejected. A subprocess in a query
  puts network and module-cache state on the edit loop's critical path, and
  its output isn't a pure function of the inputs salsa can see — a cold
  cache and a warm one give different answers to the "same" query.
- **Port Go's module resolution** (MVS over `go.mod`/`go.sum`, replace
  directives, workspace files, vendoring): rejected. A large, moving
  specification the Go toolchain already implements correctly, and `go list`
  is its supported query interface.
- **Eagerly parse the dependency closure**: rejected. External module closures
  can contain hundreds of packages while analyses touch only a handful
  (`time`, `context`, `encoding/json`, `sdk.encore.dev/v2/...`). Laziness is
  pinned by test — a counting loader proves unreferenced stdlib packages are
  never read.

## Consequences

- `go list` failure (cold cache, no network) degrades, never breaks: the
  session injects an empty index plus a diagnostic and app-only analysis
  still works.
- HIGH durability means an app-file edit does not even *validate* the
  dependency subtree's memos; only a `go.mod`/`go.sum` change (session
  re-runs `go list`, sets the input) invalidates dependency-derived facts.
- The local SDK modules (`sdk.encore.dev/v2`, `framework.encore.dev/v2`)
  are supplied from the local toolchain paths rather than relying on a
  published copy in the module cache, with package names filled lazily by
  `file_header`.
- `*encore.gen.go` is filtered out of every file list so generated code cannot
  paper over an analysis failure.
