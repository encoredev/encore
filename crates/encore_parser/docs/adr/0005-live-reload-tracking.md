# 0005 — Live reload and file tracking

**Status:** accepted (2026-09-28)

## Context

When services are running locally as part of `encore run`, when a file is modified
we want to live-reload the services that have changed. But we also don't want to
spuriously live-reload recompile and restart all services.

## Implementation

In order to do this, we should use Salsa to precisely track dependencies.

Whether the dependencies are on a file level or on a package level depends
on the language. For TypeScript individual files are imported, but in Go
imports target the whole package.

When parsing a service, the service root is folder containing the `encore.service.json` file.
We automatically include all files (with the relevant file extension, based on the service's language)
inside the service root (and subdirectories) as part of the service's files.

We then parse them those files, and we determine which files they import. Together we build up
the transitive closure of all files that are included in the compilation of the service.
This should include files that belong to other dependencies, if (and only if) those dependencies
are local (meaning a `file://` dependency) or a workspace-dependency.

## Clarifications

- **Granularity follows the compiler.** Go and Rust compile a package as a unit, so a file
  depends on every file of its package and on the packages it imports (Go) or depends on by
  path (Rust), plus its `go.mod` or `Cargo.toml`. TypeScript and Python are file-granular: a
  file depends on the files its imports resolve to (dynamic `import()`/`require()` and imports
  inside functions included), plus its `package.json`/`tsconfig.json` or `pyproject.toml`.
  Importing a Python package also runs its `__init__.py`s, so those count too.
- **Resolution uses the workspace alone.** TypeScript imports resolve through relative paths,
  `tsconfig.json` `paths`/`baseUrl` and the workspace's own packages; Python imports through
  the service root, each project's directory (and `src/` layout), and the app root. What
  resolves outside the workspace (installed packages) is not app source.
- **Local dependencies join once used.** A local dependency outside the app root — a Go
  `replace`d or `go.work` module, an npm `file:`/`link:` or enclosing-workspace package, a
  Python path source or uv workspace member — joins the workspace (its sources and manifests
  only, never Encore configs) once the app imports it, so a monorepo's unrelated modules are
  never parsed as part of the app. A Cargo path dependency is declared, and so compiled in, and
  always joins. The watcher watches their directories alongside the app root.
- **Unknowable edges fall back.** When a file's edges cannot be known — Go outside any
  module — every file outside a service counts for its service, as before: an unknown edge
  restarts too much rather than too little.
- **Go dependencies are listed in workspace mode.** `go list` runs against a synthesized
  `go.work` (the app's modules, or the author's own `go.work` carried over, plus the Infra SDK
  as a workspace module), passed via `GOWORK`, so an app with a `go.work` of its own is
  supported and nothing the author wrote is modified.
