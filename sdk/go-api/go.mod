module framework.encore.dev/v2

go 1.27.4

require (
	github.com/coder/websocket v1.8.15
	go.opentelemetry.io/otel v1.46.0
	go.opentelemetry.io/otel/trace v1.46.0
	sdk.encore.dev/v2 v2.0.0-0
)

require (
	github.com/cespare/xxhash/v2 v2.3.0 // indirect
	github.com/felixge/httpsnoop v1.1.0 // indirect
	github.com/go-logr/logr v1.4.4 // indirect
	github.com/go-logr/stdr v1.2.2 // indirect
	go.opentelemetry.io/auto/sdk v1.2.1 // indirect
	go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp v0.71.0 // indirect
	go.opentelemetry.io/otel/metric v1.46.0 // indirect
	google.golang.org/protobuf v1.36.11 // indirect
	sdk.encore.dev/runtime/darwin-amd64/v2 v2.0.0-0 // indirect
	sdk.encore.dev/runtime/darwin-arm64/v2 v2.0.0-0 // indirect
	sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-0 // indirect
	sdk.encore.dev/runtime/linux-arm64/v2 v2.0.0-0 // indirect
	sdk.encore.dev/runtime/windows-amd64/v2 v2.0.0-0 // indirect
)

// Built beside the Infra SDK of the same tree, and its runtime modules, which
// hold the SDK core's archive for each platform.
replace (
	sdk.encore.dev/runtime/darwin-amd64/v2 => ../go/runtime/darwin-amd64
	sdk.encore.dev/runtime/darwin-arm64/v2 => ../go/runtime/darwin-arm64
	sdk.encore.dev/runtime/linux-amd64/v2 => ../go/runtime/linux-amd64
	sdk.encore.dev/runtime/linux-arm64/v2 => ../go/runtime/linux-arm64
	sdk.encore.dev/runtime/windows-amd64/v2 => ../go/runtime/windows-amd64
	sdk.encore.dev/v2 => ../go
)
