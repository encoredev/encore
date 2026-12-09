module encore.dev/tests/clients

go 1.27.4

require (
	connectrpc.com/connect v1.21.1
	go.opentelemetry.io/otel/trace v1.46.0
	google.golang.org/genproto/googleapis/rpc v0.0.0-20260706201446-f0a921348800
	google.golang.org/grpc v1.84.0
	google.golang.org/protobuf v1.36.11
	sdk.encore.dev/v2 v2.0.0
)

require (
	github.com/cespare/xxhash/v2 v2.3.0 // indirect
	github.com/coder/websocket v1.8.15 // indirect
	github.com/felixge/httpsnoop v1.1.0 // indirect
	github.com/go-logr/logr v1.4.4 // indirect
	github.com/go-logr/stdr v1.2.2 // indirect
	go.opentelemetry.io/auto/sdk v1.2.1 // indirect
	go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp v0.71.0 // indirect
	go.opentelemetry.io/otel v1.46.0 // indirect
	go.opentelemetry.io/otel/metric v1.46.0 // indirect
	golang.org/x/net v0.57.0 // indirect
	golang.org/x/sys v0.47.0 // indirect
	golang.org/x/text v0.40.0 // indirect
	sdk.encore.dev/runtime/darwin-amd64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/darwin-arm64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/linux-arm64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/windows-amd64/v2 v2.0.0 // indirect
)

replace (
	sdk.encore.dev/runtime/darwin-amd64/v2 => ../../../sdk/go/runtime/darwin-amd64
	sdk.encore.dev/runtime/darwin-arm64/v2 => ../../../sdk/go/runtime/darwin-arm64
	sdk.encore.dev/runtime/linux-amd64/v2 => ../../../sdk/go/runtime/linux-amd64
	sdk.encore.dev/runtime/linux-arm64/v2 => ../../../sdk/go/runtime/linux-arm64
	sdk.encore.dev/runtime/windows-amd64/v2 => ../../../sdk/go/runtime/windows-amd64
	sdk.encore.dev/v2 => ../../../sdk/go
)
