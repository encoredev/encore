# buildx is the default image builder; daemonless OCI via `--native`

`encore build docker` and `encore build oci` support two image-builder backends
behind an `ImageBuilder` seam:

- **`docker buildx` (default for single-service images)** — generates a
  per-language Dockerfile and invokes `docker buildx build` (`--load` / `--push`
  / `--output type=oci`), passing Encore's image binaries and container spec as a
  second build context. Building inside Docker's Linux container compiles native
  code (Rust services, cgo, native Python/TS addons) for the target Linux
  platform without host cross-compilation toolchains.
- **Daemonless OCI assembly (`--native`, and multi-service image groups)** —
  implemented in **`encore_docker_build`** on `oci-client` + `oci-spec` +
  `tar`/`flate2`. It pulls the base image's manifest and config, constructs
  deterministic layer tarballs on the host, and writes an OCI layout or pushes
  directly to a registry with no Docker daemon (only `docker load` requires a
  daemon).

## Considered options

- **Daemonless OCI only**: reproducible, fast, exact layer control, and needs no
  Docker daemon — but cross-compiling native dependencies (Rust cross-linkers,
  cgo, native Python/Node addons) from macOS/Windows to Linux hits a wall, and
  copying the host's `node_modules` can embed host-OS `.node` binaries into a
  Linux image.
- **`docker buildx` only**: handles native compilation and in-container package
  installs cleanly, but requires a Docker daemon and loses the deterministic
  layer graph needed by deployers and multi-service image assembly.
- **Both backends behind `ImageBuilder` (chosen)**: `buildx` handles the common
  single-service case cleanly on any host OS; `--native` provides fast,
  reproducible, daemonless builds (especially in Linux CI and for multi-service
  images).

## Consequences

- For `linux/<host-arch>`, `buildx` builds natively in Docker's Linux VM without
  QEMU; emulation only applies to cross-arch builds.
- TypeScript under `buildx` is a hybrid: Encore's Rust `rolldown` bundler runs on
  the host (JS is portable) while `node_modules` is installed in-container.
- Under `--native`, pushing to a registry mounts or copies only missing base
  blobs (a standard registry does not auto-pull base layers), and cross-platform
  native dependencies that require a target toolchain fail loudly rather than
  producing a broken image.
- Multi-service images and services with `build.after` hooks (ADR 0011) use the
  daemonless backend.
