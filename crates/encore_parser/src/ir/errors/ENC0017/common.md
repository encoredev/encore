# Invalid frontend definition

An `encore.frontend.json` file could not be parsed as a valid standalone frontend manifest.

## Why this happens

An `encore.frontend.json` defines a static (browser-only) frontend such as a Vite SPA, static-site generator, or compiled web bundle. It must be strict JSON with valid `name`, `lang`, and phase configuration. Unknown and removed keys are rejected so misconfigurations fail early.

Common causes:

- **Invalid `name`**: must follow DNS-label rules (1–63 characters, lowercase letters, digits, and hyphens, starting with a letter, not ending with `-`, no `--`; `all` and `shared` are reserved). For example, `admin-web` is valid, while `admin_web` and `AdminWeb` are rejected.
- **Invalid or missing `lang`**: must be `"typescript"`, `"go"`, `"rust"`, or `"python"`.
  - For `"typescript"`, `build`, `dev`, and `test` default to the matching `package.json` scripts via the detected package manager (or specify `script` / `cmd`).
  - For other languages, `build` must specify a `cmd` that produces the static output files; `dev` and `test` default to the language's standard commands (`go run .` / `cargo run` / `python main.py`; `go test ./...` / `cargo test` / `pytest`) or take a custom `cmd`.
- **Removed or unsupported keys**:
  - `run` was replaced by `dev`.
  - `prebuild` and `postbuild` were replaced by `before` and `after` hooks inside a phase.
  - Phases no longer take a `type` field, and `env_prefixes` has been removed.
  - A `server` section is not allowed in `encore.frontend.json` — SSR/server-side frontends must be hosted in a service instead.

## How to fix

Use valid strict JSON with `"$schema"` for editor validation:

```json
{
  "$schema": "https://encore.dev/schemas/frontend.schema.json",
  "name": "web",
  "lang": "typescript",
  "gateways": ["api"],
  "dev": { "script": "start" },
  "build": { "output": "dist" }
}
```

Optional top-level serving fields include `not_found`, `trailing_slash`, `redirects`, `rewrites`, `headers`, `content_security_policy`, and `files`, and `build` also accepts `exclude` globs.

A non-TypeScript static-site generator must provide `build.cmd`:

```json
{
  "$schema": "https://encore.dev/schemas/frontend.schema.json",
  "name": "site",
  "lang": "go",
  "build": { "cmd": ["go", "run", "./cmd/gen"], "output": "public" }
}
```

## Workarounds

- **Frontends with server-side code (Next.js, Remix, SvelteKit SSR, API routes)**: replace `encore.frontend.json` with an `encore.service.json` containing `"frontend": { "gateways": ["api"] }`. This keeps frontend hosting and Gateway Client generation while running a server process with full Infra SDK access.

## Related

- [ENC0018: Duplicate frontend](https://encore.dev/docs/errors/ENC0018) — two frontends sharing a name
- [ENC0019: Infrastructure resource declared in a frontend](https://encore.dev/docs/errors/ENC0019) — backend resources inside a static frontend
- [ENC0050: Frontend name conflicts with a service or gateway](https://encore.dev/docs/errors/ENC0050) — namespace collision across component types
- [ENC0022: Unknown gateway](https://encore.dev/docs/errors/ENC0022) — listing an undeclared gateway in `"gateways"`
