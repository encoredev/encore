module sdk.encore.dev/v2

go 1.27.4

require (
	connectrpc.com/connect v1.21.1
	github.com/chromedp/chromedp v0.23.0
	github.com/coder/websocket v1.8.15
	github.com/fmstephe/unsafeutil v1.0.0
	github.com/google/go-cmp v0.7.0
	github.com/jackc/pgx/v5 v5.13.0
	go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp v0.71.0
	go.opentelemetry.io/otel v1.46.0
	go.opentelemetry.io/otel/metric v1.46.0
	go.opentelemetry.io/otel/trace v1.46.0
	google.golang.org/protobuf v1.36.11
)

require (
	github.com/cespare/xxhash/v2 v2.3.0 // indirect
	github.com/chromedp/cdproto v0.159.0 // indirect
	github.com/felixge/httpsnoop v1.1.0 // indirect
	github.com/go-json-experiment/json v0.0.0-20260213210345-44df1a37e875 // indirect
	github.com/go-logr/logr v1.4.4 // indirect
	github.com/go-logr/stdr v1.2.2 // indirect
	go.opentelemetry.io/auto/sdk v1.2.1 // indirect
)

// The SDK core for each platform, a module of its own holding the static
// archive (runtime/README.md). A release publishes them with the SDK at its
// version; in this repository they are the directories here. v2.0.0-0 names no
// release: it sorts below every version of these modules, so an app whose SDK
// is replaced with this directory keeps the versions its go.mod requires. Any
// higher version could raise them, which a build must write to the go.mod.
require (
	sdk.encore.dev/runtime/darwin-amd64/v2 v2.0.0-0
	sdk.encore.dev/runtime/darwin-arm64/v2 v2.0.0-0
	sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-0
	sdk.encore.dev/runtime/linux-arm64/v2 v2.0.0-0
	sdk.encore.dev/runtime/windows-amd64/v2 v2.0.0-0
)

replace (
	sdk.encore.dev/runtime/darwin-amd64/v2 => ./runtime/darwin-amd64
	sdk.encore.dev/runtime/darwin-arm64/v2 => ./runtime/darwin-arm64
	sdk.encore.dev/runtime/linux-amd64/v2 => ./runtime/linux-amd64
	sdk.encore.dev/runtime/linux-arm64/v2 => ./runtime/linux-arm64
	sdk.encore.dev/runtime/windows-amd64/v2 => ./runtime/windows-amd64
)
