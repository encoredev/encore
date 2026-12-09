# Module resolution comes from `oxc_resolver`, injected as a HIGH-durability input

Import resolution — Node's algorithm over relative paths, `node_modules`,
`package.json` `exports`/`types` conditions, and `tsconfig.json` `paths` — is
run by the *session layer* using `oxc_resolver` (the resolver rolldown itself
uses), and injected into the [`Toolchain`] input behind the `ModuleResolver`
trait seam. Queries never touch the filesystem; they ask the Resolver for
`(importer_dir, specifier) → path` and read dependency file text through the
`FileLoader`, both governed by one epoch the session bumps on any watcher
event under `node_modules`, a lockfile, or a tsconfig.

This is the `go list` decision (`encore_gotypes` ADR 0003) transposed:
resolution state that is not a pure function of salsa-visible inputs lives
*outside* the query graph, replaced atomically as one Toolchain event.

Two invariants make it sound:

- For a fixed Toolchain state, resolution of the same pair returns the same
  answer (the session guarantees it by swapping the Toolchain on any change).
- Failure is not an error: an unresolvable import resolves to `None`, the
  module declares nothing, and the *consumer* reports it at the import site.

In `encore_parser`'s session, workspace-relative imports resolve purely
against the live file set (no disk), while bare specifiers go to a
`DiskResolver` (`oxc_resolver` with types-first conditions); results under
the app root are relativized, while `node_modules` paths stay absolute for the
disk loader.

## Considered Options

- **Resolve inside queries** (walk `node_modules` from a tracked function):
  rejected. Disk state on the edit loop's critical path, and the answer
  isn't a pure function of inputs salsa can see — `bun install` changes it
  without any workspace edit.
- **Port Node/TypeScript resolution**: rejected. `package.json` `exports`
  conditions, extension substitution, `tsconfig` `paths`/`baseUrl`, pnpm
  symlink layouts — a large, moving specification `oxc_resolver` already
  implements and rolldown battle-tests. Sharing one resolver between the
  bundler and parser also ensures they agree on every import.
- **Eagerly load the dependency closure**: rejected. `node_modules` contains
  thousands of files while analyses touch only a handful. Dependency modules
  parse on demand through the loader.

## Consequences

- HIGH durability: an app-file edit does not even validate dependency-module
  memos; only a Toolchain swap (lockfile / `node_modules` / tsconfig event)
  invalidates dependency-derived facts.
- `.d.ts` resolution comes free: the `types` condition is first in the
  session resolver's condition list, so typed packages resolve to their
  declarations without a special case.
