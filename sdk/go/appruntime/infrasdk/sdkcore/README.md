# sdkcore — cgo bridge to the Encore SDK core

This package bridges the Go SDK to the Rust crate
[`crates/encore_sdk_core`](../../../../../../crates/encore_sdk_core) over its C
ABI, providing the runtime integrations for **secrets, SQL databases, Pub/Sub,
object storage, and metrics**. It is the sole implementation behind these
resources—there is no provider abstraction or no-op fallback—and **cgo is
required**.

## Build prerequisite

`sdkcore` links the SDK core statically from the per-platform runtime module
`sdk.encore.dev/runtime/<platform>/v2` (see `sdkcore.go`). Published SDK
releases download this module automatically; local checkouts replace it with
`sdk/go/runtime/<platform>` (as `sdk/go/go.mod` does, and as non-release Encore
builds do in an app's `go.mod`). Before building locally, compile and stage the
library (which also copies the C headers it compiles against into `include/`):

```sh
# from the repo root
cargo xtask build-go-runtime            # debug
cargo xtask build-go-runtime --release  # release
```

This builds the gateway variant of the core (`libencore_sdk_core_gateway`) with
`cargo rustc --crate-type staticlib` (because
`crates/encore_sdk_core_gateway/Cargo.toml` only declares `rlib`, plain
`cargo build` does not produce a static library). It includes both the standard
SDK core and the Gateway Core, and every program links against it whether or not
it hosts a gateway. The command copies the static archive into this package's
`lib/` directory and the host platform's module under `sdk/go/runtime/`, and
copies the C headers into `include/`.

Then build the Go SDK with cgo enabled:

```sh
cd sdk/go
CGO_ENABLED=1 go build ./...
```

Gateway programs (services that host a gateway) are built with
`-tags encore_gateway`, which makes the Gateway Core functions callable from Go.

Because every resource package depends on `sdkcore` and `sdkcore` uses
`import "C"`, building with `CGO_ENABLED=0` fails intentionally: the SDK cannot
run without the native core.

## Runtime

The runtime handle is initialized lazily on first use via
`encore_runtime_new_from_env()`, reading the same `ENCORE_*` environment
variables as the other Encore runtimes (`ENCORE_RUNTIME_CONFIG`,
`ENCORE_APP_META`, and so on). If the core cannot be initialized, `Get()` exits
with `log.Fatal`—there is no fallback. Unconfigured resources return errors from
the core rather than silently acting as no-ops.

## Wiring

Each resource package connects directly to the core:

- **Secrets**: `secrets.Manager.Load` → `sdkcore.SecretGet`
- **SQL**: `storage/postgres` runs queries on core-managed pools via `sdkcore.PostgresDB` and decodes values with `pgx`'s `pgtype`
- **Pub/Sub**: `pubsub.coreTopic` (publish/subscribe) in `pubsub/core.go`
- **Object storage**: `objects.coreBucket` (`types.BucketImpl`) in `storage/objects/core.go`
- **Metrics**: `metrics.Provider` (OpenTelemetry `MeterProvider`) backed by `sdkcore.CoreMeters`
- **API routes**: the API framework (`framework.encore.dev/v2` in `sdk/go-api`) binds endpoints using the route metadata from `sdkcore.APIRoutesJSON`

Exported cgo trampolines for Pub/Sub subscription callbacks and metrics
collectors live in `exports.go` and dispatch through a `runtime/cgo.Handle`
stored in a C-allocated cell (because Rust retains `user_data`, Go pointers
cannot be passed directly).
