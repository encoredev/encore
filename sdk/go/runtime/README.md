# Runtime modules: per-platform SDK core archives

Each subdirectory here is a standalone Go module,
`sdk.encore.dev/runtime/<platform>/v2`, containing the static archive for the
Encore SDK core on that platform along with the cgo directives needed to link
it. `sdkcore` imports the matching platform module via
`link_module_<goos>_<goarch>.go`, so programs built against the published
`sdk.encore.dev/v2` link the core with a plain `go build`—no workspace or
separate installation required beyond the Go module cache.

The static archives are not committed to this repository. Run
`cargo xtask build-go-runtime` to stage the archive for your host platform
locally; releases publish all platforms into the module proxy
(`tools/gomodproxy`). For unpublished builds, these directories are wired in
via `replace` directives in `sdk/go/go.mod` (and this repository's other Go
modules), as well as in application `go.mod` files by non-release builds of
Encore (`crates/encore_cli/src/sdk_deps/go.rs`).

Each module bundles the gateway variant (`libencore_sdk_core_gateway.a`), which
includes both the standard SDK core and the Gateway Core. Both regular services
and gateway binaries (built with `-tags encore_gateway`) link against this
single archive so `go mod tidy` only downloads one module per platform instead
of two. For regular services, the linker strips the unused Gateway Core, adding
only ~0.1 MiB to the final binary.
