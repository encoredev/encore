module apiframework

go 1.27.4

require (
	framework.encore.dev/v2 v2.0.0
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
	go.opentelemetry.io/otel/trace v1.46.0 // indirect
	google.golang.org/protobuf v1.36.11 // indirect
	sdk.encore.dev/runtime/darwin-amd64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/darwin-arm64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/linux-arm64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/windows-amd64/v2 v2.0.0 // indirect
)

replace (
	framework.encore.dev/v2 => ../../../sdk/go-api
	sdk.encore.dev/runtime/darwin-amd64/v2 => ../../../sdk/go/runtime/darwin-amd64
	sdk.encore.dev/runtime/darwin-arm64/v2 => ../../../sdk/go/runtime/darwin-arm64
	sdk.encore.dev/runtime/linux-amd64/v2 => ../../../sdk/go/runtime/linux-amd64
	sdk.encore.dev/runtime/linux-arm64/v2 => ../../../sdk/go/runtime/linux-arm64
	sdk.encore.dev/runtime/windows-amd64/v2 => ../../../sdk/go/runtime/windows-amd64
	sdk.encore.dev/v2 => ../../../sdk/go
)
