# multi-service-example

A single Encore app made up of **four services, one per supported language** —
Go, Python, Rust, and TypeScript — plus **two frontends** that exercise the two
web-hosting models: a static Vite SPA and a service-hosted Next.js app. It is a
test fixture for the parser's multi-service discovery and, more importantly, for
the local run orchestrator running services and frontends written in different
languages side by side.

## Layout

```
multi-service-example/
├── encore.app.json         # marks the app root ({}), shared by all services
├── .encoreignore           # keeps scripts/ out of the parser
├── check.txt               # `encore check` spec
├── go/                     # Go service        (sdk.encore.dev/v2, net/http)
│   ├── encore.service.json # { "name": "go",         "lang": "go" }
│   ├── main.go
│   └── migrations/
├── python/                 # Python service    (encore SDK, FastAPI)
│   ├── encore.service.json # { "name": "python",     "lang": "python" }
│   ├── main.py
│   └── migrations/
├── rust/                   # Rust service      (native encore SDK, axum)
│   ├── encore.service.json # { "name": "rust",       "lang": "rust" }
│   ├── src/main.rs
│   └── migrations/
├── typescript/             # TypeScript service (encore.dev, express)
│   ├── encore.service.json # { "name": "typescript", "lang": "typescript", "dev": { "cmd": ["bun", "index.ts"] } }
│   ├── index.ts
│   └── migrations/
├── gateway/
│   └── encore.gateway.json  # { "name": "api" }: the app's gateway
├── spa/                     # Vite SPA — a STATIC frontend (browser-only code)
│   ├── encore.frontend.json # { "name": "spa", "lang": "typescript", "gateways": ["api"] }
│   ├── vite.config.ts       # binds the injected port; proxies /api → the gateway
│   └── src/main.ts          # fetches every service's greeting through /api
├── nextjs/                  # Next.js — a frontend hosted as a BACKEND SERVICE
│   ├── encore.service.json  # { "name": "nextjs", "lang": "typescript", "frontend": { "gateways": ["api"] } }
│   └── app/page.tsx         # a Server Component that SSR-fetches through the gateway
└── scripts/                # one-off scripts for `encore exec` (not a service)
    └── seed.ts             # seeds a greeting into all four services' databases
```

## Architecture

```
browser ─┬─ spa (Vite, proxies /api) ─┐
         └─ nextjs (SSR) ─────────────┴─ gateway `api` ─ typescript (exposed at /) ─┬─ go
                                                                                    ├─ python
                                                                                    └─ rust
```

The `typescript` service is the app's public front (a BFF): its
`encore.service.json` exposes it through the gateway `api` at `/`. The `go`,
`python` and `rust` services are internal, reached by name through the run
proxy at `service("<service>").url` (from `@encore.dev/sdk/env`).

There is exactly one `encore.app.json` (at the root) — the directories are
**services and frontends of the same app**, not separate apps. The parser
discovers a service for every `encore.service.json` and a frontend for every
`encore.frontend.json` it finds while walking the app root, so adding either is
just a matter of dropping in another directory.

## What each service does

Every service is deliberately small and self-contained, so the example stays
about *running multiple languages together* rather than about any one feature.
Each service owns its **own** SQL database (named after the service, so the four
never collide) seeded with a one-line greeting, and exposes two routes:

- `GET /` — returns the greeting read from this service's database. Exercises the
  full path: the daemon provisioned the database, applied `./migrations`, and
  injected this service's runtime config, all while the other three services run
  alongside.
- `GET /whoami` — returns `service=<name> lang=<lang>`, reading only the
  `ENCORE_SERVICE` environment variable. A liveness probe that works the instant
  the process is up, before any infrastructure is touched.

The TypeScript service also has `GET /greetings`, which calls the other three
services' `GET /` and `GET /whoami` and returns every service's greeting and
`whoami` line, its own included:

```json
{ "go": { "greeting": "…", "whoami": "service=go lang=go" }, "python": {…}, "rust": {…}, "typescript": {…} }
```

It is the one cross-service call, there to show a trace spanning all four
languages (see [Tracing, logs and metrics](#tracing-logs-and-metrics)).

## The two frontends

Both frontends consume the app's only gateway, `api`, and render the same
thing — every backend service's greeting and `whoami` line — but they differ in
their **host**, the compute profile behind the web surface:

- **`spa/` is a static frontend** (`encore.frontend.json`). It ships only
  browser code. `encore run` gives it a **stable** local origin (persisted per
  app+namespace, so browser cookies and bookmarks survive restarts) and starts
  its Vite dev server when that origin is first opened. A static frontend gets
  **no** runtime config and **no** infra access — declaring an Encore resource
  under its root is a parse error.

- **`nextjs/` is a frontend hosted as a backend service**
  (`encore.service.json` with a `frontend` section). It is an ordinary Service,
  so it gets the full service treatment — runtime config, service discovery, and
  the ability to reach backend infra directly — and *additionally* the frontend
  delivery features. Its Server Component fetches `GET /greetings`
  **server-side** through the gateway before sending the browser any HTML.
  Server-to-server, so there is no CORS to contend with.

The line between the two is server-side code: a frontend with any is hosted
by a Service. See `crates/encore_parser/docs/adr/0002-frontend-host-model.md`.

Both make one request, `GET /greetings`, to the gateway, which routes it to
the `typescript` service. Where the gateway is, each reads from `API_URL`,
falling back to the `api` gateway's path on the app port, `http://localhost:4000/api`:
Encore leaves a frontend's gateway URLs to the app. The SPA can't call the gateway cross-origin (the
backend services set no CORS headers), so `vite.config.ts` proxies same-origin
`/api/*` to it; the Next.js server fetches the gateway directly.

## Tracing, logs and metrics

Each service uses its Encore SDK to trace incoming requests, wrap its database
query in a `load greeting` span, and write logs with trace and span IDs.
`GET /greetings` uses Encore's service-aware fetch to call Go, Python, and Rust
twice each (`GET /` and `GET /whoami`). The calls appear in the same trace as
the incoming request, along with the downstream requests and queries.

Each service's `GET /` increments `<service>.greetings`, labeled `seeded`
according to whether the greeting came from the database. It also increments
the shared `greetings.served` counter, labeled `source` (`database` or
`default`). TypeScript declares the shared metric; Go, Python, and Rust bind
it by name. Use `encore metrics list` to see the metrics, or
`encore metrics get greetings.served --group-by service.name` for a breakdown
by service. The Go service also records greeting sizes in `greeting.size`.

## Run it

From this directory:

```sh
encore run
```

Open the SPA URL it prints: the page's one request, `GET /api/greetings`,
reaches all four services. List the traces and show it:

```sh
encore trace list            # GET /greetings
encore trace get <trace id>
```

`encore check < check.txt` calls `/`, `/whoami` and `/greetings` through the
gateway.

The orchestrator discovers the `encore.service.json` and `encore.frontend.json`
files, provisions a database per service, and starts each service in its own
process (with its language's default command, or its `dev` command), handing
each a distinct `ENCORE_LISTEN_ADDR` plus its `ENCORE_RUNTIME_CONFIG` and
`ENCORE_APP_META`. The two frontends get stable
ports, printed as the run starts, and start when your browser first opens one.
The static SPA gets only its address; the service-hosted Next.js app gets the
full service treatment.

## One-off scripts with `encore exec`

`scripts/` holds scripts that use the app's infrastructure without being a
service (`.encoreignore` lists it, so the parser skips the directory). `encore exec` runs any command with the Encore runtime attached to
the app's run, as `encore run` runs it (started if it isn't running): the
command can call any service, and uses the same databases, buckets, topics
and Redis as the services, on demand as it touches them.

`scripts/seed.ts` imports all four services' databases with
`Database.named(...)` (a reference to infrastructure declared elsewhere —
the script declares none of its own) and seeds a greeting into each:

```sh
cd tests/multi/multi-service-example
bun install --cwd scripts    # first time only
encore exec bun scripts/seed.ts
encore exec bun scripts/seed.ts "Custom greeting"
```

Because the command uses the run's own databases, the effect is immediately
visible: seed a greeting, then hit each service's `GET /` and it returns the
message just inserted. It also works with no run active — exec starts it, and
databases are created and migrated on first use.

### Per-language prerequisites

Each service builds the same way as its single-language sibling under
`tests/<lang>/…`:

- **Go** links the Rust `encore_sdk_core` C library over cgo, so build that
  library first from the repo root (and keep it rebuilt when the core changes):
  ```sh
  cargo xtask build-go-runtime
  ```
  Then `CGO_ENABLED=1` is required (the default when a C toolchain is present).
- **Python** uses the Encore SDK as a local maturin project resolved via `uv`;
  `uv run` (or `uv sync`) compiles its native extension on first use.
- **Rust** is a member of the repo's Cargo workspace (`cargo run` builds it via
  the workspace).
- **TypeScript** uses the local `@encore.dev/sdk` via a `file:` dependency.
  Run `cargo xtask build-ts-runtime` from the repo root, then `bun install` in
  `typescript/`.
- **Frontends** are standard off-the-shelf projects (no local Encore
  dependency); install their packages once with bun, matching the run commands
  in their configs:
  ```sh
  bun install --cwd spa       # Vite
  bun install --cwd nextjs    # Next.js
  ```
