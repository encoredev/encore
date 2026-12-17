# Developing Encore

How to build, install, and run the components in this repository during
development. This covers the Rust-based stack (`crates/`, `sdk/`, `xtask/`);
the legacy code that remains (`cli/cmd/git-remote-encore`, `pkg/`, …) is
frozen and built through its own existing tooling.

For what the pieces *are* and how they relate, see [CONTEXT-MAP.md](./CONTEXT-MAP.md).

## Prerequisites

- **Rust** (stable, via rustup) — everything in `crates/` and `xtask/`.
- **Node.js ≥ 18** and **bun** — the TypeScript SDK packages and their tests.
  npm is used for the SDK packages' own installs; bun for app fixtures and tests.
- **A container engine or external Postgres** for apps that use SQL databases:
  `encore run` provisions databases via docker/podman, or you can remap them to
  an external server with `[resources.postgres]` in `.encore/settings.toml`
  (see `crates/encore_lib/src/settings/resources.rs`). Object storage and pubsub need nothing —
  they run as in-process emulators. A topic can be put on an NSQ of your own
  with `[resources.pubsub]`, or every topic with `[pubsub] default-broker`
  (see `crates/encore_lib/src/settings/default.toml`).

## Publishing a new release

Run **Release v2 CLI** in `encoredev/releaser` on its default branch. Enter an
alpha or beta version such as `v2.0.0-alpha.2` and leave `source_sha` empty.
The workflow creates `release/2.0` from `main` for the first release in the
series. For subsequent releases it merges `main` into that branch. It commits
any version, lockfile, and channel changes, pushes the branch, and publishes
from the exact commit shown in the run summary.

Choose a new prerelease number for each release. If a merge conflicts, resolve
it on the release branch and start a fresh run. Retry failed publication jobs
from the original run. To publish an already prepared commit, enter its full
SHA in `source_sha`.

### Release versions

To get previous releases use: 
```sh
gh release list
```

The versions follow semantic versioning standard, and should always be incremental, 
a non identical artifact with conflicting versions will fail.

Release channels are committed in the file `crates/encore_cli/RELEASE_CHANNEL`, 
this makes the channel a good target for feature gating etc. Since checking out the 
release commit contains all information for identical builds.

Build id's should always be incremental for the same version, so an identical version, 
with identical release channel can still have several builds, where n > n-1.


## The CLI and daemon

The active `encore` CLI and daemon live in `crates/encore_cli`:

```sh
cargo build -p encore-cli        # → target/debug/encore
```

The CLI is a thin RPC client; the daemon owns app lifecycle logic and is
spawned automatically on first use. After a rebuild, the next command restarts
the daemon on the new binary, as it does a daemon started from another build
or on another account or other local state (`ENCORE_CONFIG_DIR`,
`ENCORE_PLATFORM_API_URL`). Other `ENCORE_*` settings the daemon keeps from
when it started. A daemon running something — an app, tests, a migration, a
database connection — is left as it is, since a restart would stop it; the CLI
says so, and you restart it yourself when it suits, or to have it take other
settings:

```sh
target/debug/encore daemon
```

Encore keeps its own state in the platform's cache, data and config
directories: the daemon's socket and log, run state and traces in
`<cache>/encore`, `encore run`'s databases and components in
`<data>/encore`, credentials and the daemon's database in
`<config>/encore`, and settings beside them. `ENCORE_HOME`, an absolute
path, puts all of it under one directory instead (`$ENCORE_HOME/cache`,
`$ENCORE_HOME/data`, `$ENCORE_HOME/config`), on every OS: on Windows,
setting `HOME` moves none of it. Since the socket moves with it, a CLI
with an `ENCORE_HOME` of its own starts and talks to a daemon of its own,
which is how to run one beside your usual daemon without touching it.
`ENCORE_CONFIG_DIR` still wins for the config directory, and the Go CLI,
which shares that directory, knows only `ENCORE_CONFIG_DIR`. The layout and
the rest of the rules are in `crates/encore_lib/src/paths.rs`.

Useful commands while developing:

```sh
target/debug/encore run          # run the app in the current directory
target/debug/encore check        # run a request spec against a fresh app instance
target/debug/encore build ...    # dist/OCI/docker image outputs
```

### Looking up SDK examples

`encore llm-rules init` writes a short starting guide. Keep detailed SDK
examples in the published documentation. The CLI and MCP share a search
implementation in `crates/encore_cli/src/docs`.

```sh
encore docs search "database migrations" --lang python
encore docs get py/primitives/databases#creating-a-database --examples
encore docs get py/primitives/pubsub#creating-a-topic py/primitives/pubsub#publishing-events
```

Search sends the query and language filter to the public CLI index
(`encore_docs_v2_cli`). Keep secrets and private code out of queries.
Use `--json` on search to get the same result objects as MCP `docs_search`.
Pass a result's `docs_get` object
to MCP `docs_get` to read just that section from encore.dev. Published
pages can change independently of the installed CLI. Without a network
connection, `docs_get` still supports a short overview and local ENC
diagnostics.

The Algolia client sends two searches in one HTTP request. It asks for 60
general results and up to 20 matches on resource, framework and topic fields.
The client ranks both sets against the original query and returns at most
three unique sections. If the CLI index or its search fields are missing,
search falls back to one query against the existing website index
(`encore_docs_v2`). Evaluation indexes report that error directly.

Search prefers the nearest service's SDK and dependencies when available.
An explicit language wins. Dependency names and file paths stay local. Use
`--examples` for complete fenced blocks or `--page 2` to continue a long
passage (MCP arguments `examples` and `page`). A single section can exceed
the usual 5,000-byte target to keep a code block intact. If that would
exceed the 24 KiB MCP response limit, `docs_get` returns the section URL.
The CLI still prints the complete block.

Pass up to six section IDs as CLI arguments or as an array in MCP
`sections` instead of `section`. Duplicate IDs are skipped. Multiple
sections share a 5,000-byte response limit in request order. Keep the same
IDs and options when advancing pages. For a first look at several sections,
use `--compact` (MCP `compact: true`). The preview selects whole paragraphs
and examples where possible. Omit it for all details, pagination or
examples-only reads. Oversized code blocks have a link to
read the individual section instead. The CLI and MCP share a five-minute
local cache of public Markdown pages under Encore's cache directory
(`docs/v2`, 64 slots of up to 1 MiB each). For development, set `ENCORE_DOCS_EVAL_INDEX` to
`encore_docs_v2_cli_staging` or to a temporary `encore_docs_v2_eval_<id>`
index. Markdown still comes from encore.dev.

To measure exact section matches, run
`python3 crates/encore_cli/tests/docs/eval.py target/debug/encore results.json`
from the repository root. Add `--holdout` with a different output file for
the reserved questions. The default set expands 25 prompts across four SDKs.

### Finding service templates

```sh
encore service templates --lang python
encore service templates --lang python --category framework
encore service templates --search "stripe webhook"
encore service template python-fastapi --file main.py
```

`encore service templates` and MCP `service_templates` use the same platform
catalog of `services/` on the `cloud-sdk` branch of `encoredev/examples`.
Combine `--lang`, `--category` and `--search` (MCP `query`). Search sends up to
100 characters to the platform to rank templates by metadata.
Use `--json` for the metadata array, including descriptions and tags.
To try unpublished templates locally, point `ENCORE_SERVICE_TEMPLATES_DIR` at
the checkout's `services/` directory. Local search matches all keywords in
the metadata. Listing and previewing work outside an app and write no
service files. Use `encore service new <name> --template <id>` to create one.

### The SDK an app's services depend on

`encore run`, `encore test` and `encore build` make each TypeScript, Python and
Rust service depend on the CLI's own SDK before they use it
(`crates/encore_cli/src/sdk_deps`), as Encore v1 did for `encore.dev`. A
dependency on an older SDK, or of another kind (a range, another path), is
rewritten to it, pinned exactly, and the service's packages installed again
(`npm install` or the like, `uv lock`). One on a newer SDK fails the command,
asking for `encore version upgrade`. Go services need none of this: their
`go.work` already points at the installation's SDK.

What the CLI's SDK is depends on the build:

- **A release** (the `alpha`, `beta` or `stable` channel): the registries'
  packages of its version — `"@encore.dev/sdk": "2.0.0-beta.6"`,
  `encore-dev==2.0.0b6`, `encore-dev = "=2.0.0-beta.6"`.
- **A build in this checkout** (`target/debug/encore`): this checkout's SDK
  sources — `file:<checkout>/sdk/ts/infra`, an editable `<checkout>/sdk/py/infra`
  in `[tool.uv.sources]`, `path = "<checkout>/sdk/rs/encore"`. Running it on an
  app rewrites the app's manifests to these absolute paths; don't commit them.
  The fixture apps under `tests/` point here with relative paths, which count
  as the same.
- **Any other build**, such as the `dev`-channel builds of `main` the
  platform builds apps with: the packages its distribution bundles in `sdk/`
  (`npm/`, `pypi/`, `crates/`; `cargo xtask dist --sdk-packages`), as nothing
  of its version is published.

`cargo xtask dist --target <triple>` writes the CLI's archive,
`dist/encore-<triple>.tar.gz`, and an archive of each runtime it builds, as a
component (`encore component`): `dist/components/<name>/<os>-<arch>.tar.gz`,
with their checksums in `dist/components/fragment-<os>-<arch>.json`. A
`dev`-channel build (`crates/encore_cli/RELEASE_CHANNEL`, `dev` in a checkout)
also bundles them in the archive's own `components/`, as nothing of its version
is published to download them from; a release's archive holds the CLI and the
Go SDK's sources alone. `.github/RELEASES.md` has how a release publishes them.

### Pushing to deploy: the git remote helper

`encore platform link` writes a git remote whose URL is `encore://<app-id>`, and
git only understands that scheme if it can find an executable named
`git-remote-encore` on `PATH` — that naming rule is git's, which is why the
helper cannot be a subcommand of `encore`:

```sh
cargo build -p encore-git-remote  # → target/debug/git-remote-encore
```

A distribution ships it in `bin/` beside `encore`, so an installed CLI has it
on `PATH`. For a development build, put it beside the CLI on `PATH` and
`git push encore` works; leave it out and
git reports `git: 'remote-encore' is not a git command`, which says nothing
about Encore. `encore platform link` looks for it and warns when it is missing.

Installed as `git-remote-encorelocal`, the same binary serves `encorelocal://`
URLs against `localhost:9040` instead — it reads argv[0] to decide. Point
`encore platform link` at that scheme with `ENCORE_GIT_REMOTE_SCHEME=encorelocal`,
alongside the `ENCORE_PLATFORM_API_URL` that redirects the rest of the CLI.

The credential file is shared with the Go CLI, so the Go helper in
`cli/cmd/git-remote-encore` works against v2 credentials too — useful for
telling a helper problem apart from a server one.

### Self-hosted Docker images

For an app that builds one image, generate a starting config once.

```sh
encore build docker --tag my-app:local --metadata-out ./metadata
encore build infracfg ./metadata -o infra.config.json
```

Add the resources the app uses, review the file and commit it. Anyone with
the image can read every literal in the file. Keep credentials out of Git and
the image by referencing runtime variables, for example
`"username": "${DB_USERNAME}"`, `"password": "${DB_PASSWORD}"` and
`"max_connections": "${DB_POOL}"`. Review generated service settings too,
since they may include literal values from the app's `.env` files.

Check the maintained file in CI and include it in subsequent builds.

```sh
encore build check --config infra.config.json
encore build docker --tag my-app:local --config infra.config.json
docker run --rm -p 8080:8080 -e ENCORE_SERVICE_AUTH_KEY \
  -e DB_USERNAME -e DB_PASSWORD -e DB_POOL my-app:local
```

Export the variables before running the container. Use the same signing key
for services that call each other. For multiple images, use
`--tag 'my-app-{name}:local'`, generate with `-o 'infra.{image}.json'` and
pass `--config 'infra.{image}.json'` to both commands.

`build check` works offline and lists the variables the file references.
`build docker` checks all selected configs before building and reports which
variables already have defaults when it can inspect the resulting image.
The supervisor resolves references when the container starts. Override the
embedded file by mounting another file and setting `ENCORE_INFRA_CONFIG_PATH`
to its path inside the container. Omit `--config` to supply all configuration
at deployment time.

### Image binaries

Every image `encore build docker`/`oci` makes runs Encore's own binaries:
`encore-supervisor` (the entrypoint, which serves the container's edge with the
gateway core linked in), and — in an image that runs a service of an app with
SQL databases — `encore-infra-proxy`
(`crates/encore_cli/src/daemon/build/docs/adr/0007-the-supervisor-is-the-containers-edge.md`).
They are built for the image's platform, as static musl binaries, not for the
host:

```sh
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl   # once
brew install zig && cargo install cargo-zigbuild                          # once
cargo xtask build-image-bins                    # → target/image-bin/linux-<host arch>/
cargo xtask build-image-bins --platform linux/amd64 --platform linux/arm64
```

It also builds `encore-gateway`, a container's edge as a process of its own,
which no image holds.

Their C dependencies (aws-lc-sys for rustls, ring, jemalloc)
need a C compiler for the musl target. With `zig` and `cargo-zigbuild` on
`PATH`, xtask builds with `cargo zigbuild`, zig being that compiler for every
target. Without them it runs `cargo build`, which needs a Linux host with a
musl C toolchain, and on other hosts it stops.

Without zig, build them in a container, one platform per run (for arm64:
`linux/arm64`, `linux-arm64` and `aarch64-unknown-linux-musl`):

```sh
mkdir -p target/image-bin/linux-amd64
docker run --rm --platform linux/amd64 -v "$PWD":/src:ro \
  -v "$PWD/target/image-bin/linux-amd64":/out -w /src rust:alpine sh -c '
    apk add --no-cache musl-dev clang-dev llvm-dev perl make cmake linux-headers protoc g++ &&
    CARGO_TARGET_DIR=/tmp/target cargo build --release --target x86_64-unknown-linux-musl \
      -p encore-supervisor -p encore-gateway -p encore-infra-proxy &&
    cd /tmp/target/x86_64-unknown-linux-musl/release &&
    cp encore-supervisor encore-gateway encore-infra-proxy /out/'
```

A platform other than the engine's own runs emulated, and slowly; if the
engine's VM runs out of memory, add `-e CARGO_BUILD_JOBS=2`.

The CLI looks for them in `<its own dir>/../image-bin/<os>-<arch>/`, so
`target/debug/encore` finds `target/image-bin/`, but a copy installed anywhere
else does not, and the build fails with `encore-supervisor for linux/amd64 has
not been built`. Either copy them beside the installed CLI (into
`<prefix>/image-bin/`, for a CLI at `<prefix>/bin/encore`), or set
`ENCORE_IMAGE_BIN_DIR` to the absolute path of `target/image-bin` in
`.env.local` (below), which every CLI inside the checkout reads. A development
build never downloads them; a release build fetches missing ones from the
release bucket.

Rebuild them after changing `crates/encore_supervisor`, `crates/encore_gateway`
or `crates/encore_infra_proxy`, or images keep running the old code.

A build for a platform other than the host's (`--platform linux/amd64` on an
arm64 machine, say) also needs the TypeScript and Python SDK runtimes for that
platform: the installation's are built for the host. They are kept beside the
binaries, under `image-bin/<os>-<arch>/runtimes/`, laid out as an installation's
`runtimes/` is: `js/encore-runtime.node`, `python/_encore_runtime.abi3.so`,
`python/cp314t/_encore_runtime.so`, `python/cp315t/_encore_runtime.so`, and the
runtimes' gateway variants, `js/encore-runtime-gateway.node`,
`python/_encore_runtime_gateway.abi3.so`, `python/cp314t/_encore_runtime_gateway.so`
and `python/cp315t/_encore_runtime_gateway.so`, which only a service hosting a gateway
is given. `cargo xtask dist --target <linux triple>`
stages its platform's there; on another host, take them from that platform's
runtime components instead (`dist/components/runtime/*/linux-<arch>.tar.gz`,
unpacked into `js/` and `python/`). Without
them a cross-build of a TypeScript or Python service fails naming the missing
file. A Python cross-build installs its dependencies' wheels for the target
too, when it installs them with uv and knows the service's Python version
(`.python-version` or `requires-python`); pip installs the host's, with a
warning.

`encore-infra-proxy` embeds [PgDog](https://github.com/pgdogdev/pgdog) through
Encore's fork, [encoredev/pgdog](https://github.com/encoredev/pgdog), which adds
the `pgdog::embed` library target upstream lacks (no signal handlers, no admin
database) and a `require` TLS mode. Building it needs libclang, for
the bindings to PgDog's SQL parser. PgDog is AGPL-3.0, and so is that binary:
its `LICENSE`, and a `NOTICE` saying where its source is, are in
`crates/encore_infra_proxy`, and an image that carries it has both in
`/encore/licenses/infra-proxy/`.

### API Framework toolchain paths

Go API Framework apps build with the `go` on `PATH`, and need the runtime module
paths, which an installed Encore finds beside its binary and a checkout cannot.
Put them in a **`.env.local` at the repo root** — gitignored, since the paths
are yours:

```sh
ENCORE_RUNTIMES_PATH=/path/to/encore/runtimes
ENCORE_SDK_PATH=/path/to/encore/sdk
```

`encore_lib::devenv` reads it, so the paths resolve for the CLI, the daemon and
the tests alike. An environment variable that is already set wins; an **empty**
string counts as unset. `ENCORE_SDK_PATH` accepts the SDK root or the `go`
module inside it.

Binaries built under this checkout discover its `runtimes/` and `sdk/go/`
directories automatically. Python selects the matching ABI from `runtimes/python/`;
build it with `cargo xtask build-py-runtime` (add `--python-runtime cp314t` or
`cp315t` for free-threaded Python 3.14 or 3.15). A binary copied outside the checkout, or built into
an external `CARGO_TARGET_DIR`, still needs `ENCORE_RUNTIMES_PATH`. Explicit
runtime path overrides take precedence over discovery.

Without it the API Framework build tests skip, and they are the only thing that
proves the generated code compiles:

```sh
cargo test -p encore-cli --bin encore encore_go
```

Encore.ts apps need no equivalent — `@encore.dev/sdk` resolves out of the app's
own `node_modules` (see below).

### encoding/json/v2

The Go runtime encodes and decodes all JSON — API payloads, Pub/Sub messages,
config values and Request Context fields — with the standard library's
`encoding/json/v2` and its default options, which the parser's schemas describe.
Go 1.27 turns its `jsonv2` experiment on by default, so nothing needs setting. Use
v2 for new code too: v1 matches names case-insensitively, which a schema (and
payload redaction) cannot follow.

## The TypeScript SDK package

`@encore.dev/sdk`, at `sdk/ts/infra`, is the Infra SDK: resources (postgres,
pubsub, objects, cache, cron, secrets, metrics, workflow), app/request metadata,
service discovery, the logging library (`log`), and the native runtime binding.
It ships `encore-runtime.node`.

The native module (napi crate at `sdk/ts`, over `encore_sdk_core`) and the
package dist are built in one step:

```sh
cargo xtask build-ts-runtime     # add --release for a release-profile dylib
```

This compiles the cdylib, and its gateway variant, `encore-runtime-gateway.node`
(`encore-sdk-ts` built with its `gateway` feature): a gateway program, which
Encore tells where to serve its gateway in `ENCORE_GATEWAY_LISTEN`, loads it
instead (from `ENCORE_GATEWAY_RUNTIME_LIB`, else beside `ENCORE_RUNTIME_LIB`'s
runtime, else found as the runtime is). `--no-gateway` skips it. There is none
for Windows. It regenerates the napi wrappers when the crate changed, from the
gateway variant's type definitions where it was built, so `napi.d.cts`
declares the gateway functions too, and builds `sdk/ts/infra/dist` (napi
wrappers copied in, then `encore-runtime.node` and
`encore-runtime-gateway.node` placed inside). Both are staged in `runtimes/js/`
too, for the development CLI.

The package's loader (`napi.cjs`, rendered from the template in
`xtask/src/typedefs.rs`) takes the runtime from `ENCORE_RUNTIME_LIB`, which
Encore sets for the processes it starts, else walks up from itself to a
`dist/` holding it, else takes the Encore installation's, for a process Encore
did not start (a test runner's): `$ENCORE_RUNTIMES_PATH/js/`, else
`runtimes/js/` beside the `bin/` of `ENCORE_BIN` or the `encore` on `PATH`,
past its symlinks. An installation's runtime of another version than the
package's is refused, naming both.

Do **not** use a plain `npm run build` in the package: it is just `tsc -b`
and produces a dist without `internal/runtime/napi/`, which breaks every
consumer. Always rebuild through xtask.

(`cargo xtask build-py-runtime` and `build-go-runtime` are the analogous
builds for `sdk/py` and `sdk/go`.)

### Installing the package into an app

Development apps consume the package as a `file:` dependency:

```json
"dependencies": {
  "@encore.dev/sdk": "file:../../../sdk/ts/infra"
}
```

**Staleness gotcha:** bun materializes `file:` deps as per-file symlink farms —
file *contents* stay live, but the *set* of files is frozen at install time.
Any dist rebuild changes the file set (hashed bundle names), so after
`cargo xtask build-ts-runtime` you must reinstall in consuming apps:

```sh
rm -rf node_modules bun.lock && bun install
```

### Formatting and linting

Use Node.js 24 LTS for SDK development and install dependencies with `npm ci`.
The SDK runtime's supported Node versions are unchanged.

- `npm run format` formats package sources with Prettier.
- `npm run format:check` checks formatting without writing files.
- `npm run lint` checks TypeScript sources and tests with ESLint.
- `npm run lint:fix` applies ESLint's automatic fixes.

These package-local tools follow a practical subset of the
[Google TypeScript style guide](https://google.github.io/styleguide/tsguide.html):
single quotes, two-space indentation, semicolons, trailing commas, named exports,
and no redundant `public` modifiers. Prettier controls formatting; ESLint checks
code conventions. Native generated bindings, build output, and dependencies are
excluded. The existing default logger export and public/native `any` types are
preserved for compatibility. Type-aware lint rules are not enabled, so lint and
format checks can run without building the native runtime. Run the usual build
and type checks when changing behavior or types.

### The API Framework package

`@encore.dev/framework`, at `sdk/ts-api/api`, builds on the SDK package:

```sh
cargo xtask build-ts-runtime      # @encore.dev/sdk and its native runtime
cargo xtask build-ts-api-runtime  # @encore.dev/framework's native module and dist/
bun test                          # in sdk/ts-api/api
cargo test -p encore-api-ts       # the decoder
```

The native module is resolved by walking up from the package directory for
`encore-api.node` or `dist/encore-api.node`, or overridden with
`ENCORE_API_RUNTIME_LIB`.

## Building npm release packages

```sh
cargo xtask pack-npm --version v2.0.0-alpha.1
```

This builds `@encore.dev/sdk` and `@encore.dev/framework` in a temporary staging
directory and sets their release version (`@encore.dev/framework`'s peer dependency
on the SDK becomes that same version). It installs the tarballs into a temporary consumer and checks
its exports and native runtime loading before writing the verified archive to
`dist/npm`. It does not publish to npm or modify SDK manifests and
lockfiles. Staging uses tracked SDK files, including their current local edits;
add new SDK source files to Git before packaging them.

The tarballs are platform-independent: the CLI supplies `encore-runtime.node`
and `encore-api.node`.
Verification builds and loads the host runtime with `ENCORE_RUNTIME_LIB`.
Use `--release` for a release-profile verification runtime and `--output` to
select another archive directory. Node.js 20 or later and npm are required.

## Preparing Rust SDK crates for crates.io

The Rust SDK and its internal dependencies use both `path` and `version` in
their manifests. Cargo uses the checkout locally and the registry version in
published packages. When bumping a crate, update the version requirements of
its dependents too. `encore-dev` pins `encore-macros` exactly because generated code
and the SDK's internal API must stay compatible.

The SDK package is named `encore-dev`; its library name remains `encore`, so
applications use `encore::…` without a dependency alias.

The current publication order is:

1. `encore-os`, `encore-runtimecfg`, `encore-appconfig`, `encore-macros`,
   `encore-redis-commands`, `encore-pubsub-filter`
2. `encore-miniredis`, `encore-sqlproxy`, `encore-telemetry`, `encore-nsq`
3. `encore-reqauth`, `encore-call-signing`, `encore-pubsub-push`,
   `encore-runtime-proxy`
4. `encore-gateway`, the Gateway Core
5. `encore-sdk-core`, then `encore-sdk-core-gateway`, its gateway variant
6. `encore-dev`, whose `gateway` feature depends on the Gateway Core and the
   gateway variant

Check registry name ownership and available versions before the first release.
For each crate, run `cargo publish --dry-run -p <crate>` before publishing it
with `cargo publish -p <crate>`. Dependencies must be available in the registry
before verifying and publishing their dependents. A successful workspace build
does not establish that the published package builds independently.

The PostgreSQL fork lives in `crates/encore-postgres` as part of this workspace.
Its four registry packages must be
published before the SDK crates above:

1. `encore-postgres-protocol` 0.6.8
2. `encore-tokio-postgres` 0.7.13
3. `encore-postgres-native-tls` 0.5.1
4. `encore-postgres-rustls` 0.1.0

The root workspace dependencies alias those packages under the existing Rust
names, with local paths and registry versions. Keep the local paths after
publishing: Cargo uses them in this checkout and the registry versions for
published packages. No sibling checkout or separate fork workflow is needed.
Do not restore the old PostgreSQL `[patch.crates-io]` entries: the fork driver
intentionally shares upstream `postgres-types` with `pgvector`, while its own
wire protocol implementation uses `encore-postgres-protocol`.

Verify the fork archives and a standalone SDK consumer outside this workspace,
including PostgreSQL and the SDK's `protobuf` and `gateway` features. Do not use `--no-verify`
when publishing. Package name ownership and registry availability still need
to be confirmed before the first release.

### Adding workspace dependencies to published crates

The `Rust SDK publishing` job in `.github/workflows/ci.yml` runs on every pull
request, and on pushes to `main`. It checks the release plan,
tests the release validation logic, verifies package archives with Cargo, and
compiles a standalone SDK consumer. It does not publish anything or require a
crates.io token.

When adding a workspace dependency to a published crate such as `encore-sdk-core`:

1. Give the dependency a registry version as well as its local path, and ensure
   its manifest permits publishing to crates.io.
2. Add the dependency to `PACKAGES` in `xtask/src/rust_release.rs` before its
   consumers, unless it is already listed there.
3. Include its transitive local dependencies in the same way. The plan checks
   optional, build, and target-specific dependencies too, even when they are not
   enabled on the CI runner. Dev dependencies are excluded from the ordering check.
4. Run the release checks below before opening the PR.

For example, adding an unlisted workspace crate to `encore-sdk-core` causes
`rust-release plan` to fail with a message that the dependency must appear earlier
in the release plan. A successful workspace build alone is not enough.

The `PACKAGES` list is the source of truth for publication order. CI validates it
but does not update it automatically. Configure `Rust SDK publishing` as a required
status check in repository rules to prevent merging failures. These checks do not
detect version conflicts with crates already published to crates.io.

### Coordinated Rust release workflow

`encoredev/releaser/.github/workflows/build-rust-sdk.yml` builds and validates
Rust release artifacts by checking out this repository and running its Cargo
xtask. It accepts an exact
`source_sha`, the Encore release `version`, and a `source_token` with read access
to this repository. It has no publishing credentials or upload step. All 19
crates, including the PostgreSQL forks, receive the release version without its
leading `v`. The xtask versions packages and pins internal dependencies in a
temporary checkout of HEAD, preserving the original manifests and lockfile.
Path-only dev dependencies remain path-only so Cargo can omit them from archives.

Validation checks generated protobuf sources, verifies all 19 package archives
with Cargo, and compiles a separate SDK consumer using only extracted archives
and registry dependencies. That consumer enables `protobuf` and `gateway`, checks pgvector
trait compatibility and the fork's TLS adapter, and disables `protoc`.

The `rust-sdk-packages` artifact contains `rust-sdk.tar.gz` and its SHA-256
sidecar. The bundle contains the verified `.crate` files and `manifest.json`
(schema version 1): source commit, dependency-ordered package list, archive
checksums, and crates.io upload metadata derived from normalized Cargo manifests.

The releaser's `release-v2.yml` preserves the bundle on the GitHub release and
restores those original assets on retries. Its `deploy-rust` job
publishes the exact archived bytes via the Cargo registry API. Cargo's publish
command cannot upload a prebuilt archive. Configure `CARGO_REGISTRY_TOKEN` in
the releaser's `stable` environment, with rights to all 19 names; the packaging
workflow never receives it. The selected source commit must include the Rust
release xtask and bundle format. Both Rust workflows live in releaser; their
local reusable-workflow reference keeps them on the same workflow revision.

The publisher preflights versions, uploads in dependency order, and waits for
registry availability between uploads. An existing version is skipped only if
its registry checksum matches. Yanked versions, mismatched archives, and registry
errors stop publication. Partial uploads are not rolled back. Retrying a release
uses its preserved artifacts; rebuilding from a different commit can change
archive bytes even without source edits, so use a new Encore release version for changed archives.

To inspect the release plan or run validation locally:

```sh
cargo xtask rust-release plan
cargo test --locked -p xtask rust_release::tests
cargo xtask rust-release validate --version v2.0.0-alpha.9
```

Validation packages committed sources at HEAD; uncommitted changes are excluded.
It requires Cargo, Git, tar, and the native build dependencies used by the SDK. Publishing credentials are not required. The
workflow supplies protoc 36.0 for checking generated sources before verification.
The xtask copies the bundle, checksum, and release plan to `target/rust-release/`;
intermediate files are removed with the temporary checkout.

Protobuf schemas stay in the shared root `proto/` directory. `encore-runtimecfg`
and `encore-sdk-core` ship generated Rust sources in `src/generated/`, and
`encore-telemetry` in `src/otlp/generated/`, included directly by their libraries. Their consumers do not
need the schemas, `protoc`, or the prost/tonic build tools.

After changing schemas, regenerate with prost and tonic (requires `protoc`;
CI uses version 36.0):

```sh
cargo xtask generate-sdk-protos
cargo xtask generate-sdk-protos --check
```

Commit the generated Rust changes alongside the schema changes. CI runs the
check command to detect stale or obsolete generated files. Do not edit generated
sources by hand. Generation preserves the runtime configuration's map types,
the parser metadata's deterministic maps, and the daemon client's references
to the shared runtime types. The daemon client is always generated, but only
compiled with the core's `test-orchestration` feature.

The Rust SDK disables the core's `ffi` default feature while keeping
`test-orchestration`. Core FFI builds generate their header in `OUT_DIR`;
repository builds also stage it in `include/` for `cargo xtask`.

## Running the test suites

Rust (per crate; the workspace is large, so target what you touched):

```sh
cargo test -p encore-parser -p encore-tstypes -p encore-sdk-core \
           -p encore-sdk-ts -p encore-cli -p encore-tail-sampler
```

Snapshot tests use `insta`; review moved snapshots with `cargo insta accept`
(from the relevant crate) after verifying the diff is intended.

TypeScript (needs a current `cargo xtask build-ts-runtime` first):

```sh
cd sdk/ts/infra && bun test
```

Smoke tests (`tests/smoke`) run a built `encore`, as a developer runs it,
against copies of the fixture apps below, and compare what it prints. Each
test has a daemon of its own, with an `ENCORE_HOME` of its own under
`/tmp/encore-smoke` (the temp directory's `encore-smoke` on Windows), so
yours is never used or restarted. `ENCORE_SMOKE_BIN`
names the `encore` to test (a distribution's `bin/encore`, or
`target/debug/encore`); without it, they are skipped. Set
`ENCORE_POSTGRES_ROOT` to a Postgres (`encore component path postgres
--install` prints one): without it, each test downloads its own, and says so
in the output the test compares. The `target/debug/encore` needs current
runtimes (`cargo xtask
build-ts-runtime`, `build-ts-api-runtime`, `build-go-runtime` and
`build-py-runtime`, the last also with `--python-runtime cp314t` (or `cp315t`) if
uv picks a free-threaded Python):

```sh
ENCORE_SMOKE_BIN=target/debug/encore cargo test -p encore-smoke-tests
ENCORE_SMOKE_BIN=target/debug/encore cargo test -p encore-smoke-tests --test conformance basics::py
```

Each file under `tests/smoke/tests` is one kind of test:

- `conformance.rs` — one app per language for each spec under
  `tests/conformance` (`basics`: a database, a bucket, pub/sub, a cache, a
  secret and a service call; `gateway`: gateway Middleware; `storage`: the
  object storage, Postgres and Redis APIs; `pubsub`: attributes, retries,
  ordered delivery and publishing from a subscription; `config`: a config's
  files layered for the environment, a shared config and a secret field;
  `layout`: code the services share, outside their directories, in a
  directory whose name has a space, run from a path with a space and a
  letter beyond ASCII), each held to the spec's one `check.expected`, so that
  the SDKs behave the same. `tests/conformance/cron` has no `check.txt`: see
  `cron.rs`.
- `check.rs` — `encore check` on the fixtures built on each framework, against
  each fixture's `check.expected`.
- `meta.rs` — what the parser makes of each fixture, against its
  `meta.expected`: the metadata a deploy is made from.
- `run.rs` — `encore run`: an edit reaches the running app in every language,
  as do an edit to a config's file and one to code the services share, and
  `encore run -d` keeps rebuilding after the command returns. Interrupting
  a JSON stream leaves the app open until `encore run stop`. A service
  answers in-flight requests before stopping for a reload or shutdown.
- `exec.rs` — `encore exec`: a command run against the app's local infrastructure.
- `cron.rs` — `encore cron trigger` runs each language's `cron` app's jobs
  under `encore run`, as the platform runs them when they are due.
- `test.rs` — `encore test` with each language's test runner.
- `broken.rs` — the diagnostic `encore check` gives for a broken app.
- `postgres.rs` — the `encore postgres` commands on an app's databases.

An expected output is what the tests hold the CLI to, so a change to one is a
change in behaviour: review its diff as you would the code. To write them
from what the tests get, set `UPDATE_EXPECT=1` ([expect-test]'s, which also
rewrites the `expect![[...]]` literals in the tests; for a conformance spec,
update one language and run the others against it).

[expect-test]: https://docs.rs/expect-test

CI runs them on each build of `main` (`latest-v2.yml`), against the
distributions for Linux x64 and arm64, Apple Silicon macOS and Windows x64,
along with
`tests/containers/run.sh` on Linux x64.

## Fixture apps

End-to-end fixtures live under `tests/`:

- `tests/ts/express-hello-world` — Express app with a database and a bucket,
  using Encore's Node HTTP instrumentation; `encore check < check.txt`, needs Postgres.
- `tests/multi/multi-service-example` — multi-language, multi-service app;
  `GET /greetings` on the TypeScript service traces one request across all four
  languages; `encore check < check.txt`, needs Postgres.
- `tests/rs/axum-hello-world` — axum app with a database and a bucket,
  using `encore::telemetry::http::start_span`; `encore check < check.txt`, needs Postgres.
- `tests/py/fastapi-hello-world` — FastAPI app with a database and buckets,
  served with `encore.run`; `encore check < check.txt`, needs Postgres.
- `tests/py/django-hello-world` — Django app with the ORM and a bucket,
  using Encore's WSGI middleware; `encore check < check.txt`, needs Postgres.
- `tests/go/hello-world` — `net/http` mux with a database and a bucket,
  using `tracing.Middleware`; `encore check < check.txt`, needs Postgres.
- `tests/containers` — the container runtime end to end: three services built
  into two images (two sharing one, assembled without a daemon, and a Go
  service on the defaults, built with buildx onto the distroless base), started
  from one generated infra config with calls between containers signed, and a
  Postgres one of them queries through its container's infra proxy. It checks
  public routing, calls both ways and within a container, that forged calls get
  a generic 401 and the gateway logs why, what a service's slice of the runtime
  config holds, that only the gateway holds the signing key and only the infra
  proxy the database password, and that a service's user cannot read either.
  Then it restarts the containers with the infra config's `tracing` and `logs`
  sending telemetry to an OpenTelemetry Collector that writes what it receives
  to a file, and checks the log collector's output and records, the gateway's
  edge and service-to-service spans, head sampling, and that a container stopped right after
  a request still sends its spans and logs. Needs podman or docker, Go, jq,
  protoc, the [image binaries](#image-binaries), and the
  `otel/opentelemetry-collector-contrib` image (`OTELCOL_IMAGE` overrides it):

  ```sh
  ENCORE=target/debug/encore tests/containers/run.sh
  ```

  It builds through the daemon, which `$ENCORE` restarts if it is a stale one
  (unless it is running an app). It runs the containers with the engine the
  CLI loads images into, `docker` if it is on `PATH`, else `podman`; `ENGINE`
  overrides it, and must name that same engine.

After rebuilding the TS runtime: `pkill -f "encore daemon"`, reinstall the
fixture's `node_modules`, and re-run. A rebuilt CLI restarts the daemon itself.

## Caveats worth knowing

- Two checkouts sharing one `CARGO_TARGET_DIR` serve each other stale
  artifacts — keep target dirs per checkout.
- Generated files the daemon writes into an app live under `encore_gen/`
  (gitignored, ignored by the parser's file watcher). Safe to delete; they are
  regenerated on the next run.
- rustls's crypto provider is `aws-lc-rs`, named explicitly: every client our
  crates build names it, and every binary (and `encore_sdk_core`'s
  `Runtime::new`) installs it as the process-wide default for dependencies
  that build TLS configurations without naming one. It has the post-quantum
  key exchange `ring` lacks, the hybrid X25519MLKEM768, and each `rustls`
  dependency of ours turns `prefer-post-quantum` on, which has a handshake
  offer it first. pingora's rustls still compiles `ring`'s provider in, and
  with both compiled in, rustls cannot infer one and panics: hence the
  install. reqwest's own TLS configuration verifies with the operating
  system's verifier, and on Linux a client of it does not build at all where
  the system has no CA certificates. So every reqwest client of ours is
  handed one we build (`tls_backend_preconfigured`), those that only reach
  this machine too, with the roots it had before reqwest 0.13. The Google
  Cloud crates build clients of their own with reqwest's, which we cannot
  hand one: anything that fetches Google credentials needs the system's CA
  certificates on Linux, and fails without them. `aws-lc-sys` builds with
  the target's C compiler alone: no CMake, and on Windows no NASM, its
  assembly being prebuilt.
- Proto definitions live in `proto/`; Rust crates build them via prost in
  their `build.rs`, except the three publishable SDK crates described above.
  Run `cargo xtask generate-sdk-protos` after schema changes to refresh their
  committed Rust sources before building.

### PostgreSQL fork

The PostgreSQL fork lives in `crates/encore-postgres` and belongs to the root
Cargo workspace. No sibling `rust-postgres` checkout is required. Consumers
use the workspace dependency aliases for the local Encore packages.

The default workspace members retain the normal build/test scope. The imported
PostgreSQL development packages and database tests are selected explicitly with
`-p`; see [the fork's development notes](crates/encore-postgres/ENCORE.md).

## Python SDK development

The public Python package is [encore-dev](https://pypi.org/project/encore-dev/).
See the [package README](sdk/py/infra/README.md) for installation and usage.
The instructions below are for contributors working in this repository.

The Rust extension lives in `sdk/py/src/`, with Maturin packaging in
`sdk/py/pyproject.toml`. The public Python package lives in `sdk/py/infra/`.

### Packaging

`encore-dev` contains the Python SDK and is built with uv:

```sh
uv build sdk/py/infra
```

For release packaging, stage the SDK and stamp its version without changing the
checked-in manifest:

```sh
cargo xtask pack-python --version v2.0.0-alpha.1
```

This writes `encore_dev-2.0.0a1-py3-none-any.whl`, the source distribution, and
SHA-256 sidecars to `dist/python/` (override with `--output`). Alpha and beta
versions become `aN` and `bN`; nightly and development versions become `.devN`.
The command requires uv and the native build prerequisites (including Protoc).
It builds the native runtime to generate fresh type stubs, but packages only the
pure Python SDK and does not publish to PyPI.

The Rust extension lives in `sdk/py/` and is packaged separately by Maturin.
Its `encore-runtime` wheel is an internal artifact for the CLI, not a dependency
of the public SDK:

```sh
# With Maturin installed:
cargo xtask build-py-runtime --release --wheel
# Optionally select the wheel's target (requires a suitable toolchain):
cargo xtask build-py-runtime --release --wheel --target aarch64-apple-darwin
```

SDK distributions are written to `sdk/py/infra/dist/`; native wheels go to
`sdk/py/dist/`.

### Building locally

From the repository root:

```sh
cargo xtask build-py-runtime
```

This stages `_encore_runtime` inside `sdk/py/infra/encore/` for the SDK's local loader,
and in `runtimes/python/` for the development CLI, with its gateway variant,
`_encore_runtime_gateway` (`encore-sdk-py` built with its `gateway` feature): a
gateway program, which Encore tells where to serve its gateway in
`ENCORE_GATEWAY_LISTEN`, loads it instead. `--no-gateway` skips it. There is none
for Windows. It also regenerates
`sdk/py/infra/encore/internal/_native.pyi` from the gateway variant, which has the
plain runtime's functions and its gateway functions, so `--no-gateway` leaves the
stub as it is. Edit native signatures in Rust, then rerun this command to update
the stub; CI fails a pull request whose stub is not what it generates. An editable install of the SDK
can then load the native extension without setting `PYTHONPATH`:

```sh
uv run --project sdk/py/infra pytest sdk/py/infra/tests
```

The Redis tests run against `encore-miniredis-server`, which the suite builds with
cargo and starts. Set `ENCORE_PYTHON_REDIS_TEST_HOST` (`host:port`) to use another
Redis server instead.

The CLI sets `ENCORE_PYTHON_RUNTIME_DIR` for runs, tests, and exec commands.
The SDK selects the native library using the running interpreter's build ABI:
standard CPython uses the root `abi3` library; free-threaded Python 3.14 and
3.15 use `cp314t/_encore_runtime.so` and `cp315t/_encore_runtime.so` (`.pyd` on
Windows). Free-threaded 3.13 has no runtime. This selection is unchanged if
a free-threaded interpreter temporarily enables its GIL. Unsupported ABIs fail
with a missing-runtime error instead of falling back to an incompatible library.

Build the local free-threaded variant separately:

```sh
cargo xtask build-py-runtime --python-runtime cp314t
cargo xtask build-py-runtime --python-runtime cp315t
```

The default builds `abi3`. The variants can coexist. Native-only wheel builds
(`--wheel`) continue to use maturin's interpreter selection instead.

`ENCORE_PYTHON_RUNTIME_LIB` overrides directory selection with an explicit library.
An explicit library or directory is authoritative; failures do not fall back.
Without either variable, the loader searches beside itself and in parent
and `dist/` directories using the same ABI layout.

Configure the development CLI's `ENCORE_RUNTIMES_PATH` to point at this checkout's
`runtimes/` directory. Published SDK wheels exclude native libraries; standalone
use requires a runtime directory or explicit library from the CLI installation.

App builds install `encore-dev` and copy the runtime directory, preserving its ABI
variants for selection by the deployment interpreter. An explicit library override
is packaged separately and remains authoritative. Cross-platform runtime retrieval
is not yet supported.

### Linting and formatting

From the repository root, lint the SDK and its tests:

```sh
uv run --locked --project sdk/py/infra ruff check sdk/py/infra
```

Add `--fix` to apply safe fixes. The enabled rules check syntax/style errors,
undefined and unused names, common bug patterns, and Google-style docstrings
(`E4`, `E7`, `E9`, `F`, `B`, `D`).

From the repository root, format the SDK and its tests with Ruff:

```sh
uv run --project sdk/py/infra ruff format sdk/py/infra
```

To check formatting without changing files:

```sh
uv run --project sdk/py/infra ruff format --check sdk/py/infra
```

The generated `_native.pyi` is excluded from linting and formatting because it
is owned by the PyO3 stub generator. It is still checked by ty.

### Documentation style

Follow the [Google Python docstring guide](https://google.github.io/styleguide/pyguide.html#docstrings)
for modules, classes, functions, methods, and Python examples in documentation.
Start docstrings with a concise summary on the opening triple-double-quote line.
End the summary with punctuation, keep it within 80 characters, and separate any
further explanation with a blank line. Use imperative summaries for functions
("Return the current phase.") and noun phrases for classes and properties.

Use `Args:`, `Returns:`, `Yields:`, `Raises:`, and `Attributes:` as appropriate,
with four-space indentation for entries and continuation lines. Document behavior
callers need to know: units, defaults, side effects, resource ownership, and
relevant exceptions. Parameter names must match the signature, including `*args`
and `**kwargs`; type annotations usually make repeated type descriptions
unnecessary. Document public data attributes in the class's `Attributes:` section
and constructor arguments in `__init__`.

Simple APIs can use a one-line docstring when the summary and signature explain
their behavior completely. Omit `Returns:` for functions returning only `None`;
use `Yields:` for generators, describing each yielded item. For a decorated
context manager, describe the context manager returned to the caller. Put module
examples under `Typical usage example:`. Keep README prose and examples consistent
with these API contracts; Markdown guides retain their normal heading structure.

Ruff enforces the Google docstring convention through the existing lint command
and pre-commit hook. Test docstrings are optional; add them to explain unusual
setup or behavior rather than repeating test names. Existing test docstrings
still follow the same formatting rules. Review documentation for accuracy as
well as formatting: Ruff cannot verify behavioral contracts.

### Type checking

From the repository root, check the SDK, native stubs, and tests with ty:

```sh
uv run --project sdk/py/infra ty check --project sdk/py/infra
```

The checker uses the minimum Python version from `requires-python` and resolves
dependencies from the SDK's virtual environment.

### Pre-commit hooks

From the repository root, install the prek hooks once per checkout:

```sh
uv run --locked --project sdk/py/infra prek install
```

The hooks apply safe Ruff lint fixes, format the SDK, and check it with ty when
relevant SDK files change. If a hook changes files, stage those changes and commit
again. All hooks use the same locked tools as CI. To run them manually:

```sh
uv run --locked --project sdk/py/infra prek run --all-files
```

### Testing Postgres

Build the native runtime from the repository root:

```sh
cargo xtask build-py-runtime
```

Then run the Postgres tests from `sdk/py/infra`:

```sh
uv sync --locked
uv run pytest tests/test_postgres_transaction.py tests/test_postgres_runner.py -v
```

The integration runner starts one disposable `postgres:17` Docker container and
removes it after the suite. To use an existing test server, set
`ENCORE_PYTHON_POSTGRES_TEST_HOST=localhost:5432`. The server must provide a
`postgres` database and user with password `encore-test` and schema creation
privileges. Use a dedicated test server.

`tests/test_postgres_runner.py` launches `tests/postgres_integration_suite.py`
in a separate process to isolate the native runtime configuration. The suite is
collected explicitly by the runner and excluded from normal pytest discovery
by its filename.
Each test and Hypothesis example gets a fresh schema. The suite includes
parameter round trips, generated transaction and cursor operation sequences,
and synchronized cancellation regressions. Hypothesis uses deterministic generation and reports minimized failing examples.
Sequences are repeatable for unchanged tests and the same Hypothesis version.
Resource cleanup and bounded polling live in `tests/postgres_test_support.py`.
These integration tests are run locally and are not executed by CI.
