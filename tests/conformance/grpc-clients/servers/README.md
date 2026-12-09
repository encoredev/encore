# servers

The reference servers, which implement the README's "The servers" and
nothing else. Each takes `--stack <stack> --listen 127.0.0.1:0 [--cert FILE
--key FILE]` and prints `listening <host:port>` once it serves.

- `go/`: `--stack grpc-go` or `--stack connect-go`.
  `go run . --stack grpc-go` from `go/`.
- `rs/`: `--stack tonic`, the workspace's `encore-grpc-conformance-server`.
  `cargo run -p encore-grpc-conformance-server -- --stack tonic`.

`go test ./...` in `go/` checks every server, over h2c and TLS, with
grpc-go's client and plain HTTP/2 requests rather than with the clients the
suite tests; it builds the tonic server with cargo, or runs the binary
`CONFORMANCE_TONIC_SERVER` names.

`go/gen` is generated from `../proto` by `go/gen.sh`, with the plugins
`go/go.mod` pins and protoc 36.2, whose version the files are stamped with.
