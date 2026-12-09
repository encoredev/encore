# hello-world (Go)

A minimal Encore Go service used as a test fixture for the Encore parser and the
local run orchestrator. It declares a SQL database with `postgres.NewDatabase`
and an object storage bucket with `objects.NewBucket`.

- `GET /` — greets the most recently added user (SELECT via `QueryRow`/`Scan`),
  or "Hello, World!" on an empty table.
- `POST /users/{name}` — inserts a user (INSERT via `Exec`).
- `PUT /files/{name}` — stores the request body in the `uploads` bucket.
- `GET /files/{name}` — streams the object, optionally with `offset` and `length`.

`tracing.Middleware` wraps the router, continues the gateway trace, and names
server spans after the matched route. `GET /` wraps its query in a `load user`
span using `tracing.Start`. `env.NewLogHandler` correlates `slog` records with
the current span. The SDK counts successful inserts in `users_added` and
records successful upload sizes in the `upload.size` histogram (bytes). No
OpenTelemetry globals are needed.

`encore check < check.txt` exercises every route.

The `migrations/` directory holds the schema; Encore applies it before the
service starts.

The `encore.service.json` declares the service and routes it on the gateway.
It names no `package`, so Encore builds and runs the Go package at the
service's root (`.`):

```json
{
  "name": "hello-world",
  "lang": "go",
  "api": {
    "specs": [{ "type": "http", "prefix": "/", "name": "go_hello_world" }],
    "expose": [{ "gateway": "api", "path": "/{*rest}" }]
  }
}
```

When started by Encore's local run, the service binds the address in
`ENCORE_LISTEN_ADDR`; run standalone it falls back to `PORT` (or `8080`).

## Building

The Go SDK links Encore's native core through cgo. Build the runtime first;
`CGO_ENABLED=1` is required (the default when a C toolchain is present):

```sh
# from the repo root
cargo xtask build-go-runtime

# build this fixture using the local SDK
cd tests/go/hello-world
CGO_ENABLED=1 go build ./...
```

## Running

The SDK requires an Encore runtime: it reads `ENCORE_RUNTIME_CONFIG` /
`ENCORE_APP_META` from the environment and connects to databases through the
runtime's managed local proxy. It is therefore intended to be launched by
Encore's local run (which provisions the database, applies the migrations, and
injects the configuration), not via a bare `go run .`.
