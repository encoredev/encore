# Packaging is a phase distinct from the build strategy

`encore build` has two phases: the per-language **build strategy** compiles a
service into a self-contained **release layout**, and a separate **packaging**
phase delivers that layout in a chosen output. Docker/OCI is packaging, not a
build strategy — a service still needs its Go, TypeScript, Python, or Rust
strategy to compile; an image wraps the result.

## Consequences

- The output is selected by **subcommand** — `encore build dist | oci | docker` —
  rather than a `--format` flag or a `docker` build-strategy variant. Subcommands
  scope each output's flags cleanly (e.g. `docker`'s `--tag`/`--push` vs. `dist`'s
  `--output`).
- Per-service docker configuration lives under a **top-level `docker` key** in
  `encore.service.json` (sibling to `build`/`dev`/`test`), keeping packaging
  options separate from compilation options.
- `dist` writes per-service release directories; `oci` and `docker` share all
  image-assembly machinery and differ only in where the image goes.
