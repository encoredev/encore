# Service Build & Packaging

How a service is compiled into release artifacts and then packaged for delivery
— either as a folder on disk or as a Docker image. Owned by the daemon's
`encore build` orchestrator; the per-service inputs are declared in
`encore.service.json` and read from the parser's native metadata.

## Language

**Build strategy**:
The per-service recipe for compiling source into a release layout, keyed on the
service's language (Go / TypeScript / Rust / Python / Script / Custom). Declared
under the `build` key in `encore.service.json`.
_Avoid_: builder, compiler

**Build hook**:
A shell command line a service or static frontend runs around its build
strategy: `build.before` (once its packages are installed, before the
strategy) and `build.after` (once the strategy has built). Run by `encore
build` only (ADR 0011); `dev` and `test` have hooks of their own.
_Avoid_: build script, build step

**Release layout**:
The self-contained, ready-to-run set of artifacts a build strategy produces for
one service (a Go binary; a TS bundle + assembled `node_modules`; a Python
source tree + installed dependencies). Dependencies are always installed at
build time, whatever the output. The input a packager consumes.
_Avoid_: output, artifacts

**Frontend files**:
What a build makes of a static frontend (an `encore.frontend.json`): the files
its build wrote to its `build.output` but its dotfiles and what its
`build.exclude` leaves out, copied to `<frontends-out>/<name>/` and recorded
in `build_info` with their digest, and its **serving rules** beside them in
`<frontends-out>/<name>.serving.json`. In no image: a deployer serves them
where it likes, as the rules say (ADR 0009). A frontend a service hosts is built as its
service is.
_Avoid_: frontend image, frontend bundle

**Packaging**:
The phase that runs *after* the build strategy and delivers a service's release
layout as a chosen output. Distinct from the build strategy: the strategy
compiles, packaging delivers.
_Avoid_: bundling, output

**Build output**:
The delivery form of a build, selected by the `encore build` subcommand:
`dist` (per-service folders on disk, the historical behavior), `oci` (an OCI
image written to disk as a layout — daemonless), or `docker` (an OCI image
loaded into the local Docker daemon, or pushed to a registry with `--push`).
_Avoid_: format, target, mode, disk

**Packager**:
The component that produces one build output. `dist` writes the release layout
to a folder; `oci` and `docker` share the image-assembly machinery (base image,
layers, image groups) and differ only in where the finished image goes.

**Image group**:
A named set of services packaged into a single image. Declared in
`encore.build.toml`. A service named in no group gets an implicit singleton
image of its own (the zero-config default).
_Avoid_: bundle, deployment, process group

**Image name**:
The identifier of one image, unique across the app: an image group's name, or a
service's name for an implicit singleton image. A group name that collides with
an ungrouped service name is rejected. Substituted for `{name}` in a tag template.

**Tag template**:
The `--tag` value for `encore build docker`. A docker reference that may contain
the `{name}` placeholder (the image name), expanded once per image. When an
invocation produces multiple images the expanded tags must be distinct.

**Docker options**:
A service's packaging configuration for docker format — `base_image` and (later)
layer settings — under the top-level `docker` key in `encore.service.json`.
Services sharing an image group must have compatible docker options.

**Base image**:
The image a service's docker image is built on top of. Referenced by digest;
its layers are mounted or copied into the target, never rebuilt.
_Avoid_: parent image, FROM image

**Layer**:
One filesystem diff in a docker image. The docker packager composes an image
from ordered layers: the base (referenced), then Encore's runtime binaries, then
each service's dependencies, embedded files (if any) and compiled service, then
the container spec.

**Service root**:
Where a service's release layout lives in an image: `/app/<service>`. Strategies
stage as if at `/app`; packaging relocates each service to its own root.

**Container spec**:
The list of processes an image runs — its services, the Gateway Programs of
those hosting a gateway, their Workers, the infra proxy — and the metrics,
configs, gateways with code and Worker subscriptions the app declares, baked
at `/encore/container.pb`. Describes the image alone — never the environment
it runs in.

**Worker process**:
A process of the container spec that runs a service's Worker (parser ADR
0014): its binary or entry, packaged in the service's layer (a compiled one
at `/app/<service>/bin/<worker>`), given the service's slice of the runtime
config naming the Worker, no address and no readiness probe. It runs where
the runtime config's `hosted_workers` lists it, with its service or without.

**Supervisor**:
The entrypoint of every image (ADR 0007): a dedicated lean binary that runs the
processes in the container spec, hands each service its address and its slice of
the injected runtime config, and drains them on SIGTERM. It is also the
container's edge (ADR 0007): egress, and the external port unless a lone
Gateway Program owns it. An image's runtime/infra
config is never baked in — it arrives at container start via the
`ENCORE_RUNTIME_CONFIG` environment variable.
_Avoid_: process manager, procmgr

**Env var**:
An environment variable the runtime config gives some services
(`Resources.env_vars`), with the value each ends up with: what the app's
`.env` files set, and what the deployer sets besides. The Supervisor resolves
it and sets it in every process of those services, over the container's
environment (ADR 0008). Not one of the variables Encore sets itself, which
are the runtime's own.
_Avoid_: dotenv var (that is where some come from), secret
