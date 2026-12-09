# Services without a base image run on shared runtime images

When each language defaulted to its own base image (`distroless` for Go/Rust,
`node:<major>-slim` for TypeScript, `python:<minor>-slim` for Python), services
of different languages could never share an image or container under
`--group-by-base-image`, and Bun services needed Bun layered onto a Node image.

## Decision

- **Runtime images.** Encore publishes `encoredotdev/runtime:node<N>-python<M>`
  on Docker Hub: `debian:trixie-slim` with one Node major, one Python version,
  and Bun, each on `PATH` under `/usr/local`. Every service without a
  `docker.base_image` runs on one regardless of language, so services in
  different languages share an image and container whenever their runtime
  versions agree.
- **One image per pair, not one image with everything.** The runtime in an
  image must match what the build installed for (Node native addons are per
  major; Python wheels are per minor and ABI). Bundling every version side by
  side would require per-process version routing and bloat every image (~300 MB
  compressed). One Node and one Python per image keeps `node`, `python`, and
  `bun` directly on `PATH` at ~145 MB.
- **The matrix** is `images/runtime/versions.json`: Node 22, 24, and 26; Python
  3.13, 3.14, 3.14t, 3.15, and 3.15t (free-threaded 3.13 has no SDK runtime);
  Bun 1. Defaults: Node 24, Python 3.14 (not the newest, whose wheels lag). The
  CLI compiles the file in, so it only names published images.
- **Choosing.** A service's pinned version (`.nvmrc`, `engines.node`,
  `.python-version` with `t` for free-threaded, `requires-python`), else the
  default, selects the pair; Go, Rust, and Bun services need neither Node nor
  Python pins. `--group-by-base-image` pairs an app's Node majors and Python
  versions into as few images as possible. A group in `encore.build.toml` uses
  the runtime image its members agree on. A pinned version outside the matrix
  falls back to its language's official image (`node:<major>-trixie-slim`,
  `python:<minor>-slim`), and the build says so.
- **Tags.** `node24-python3.14` moves; `node24-python3.14-<YYYYMMDD>` is
  immutable; `node24-python3.14-root` and `node24-python3.14-root-<YYYYMMDD>`
  are the root variants. There is no layout version in the tag: the layout
  contract is strictly additive, and any breaking layout change uses a new
  repository.
- **Building and publishing** (`images/runtime/README.md`): `matrix.py`
  resolves each runtime's latest patch release (official Node,
  python-build-standalone, `oven/bun`) and Debian base digest into a `docker
  buildx bake` file. Release automation rebuilds weekly and on demand,
  smoke-tests each image (`smoke.sh`), scans it, and publishes signed images to
  Docker Hub, skipping images whose inputs did not change.
- **User.** `nonroot`, uid and gid 65532 (numeric, so runtimes can tell it is
  not root), with writable `/home/nonroot`. A service that needs root sets
  `docker.base_image` to the pair's `-root` variant (`node24-python3.14-root`),
  which the CLI still recognizes by tag for wheel targeting. `buildx`'s
  generated Dockerfile installs as root on a nonroot base and switches back to
  `nonroot` at the end.

## Consequences

- Services of any language in an app deploy as a single container when their
  runtime versions agree.
- Go and Rust images are larger than distroless (~20 MB) and include a shell,
  but a cluster node pulls a shared runtime image once for all apps using it.
- Encore owns patching the images: weekly rebuilds pick up Debian, Node,
  Python, and Bun fixes without a CLI release, and each build records the exact
  base digest used.
- Bun is never copied onto another base image: a service with a custom
  `docker.base_image` must include whatever runtime it needs (including Bun).
