# `encore build` — disk, OCI, and Docker outputs

Design for `encore build` across per-service disk folders (`dist`) and
container images (OCI layouts and Docker images).

Domain vocabulary is in [CONTEXT.md](./CONTEXT.md); the load-bearing decisions
are recorded as ADRs under [docs/adr](./docs/adr).

## Goals

- Package a service into a runnable container image with one command.
- Precise, cache-friendly **layers** (base → dependencies → embedded → compiled).
- **Two image builders** (`buildx` by default for native Linux compilation;
  daemonless OCI assembly via `--native` and for multi-service images — ADR 0004).
- Configurable **base image** and **image grouping** (several services → one
  image).

## Two phases: build strategy, then packaging

A build has two phases (ADR 0001):

1. **Build strategy** (per service, keyed on language) compiles source into a
   **release layout** — a self-contained, ready-to-run set of artifacts.
   Dependencies are **always installed at build time**, whatever the output
   (ADR 0002). The strategy emits an **ordered, layered** layout, not a flat
   folder.
2. **Packaging** delivers that layout in the chosen **output**, selected by
   subcommand.

## CLI surface

```
encore build dist    [--services <svcset>] [--output <dir>] [--concurrency N] [--platform <os/arch>] [--metadata-out <dir>] [--include <list>] [--build-env <file>]
encore build oci     [--services <svcset>] [--output <dir>] [--tag <template>] [--build-config <path> | --group-by-base-image] [--platform ...] [--metadata-out <dir>] [--include <list>] [--build-env <file>]
encore build docker  [--services <svcset>] --tag <template> [--push] [--build-config <path> | --group-by-base-image] [--platform ...] [--metadata-out <dir>] [--include <list>] [--build-env <file>]
```

- **`dist`** — today's behavior: per-service folders under `<output>/release/<service>/`
  (`--output` defaults to `<app_root>/dist`). No image concept.
- **`oci`** — writes each image as an OCI layout under `<output>/{name}/`
  (daemonless; `--output` defaults to `<dist>/images`). Optional `--tag` sets the
  layout's `ref.name`.
- **`docker`** — assembles the image and, by default, **`docker load`s** it into
  the local daemon; with **`--push`**, pushes to the registry named by `--tag`.
  `--tag` is **required**.

Flags are scoped per subcommand and validated strictly.
`--platform` defaults to `linux/<host-arch>`; single-arch only (ADR 0004).

`--metadata-out <dir>` writes what a deployer needs from the build, once the
whole build has succeeded (ADR 0005): the app metadata it was built from
(`meta`), its source information (`repo_info`), what it built (`build_info`,
including the graph of the images' layers), and each database's migrations
(`migrations/<database>/`), and the values of its configs for every
environment type and `@<name>` a deployer may deploy to (`config_values`;
wrong values are a warning, and the target carries the errors), with where
each comes from: the files it is layered from and which set each field
(`ConfigTarget.sources`, what a file writes into a secret field redacted), for
a deployer's dashboard to show without the source. The layer graph covers only the images the
daemonless builder assembled: `--native`, or an image of several services.

`--include <list>` names the optional integrations compiled into the
services' runtimes: `all`, `none`, or `category:name` — `cloud:aws`,
`cloud:gcp`. Without it the app's `build.include` setting applies, which
defaults to `all`. A Rust service gets each as a feature of its `encore-dev`
dependency (`aws`, `gcp`), named through the name it depends on the crate
by; the other languages'
runtimes ship with every integration, so it does not change their builds. A
deployed app that needs an integration its build left out logs an error and
treats those resources as unconfigured.

`--build-env <file>` gives the build commands of the services and static
frontends a deployer's environment variables, over the `.env` files' (ADR
0010; below).

### Tagging

`--tag` is a **template**; `{name}` expands to the image name. When an
invocation produces multiple images, the expanded tags must be distinct (else a
hard error asking for `{name}`). Applies to both `docker` sinks and `oci`'s
`ref.name`.

## Configuration

**Per-service docker options** live under a top-level `docker` key in
`encore.service.json` (a sibling of `build`/`run`/`test`, not nested in the
`build` strategy union — ADR 0001, ADR 0003):

```json
{
  "name": "users", "lang": "go",
  "build":  { "type": "go", "package": "." },
  "docker": { "base_image": "gcr.io/distroless/cc-debian13:nonroot" }
}
```

`base_image` is optional; when omitted it defaults per language (below).

**Build hooks** (ADR 0011) are a service's or static frontend's
`build.before` and `build.after`: a shell command line, or `{ "command": ...,
"env": { ... } }`. They run in the unit's root around its strategy,
`build.before` after its packages are installed, with the environment its
build commands get plus, for a service, `ENCORE_SERVICE` and
`ENCORE_OUTPUT_DIR` (its staged release). The buildx backend runs a
`build.before` on the host before the container build; a service with a
`build.after` is built by the daemonless backend. The Rust services one
`cargo build` builds (below) each run their `build.before` before it.

```json
"build": { "before": "bun install --frozen-lockfile && bun run build" }
```

**Image groups** — the service→image mapping — live in a dedicated, committed
**`encore.build.toml`**, kept out of both `encore.app.json` (app identity) and
`.encore/settings.toml` (machine-local settings). It is used if present;
`--build-config` names another file, which must exist:

```toml
[image.api]
services = ["users", "billing"]
```

The table key is the **image name**; `services` lists members. A service in no
group is its **own singleton image**. A service belongs to **at most one group**
(partition), and image names must be **unique** across the app. Selecting one of
a group's services builds the whole image.

**`--group-by-base-image`** ignores the file, for a deployer that groups services
itself: the selected services that share a base image share an image, named
after the base (`runtime-node24-python3.14` for
`encoredotdev/runtime:node24-python3.14`).

An image runs the infra proxy when it runs a service of an app that declares any
SQL database, wherever the parser finds it: a service's own uses miss a database
declared in a shared module.

## Build pipeline

```
service source ──(build strategy)──▶ layered release layout ──(packager)──▶ output
```

The strategy produces ordered layers; the packager maps them:

- **`dist`**: concatenate the layers into `release/<service>/`.
- **`oci`/`docker`**: one OCI layer per release layer, on top of the base.

### Layers, per language

| language | dependencies layer | compiled/app layer | notes |
|---|---|---|---|
| Go / Rust | — | the static binary | `//go:embed` assets live inside the binary |
| TypeScript | assembled `node_modules` | the bundle | plus an embedded-assets layer if any |
| Python | installed deps (venv / `--target`) | source tree | deps installed at build (ADR 0002) |

Layer order puts rarely-changing content (deps) below frequently-changing
content (compiled) for cache reuse.

### The Rust services of a workspace

The Rust services a build stages on the host (`dist`, `--native`, and every
image of several services) that are members of one cargo workspace are built
by one `cargo build --release -p <package>...` in its root
(`cargo_workspace.rs`), rather than a `cargo build` each. Their builds share
the workspace's target directory, whose lock made them run one after another,
and each compiled again every dependency its package's dependencies give other
features. A deployed build starts from no target directory, so it compiled the
SDK and everything under it once per such service: three services whose
dependencies each gave it other features took 977 s on 4 CPUs, one build of
them 412 s.

One build unifies features over the packages it selects, so each binary has
the features any of them give a dependency, as `cargo build --workspace` does.
A service whose binary must have only its own gets a build of its own when
its package is left out of the workspace (`exclude`, or a `[workspace]` of
its own) or it has a `build.cmd`. So do services whose build environments
(their `.env` and `--build-env` values) differ from the others', services
whose packages have a binary of the same name, which one target directory
holds one of, a service whose directory is not its package's, and a service
with a `.cargo/config.toml` or `rust-toolchain.toml` of its own (in its
directory or between it and the workspace's root), which cargo and rustup
read from the directory they run in up, so a build in the workspace's root
does not.

The SDK's integration features are named through each member's name for the
SDK, all on the one command line: cargo accepts `encore-dev/aws` across
several packages when any of them depends on a crate by that name. Each
member's `build.before` runs before the build, in its staging directory, and
one whose hook fails is left out of it. The first member to stage runs the
build, under one permit of the concurrency limit; the others wait for it
holding none. Cargo's output is the first member's, each member's own
diagnostics its own (from `--message-format=json`). The build stops at the
first error, so a member that does not compile fails them all: its reason
says it does not compile, the others' that the build they share failed.

### Python source

A Python release ships its service's source, so what it holds is decided by
file, not by compiler: what a checkout of the app's repository would have.
That is the files the app's `.gitignore` and `.encoreignore` leave, read as
the parser reads them, so a build on a developer's machine ships what a build
from git does. An `.encoreignore` entry such as `!models/local.bin` puts a
file back. Whatever those files say, a release never holds the developer's own
values (`secrets.user.toml`, `<name>.user.config.<ext>`, `.env.local`) or the
test secrets (`secrets.test.toml`, `secrets.test.user.toml`): a deployed service reads its secrets and
configs from its runtime config, and its `.env` values come from the metadata.
It always holds the service's `encore_gen`, which ignores itself but holds the
clients the service imports. Both backends copy it with one function
(`copy_python_release`); the buildx backend hands the copy to the build as a
named context rather than sending the service directory.

### TypeScript dependencies

Before building its TypeScript services, a build installs their packages in
the checkout, as a CI host does on every build (ADR 0002): with the package
manager `package.json` names in `packageManager`, else the lockfile's, else
npm, installing from the lockfile when there is one. The service's package is
the nearest within the app. A workspace member is installed from the
workspace's root, filtered to the members being built; that root may be above
the app only within the app's Git or jj repository, so a build never installs
for, or runs the scripts of, a project the app merely sits in. A package
manager finds a workspace above it by itself, so when one beyond that boundary
lists the install's directory, npm and pnpm are told to ignore it
(`--no-workspaces`, `--ignore-workspace`) and Bun and Yarn, which can't be,
are refused.
`build.install` in `encore.service.json` names another command, run in the
service's directory, or `[]` for none. A framework service's entry is written
into `node_modules` after the install. The planner (`daemon/js_install.rs`) is
also what installs a package again after `sdk_deps` rewrote its dependency on
the SDK, before a run, test or build: then without the lockfile, which no
longer matches, but filtered and kept inside the project all the same.

### The native modules in a TypeScript release

`@encore.dev/sdk` and `@encore.dev/framework` are published without the native
modules they load (the runtime, its gateway variant, the request decoder), and
look for them walking up from their loader, `dist/` first. So once any
strategy has built a TypeScript service for `dist`, the native backend copies
them into the `dist/` of every copy of those packages in the release, nested
and in pnpm's store too, but none behind a link, and nothing is written
through one: a package whose `dist/` is a link is skipped, and a file already
where a module goes is replaced. The language decides, not the
strategy: a package script or custom command can write its own `node_modules`
(a Next.js standalone server's holds the SDK's loader but not the runtime,
which a bundler cannot trace), and it would fail at startup without them. A
release that holds no copy of the SDK gets none. A service built for an
image gets none either: the image holds them (next section).

### The SDK runtimes in an image

An image holds each SDK runtime its services load once, under
`/encore/runtimes/{js,python}` in the layer with Encore's binaries, and each
process is pointed at them with the variable its loader reads first
(`ENCORE_RUNTIME_LIB`, `ENCORE_GATEWAY_RUNTIME_LIB`, `ENCORE_API_RUNTIME_LIB`,
`ENCORE_PYTHON_RUNTIME_DIR`). Its services' releases hold none. Processes
that load one file share its pages; with a copy in each service's release,
every service of an image would load its own. Services built with different
files at one path, as a service's `.env` naming its own runtime can make,
cannot share an image. The buildx backend, which builds only images of one
service, lays them out the same way, naming them in the image's environment.

### Python dependencies in the buildx backend

A service's `pyproject.toml` takes precedence over `requirements.txt`. The
container installs the project and its runtime dependencies with a pinned uv,
using `uv sync --locked` when `uv.lock` exists: a stale lock fails the build
instead of silently resolving different versions. Without a lock, uv resolves
from the project manifest during the build. Development dependencies are omitted
and packages are installed non-editably. A requirements-only service retains
`pip install -r requirements.txt`; a service with neither needs no install.

The environment is created inside the image using its base Python, with Python
downloads disabled. The host's `.venv` is excluded from the build context, and
the image puts the new environment's `bin` on `PATH` so entrypoints need no
startup-time install. uv is mounted only for the install step. These rules
apply to buildx; the `--native` backend has its own dependency installer.

### `.env` values in the buildx backend

A service's build commands run with what the app's `.env` files set for it
(parser ADR 0012), under the client's environment, which wins, but for a value
reading a secret (`${secret:<name>}`): a build is given no secrets, so it is
left out.

A deployer adds variables of its own with `--build-env <file>` (ADR 0010), a
TOML file of tables: `[all]` for every service and static frontend, and
`[<name>]` for a service's or static frontend's own (no component may be
named `all`). They go over the `.env` values, lowest first: the app root's
files, the service's own, the file's `[all]`, the file's table of its own;
the client's environment still wins over all of them. A static frontend's
build gets the file's values and, as before, nothing of the `.env` files. The
file is checked as the runtime config's env vars are (ADR 0008): only tables
of strings, named as an `.env` file names a variable. What is wrong with it is
said by line and column and which variable, never a value, nor the line the
TOML parser would quote; Encore's own names (`ENCORE_*`, `PORT`) are left out
and a table of no service or frontend is ignored, each with a warning. Its
values are plain text and may be secrets: from here on they are `.env` values
like any other, which is how they stay out of images, build args and caches.

The daemonless backend runs the build commands on the host in that
environment. The buildx backend's run in the container, in none of the
client's, so they are handed in: a script of
`export`s for the variables the files set (with the client's value where it
sets one too), passed as the BuildKit secret `encore-dotenv` and sourced at the
start of each step that runs a build tool (compile, dependency install). As
the client's environment wins over the files, so does the container's: a
variable the base image or the Dockerfile already sets (`PATH`, uv's project
environment) is left as it is, so the files cannot redirect the build. A
secret, unlike `ENV` or `--build-arg`, leaves the values out of the image, its
history and the build cache; `.env.local` is read too, and may hold a
developer's credentials. The cache does not see a secret, so those steps also
declare `ARG ENCORE_DOTENV_DIGEST`, the script's digest: a changed value runs
them again. It is an HMAC-SHA256 with a random key kept in the user's cache
directory, not a plain hash: an `ARG` is in the build cache and, in an image's
last stage, in its history, and a plain hash there would let whoever can pull
the image test guesses at the values. The same values on the same machine
digest alike, so its builds share the cache; another machine's builds, on a
builder they share, run those steps again. Without a user cache directory the
key is the process's own, never kept where another user could write it first. A name no shell can `export` is
left out, with a warning. A service the files set nothing for gets the steps
as they were.

Each buildx build writes its Dockerfile, Encore's build context and that
script to a randomly named directory of its own, readable by its owner only
and removed however the build ends: builds at once, of services of the same
name in one app or two, never share one.

### Platform

Builds install/compile **platform-specific** artifacts for `--platform` (default
`linux/<host-arch>`). Cross-building works for the clean cases (Go/Rust
cross-compile; `uv`/`npm` download platform wheels/prebuilt binaries). A native
dependency that only ships source and needs a target toolchain we don't have is a
**hard, precise error** — never a silently broken image.

The SDKs' native runtimes are the installation's, built for the host, so a
`--native` build for another platform takes the target's from the image
binaries' tree instead: `image-bin/<os>-<arch>/runtimes/`, staged by `cargo
xtask dist` for a Linux target and downloaded like the binaries by a release
CLI that lacks them. A Python service's dependencies are installed for the
target as well, with uv's `--python-platform` at manylinux 2.39 (the glibc the
runtimes themselves need) and the detected Python version. pip cannot select
wheels for older glibc tags that way, and `node_modules` is the host's install,
so a native package can still mismatch there: the build warns.

## Daemonless image assembly (`encore_docker_build` crate)

Image assembly is a dedicated crate behind an `ImageBuilder` seam (ADR 0004),
built on `oci-client` + `oci-spec` + `tar`/`flate2`. Steps:

1. Fetch the **base** manifest + config + layer descriptors (not contents).
2. Build the new layers into temp files (deterministic tar: zeroed mtimes,
   sorted entries, fixed uid/gid), gzip, digest.
3. Assemble the image config (env, **entrypoint**, diff-ids) and manifest.
4. Deliver to the sink:
   - **OCI layout on disk** / **`docker load`**: self-contained — the full base
     layers are materialized locally.
   - **Registry push**: **mount-or-copy only the missing base blobs** (`HEAD` the
     target; cross-repo mount within a registry, else stream-copy). Never assume
     the target registry auto-pulls the base.

Registry auth reuses `~/.docker/config.json` + credential helpers via
`docker_credential`.

When `ENCORE_REGISTRY_PROXY` names a pull-through registry proxy (a URL such as
`http://127.0.0.1:5000`), the base is fetched through it: the proxy serves an
upstream image under its own host, with the upstream registry as the first path
segment (`127.0.0.1:5000/index.docker.io/library/node:24-trixie-slim`). Encore
Cloud's builder sets it to its host's proxy, which caches bases across builds.
The build's metadata still names the original base.

## Go modules in Encore Cloud

A Go service is built as its module is, with no `-mod` flag: its author keeps
its `go.mod` complete. Encore Cloud's builder can't rely on that. It isn't a
release, so it replaces the SDK the module requires with the one it bundles
(`sdk_deps`), which can require newer versions than the module lists, and nobody
is there to run `go mod tidy`. It sets `ENCORE_GO_UPDATE_MOD=1`, and `encore
build`, `encore test` and the services a system test starts then build with
`-mod=mod`, or, for a module in a `go.work`, where the go command refuses that
and doesn't need it, `-mod=readonly` (`go_mod_flag`).

It is not a `GOFLAGS` of the builder's: that is one value for services in and
out of a `go.work` alike, it fails the parser's `go list` in one, and it would
replace the `GOFLAGS` of the app's `.env` files.

## Entrypoint & runtime config

By default the deployer injects `ENCORE_RUNTIME_CONFIG` or mounts an infra
config at container start. For self-hosting, `build docker --config FILE`
validates the same file as `build check --config FILE`. It reads each image's
file once before any image builds, and both backends package those bytes at
`/encore/infra.config.json` and set `ENCORE_INFRA_CONFIG_PATH`. The loader
gives that path precedence over `ENCORE_RUNTIME_CONFIG`. The builder never
substitutes its environment. References resolve in the supervisor, where
container environment overrides take precedence over image defaults.

For an unset or empty variable, `${NAME:-value}` supplies a literal fallback.
For example, `"host": "${DB_HOST:-localhost}:${DB_PORT:-5432}"` interpolates
two strings. In an integer field, `"${DB_POOL:-20}"` and
`{"$env":"DB_POOL","default":20}` both supply the integer 20. The object
form takes the field's JSON type and can also supply arrays and objects.
An explicit empty container variable overrides the image and selects the
file default. A nonempty invalid value fails startup. Without a fallback,
an empty string stays empty and an unset variable is an error.

The CLI validates file defaults before building. Defaults cannot contain
other references or supply secret fields. They are visible in the image
and scalar defaults appear in the CLI output. Use `$${NAME:-value}` for
literal text.

`build check --json` reports each infra config problem as a separate finding.
On success, `infra_configs` maps each image to its validated file and
`infra_variables` lists the variable names and types for each image.
`infra_defaults` gives display strings for variables with a file default
at every use. After
delivery, `build docker` confirms which file it embedded and checks the
image's environment for defaults. If a required input is missing or fails
conversion at startup, the supervisor reports its field and variable name
without printing the supplied value.

Every image's
entrypoint is the **supervisor**, `/encore/bin/supervisor`, which also serves
the container's edge (ADR 0007). It runs the processes listed in
`/encore/container.pb`, baked by the build, and hands each service its address
and its slice of the injected runtime config. Each service lives at
`/app/<service>`.

- Each service's processes (its main process, gateway program and Workers)
  get the environment variables the runtime config gives the service
  (`Resources.env_vars`), which the supervisor resolves and sets over the
  container's own; no slice holds them (ADR 0008). A template's secrets are
  those the runtime config gives the service, so it resolves for each service
  on its own.
- A service's command is **auto-derived per language** from its release layout
  (Go/Rust binary; `node <bundle>`, or `bun <bundle>` for
  `build.runtime: "bun"`; `python <entry>`). **Custom/Script**
  strategies must declare an explicit `entrypoint` in their `docker` options
  (build fails otherwise). `/app` in an entrypoint is the service's own root.
- The processes' output goes to files the supervisor's log collector reads and
  prints again on the container's output, in a fresh directory under `$TMPDIR`
  (else `/tmp`) or `ENCORE_SUPERVISOR_LOG_DIR`, removed on exit: a container
  with a read-only root filesystem needs one of them writable.
- The supervisor is built per image platform: `cargo xtask build-image-bins` in a
  checkout; shipped under `image-bin/<os>-<arch>/`, or downloaded and checked
  against its SHA-256, in a release.

## Base image defaults

Omitting `docker.base_image` gives a **runtime image** (ADR 0012):
`encoredotdev/runtime:node<N>-python<M>`, Debian 13 with one Node major, one
Python version (free-threaded for a `t` one) and Bun, for services of every
language, so services of different languages share an image when their
versions agree. `images/runtime/versions.json` is the matrix, read by the CLI
and by the job that publishes the images. The SDK core and the TypeScript and
Python runtimes are built on Ubuntu 24.04 and need a newer glibc than Debian
12's 2.36, hence Debian 13. They run as `nonroot` (65532); each has a `-root`
variant (`node24-python3.14-root`) for a service that needs root, which it names
as its `docker.base_image`. buildx's Dockerfile installs as root on a nonroot
image and switches back to nonroot at the end.

- **Go**, **Rust** — any runtime image: they need only glibc.
- **TypeScript** — the Node major from `.nvmrc`/`package.json` `engines`, else
  the default (24). A service with `runtime: "bun"` needs no Node: any runtime
  image, all of which have Bun.
- **Python** — the version from `.python-version` (`3.14t` for free-threaded),
  else `pyproject` `requires-python`, else the default (3.14). The wheels are
  installed for it (`uv --python-version`, or `--python 3.14t` for a
  free-threaded one, which `--python-version` can't name).

A version the matrix lacks keeps its language's image, as before runtime images:
`node:<major>-trixie-slim` (the plain `-slim` tags are still Debian 12) or
`python:<minor>-slim` (with the GIL for a free-threaded pin; those images have no
free-threaded builds). Encore adds nothing to a base image: one of the
service's own must carry what the service runs on, Bun included.

`--group-by-base-image` pairs the app's Node majors and Python versions into as
few runtime images as there can be: the defaults first, then ascending, and Go
and Rust services in the first. A group of `encore.build.toml` runs on the one
runtime image its members agree on, else is a base mismatch.

The runtime version in the base **must match** what the build used, hence
detection for TS/Python.

## Validation

- Image names unique across the app (group names vs. ungrouped service names).
- A service belongs to at most one group.
- Grouped services have **compatible** docker options (base image, platform)
  — the group's shared image can only have one base.
- Custom/Script images declare an entrypoint.
- Native deps that can't cross-build to `--platform` fail loudly.

## Out of scope

- **Gateway images** — an image without services is the stock gateway image, which
  a release publishes; not a build output.
- **Multi-arch manifest lists** — single-arch only.
- **A service in multiple image groups** — single membership.
