module config-app

go 1.27.4

require sdk.encore.dev/v2 v2.0.0

require (
	github.com/cespare/xxhash/v2 v2.3.0 // indirect
	go.opentelemetry.io/otel v1.46.0 // indirect
	go.opentelemetry.io/otel/trace v1.46.0 // indirect
	sdk.encore.dev/runtime/darwin-amd64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/darwin-arm64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/linux-arm64/v2 v2.0.0 // indirect
	sdk.encore.dev/runtime/windows-amd64/v2 v2.0.0 // indirect
)

replace (
	sdk.encore.dev/runtime/darwin-amd64/v2 => ../../../../sdk/go/runtime/darwin-amd64
	sdk.encore.dev/runtime/darwin-arm64/v2 => ../../../../sdk/go/runtime/darwin-arm64
	sdk.encore.dev/runtime/linux-amd64/v2 => ../../../../sdk/go/runtime/linux-amd64
	sdk.encore.dev/runtime/linux-arm64/v2 => ../../../../sdk/go/runtime/linux-arm64
	sdk.encore.dev/runtime/windows-amd64/v2 => ../../../../sdk/go/runtime/windows-amd64
	sdk.encore.dev/v2 => ../../../../sdk/go
)
