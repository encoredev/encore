# Build hooks run around the build strategy

A service or static frontend may declare `before` and `after` lifecycle hooks
inside `build`, `dev`, and `test` in `encore.service.json` and
`encore.frontend.json`:

```json
"build": {
  "before": "bun install --frozen-lockfile && bun run build",
  "after": { "command": "ls $ENCORE_OUTPUT_DIR", "env": { "NODE_ENV": "production" } }
}
```

A service's `build` runs its language's built-in strategy unless `cmd` replaces
it. The motivating case is a Go service serving an embedded frontend
(`//go:embed all:dist`): `vite build` must write `dist/` before `go build`
runs, while keeping the built-in Go strategy (cgo, the `encore_static` tag, the
Go workspace overlay that provides the SDK). Hooks add steps without giving up
the language strategy.

## Decision

- **Shape.** A hook is a shell command string, or an object
  `{"command": "...", "env": {...}}` (unknown keys are errors). On Unix it runs
  with `sh -c`; on Windows with `cmd.exe /d /s /c "<line>"`, so `&&`, pipes,
  and variables work naturally. Its `env` may not set Encore's reserved
  variables (`ENCORE_*`, `PORT`). In the IR, hooks sit beside the command
  config (`build_hooks`, etc.).
- **When.**
  - `build.before` and `build.after` run during `encore build` (and deploys):
    `build.before` runs after package installation (ADR 0002) and before the
    strategy builds; `build.after` runs after the strategy builds (and after
    TypeScript native modules are staged), or for a static frontend before its
    output files are delivered.
  - `dev.before` and `dev.after` run around the process in `encore run`.
  - `test.before` and `test.after` run around test execution in `encore test`.
- **Where, and with what.** Hooks run in the unit's root directory with its
  build environment (the client's environment over its `.env` files and
  `--build-env`, ADR 0010), plus for a service `ENCORE_SERVICE`,
  `ENCORE_OUTPUT_DIR` (its staged release, when the host stages one), and for
  Go services `GOWORK` (so `go generate` resolves the SDK like the build does),
  then the hook's own `env`. Static frontend hooks receive the same environment
  as the frontend's build command.
- **Failure.** Output streams to the client tagged with the unit. A hook that
  cannot start or exits non-zero fails the build, naming the hook as written in
  config (e.g. `the build.before hook of frontend "web" failed`).
- **The buildx backend (ADR 0004)** builds in a container from the app context.
  `build.before` runs on the host before the container build so generated files
  are included in the build context (with no `ENCORE_OUTPUT_DIR`, since the
  host stages no release). `build.after` operates on the staged release, so a
  service with `build.after` uses the daemonless backend instead; because
  daemonless Go cross-compilation disables cgo (which the SDK needs), a Go
  service with `build.after` builds into an image only on a host matching the
  target platform.

## Considered options

- **A separate top-level `hooks` object**: rejected. `before` and `after` are
  unambiguous directly inside `build`, `dev`, and `test`.
- **An argv list (like `cmd` and `install`)**: rejected for hooks. Common hooks
  are shell pipelines (`bun install && bun run build`), which an argv list
  would force into non-portable `["sh", "-c", ...]` invocations.
- **Running every hook inside the buildx container**: rejected. A language's
  build container only carries that language's toolchain (e.g. no Node/Bun in a
  Go build container).
- **Falling back to the daemonless backend for any hook**: rejected. On macOS,
  daemonless Go builds lack cgo, which would break the primary embedded-frontend
  use case.
