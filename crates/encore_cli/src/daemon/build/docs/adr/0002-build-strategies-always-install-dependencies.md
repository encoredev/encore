# Build strategies always install dependencies at build time

Every build strategy produces a **self-contained, ready-to-run release layout**,
with dependencies installed at build time, regardless of the output format.
Packaging (`dist`/`oci`/`docker`) then delivers or layers whatever the strategy
produced — no packaging-side, per-language install logic.

## Decision & consequences

- **Go and Rust** compile to self-contained binaries.
- **Python** installs dependencies at build time (`uv sync` / `pip install`) into
  the release layout, rather than shipping source + lockfile and recreating the
  environment on boot (which would require network access and break immutable
  images).
- **TypeScript** (and `script` builds) installs packages in the checkout before
  building, using the package manager named in `packageManager` (else the
  lockfile's, else npm) from the lockfile, filtered to the workspace members
  being built (`daemon/build/install.rs`). It never reaches outside the project:
  the service's package is searched within the app, and an enclosing workspace
  only within its Git or jj repository. `build.install` overrides the install
  command or disables it (`[]`). Assembling then copies the runtime
  `node_modules` closure from the checkout into the release layout.
- The container layer split falls out naturally: installed dependencies form the
  dependencies layer, and compiled artifacts / source form the app layer.
- Release layouts are **platform-specific** because they contain compiled or
  installed native artifacts, so `--platform` is an input to the build itself,
  shared by all outputs — not a packaging detail.
