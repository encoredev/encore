# Contributing to Encore

We're so excited that you are interested in contributing to Encore!
All contributions are welcome, and there are several valuable ways to contribute.

Below is a technical walkthrough of building, testing and changing the code in
this repository. Head over to the community section for
[more ways to contribute](https://encore.dev/docs/community/contribute)!

This guide gets you from a fresh clone to a pull request. For the details of
each component — toolchain paths, image binaries, the TypeScript packages,
fixture apps — see [DEVELOPING.md](./DEVELOPING.md).

## Prerequisites

- **Rust** (stable, via [rustup](https://rustup.rs)) with `rustfmt` and `clippy`.
- **protoc** — Rust crates generate code from `proto/` in their build scripts.
- **Node.js ≥ 18** and **[bun](https://bun.sh)** — for the TypeScript SDK packages and their tests.
- **Go** — for the Go SDK (`sdk/go`) and the CUE evaluator (`cmd/cueeval-encore`).
- **[uv](https://docs.astral.sh/uv/)** — for the Python SDK (`sdk/py`).
- **Docker or Podman** — for apps with SQL databases, and for building images.

Not every change needs all of them. A change to a single Rust crate needs only
Rust and protoc.

## Repository layout

| Path | What it is |
|---|---|
| `crates/encore_cli` | The `encore` CLI and the daemon it talks to. |
| `crates/encore_parser` | Parses an application into app metadata, with the language frontends in `encore_gotypes` and `encore_tstypes`. |
| `crates/encore_sdk_core` | The shared runtime underneath every language SDK. |
| `crates/encore_gateway` | The gateway in front of services' APIs. |
| `crates/encore_supervisor`, `encore_infra_proxy` | Binaries that run inside the images `encore build` produces. |
| `crates/encore_git_remote` | `git-remote-encore`, the git helper behind `git push encore`. |
| `crates/…` | The rest of the CLI, daemon and runtime, one crate per concern. |
| `sdk/` | The language SDKs: `ts` (TypeScript), `go`, `py`, `rs`, plus `frontend` (browser-side support for generated gateway clients). |
| `xtask/` | Build tasks that are more than a `cargo build`: native runtimes, image binaries, packaging, releases. |
| `proto/` | Protocol Buffer definitions shared across the CLI, daemon and runtimes. |
| `tests/` | End-to-end fixture apps, one per language and framework. |

[CONTEXT-MAP.md](./CONTEXT-MAP.md) describes the main domains and how they
relate. Read the `CONTEXT.md` for the area you are changing before you change
it: it defines the terms the code uses.

## Building

Build the CLI:

```sh
cargo build -p encore-cli          # → target/debug/encore
```

The CLI starts a background daemon on first use, and that daemon keeps running
the binary it started from. After a rebuild, the next command restarts it on
the new binary, unless it is running something (an app, tests, a migration): a
restart would stop it, so the CLI says so and leaves it, and you restart it
yourself when it suits:

```sh
target/debug/encore daemon
```

Then run one of the fixture apps with your build. This one uses a database,
so it needs Docker or Podman:

```sh
cargo xtask build-ts-runtime
cd tests/ts/express-hello-world
bun install
../../../target/debug/encore run
```

Some components are built through `cargo xtask` instead of a plain
`cargo build`:

```sh
cargo xtask build-ts-runtime       # TypeScript native runtime + @encore.dev/sdk and encore.dev dists
cargo xtask build-go-runtime       # encore-sdk-core library + header for sdk/go
cargo xtask build-py-runtime       # Python native extension
cargo xtask build-image-bins       # supervisor, gateway and infra proxy for images
```

Run `cargo xtask --help` for the full list. Don't use a plain `npm run build`
in the TypeScript SDK packages: it produces a dist without the native
bindings. Always rebuild through `cargo xtask build-ts-runtime`.

Building Go apps needs Go on `PATH` and the path to the Go SDK. Put the SDK
path in a `.env.local` at the repository root, as described in
[DEVELOPING.md](./DEVELOPING.md#api-framework-toolchain-paths).

## Testing

The workspace is large, so test the crates you touched:

```sh
cargo test -p encore-cli -p encore-parser
```

CI runs the whole workspace with [nextest](https://nexte.st):

```sh
cargo nextest run
```

Snapshot tests use [insta](https://insta.rs). When a snapshot changes, check
the diff is what you meant, then accept it from the crate's directory with
`cargo insta accept`.

The SDKs have their own suites:

```sh
cd sdk/ts/infra && bun test                 # needs a current `cargo xtask build-ts-runtime`
cd sdk/go && go test ./...
cd sdk/py/infra && uv run pytest
```

Each fixture app under `tests/` has a `check.txt` that `encore check` runs
against a fresh instance of the app:

```sh
cd tests/rs/axum-hello-world
../../../target/debug/encore check < check.txt
```

## Before you open a pull request

Run the checks CI runs on the Rust code:

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo nextest run
```

If you changed the Python SDK, also run these from `sdk/py/infra`:

```sh
uv run ruff check .
uv run ruff format --check .
uv run ty check
```

Then:

- **Keep pull requests focused.** One change per pull request is easier to
  review than several, and easier to revert.
- **Write commit messages in the imperative mood** ("Add bucket listing",
  not "Added bucket listing"), with a body explaining *why* when the subject
  doesn't.
- **Add tests** for new behavior and for bugs you fix.
- **Record design decisions.** If your change settles a question someone would
  otherwise ask again, add an ADR to the `docs/adr/` directory of the area
  you changed (for example `crates/encore_parser/docs/adr/`). If it introduces
  or changes a domain term, update that area's `CONTEXT.md`.
- **Don't commit generated or local files**: `encore_gen/`, `.env.local`,
  build output under `target/` or an SDK's `dist/`.
