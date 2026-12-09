module layout-app

go 1.27.4

require (
	example.com/words v0.0.0
	sdk.encore.dev/v2 v2.0.0
)

require (
	github.com/cespare/xxhash/v2 v2.3.0 // indirect
	github.com/go-logr/logr v1.4.4 // indirect
	github.com/go-logr/stdr v1.2.2 // indirect
	github.com/jackc/pgpassfile v1.0.0 // indirect
	github.com/jackc/pgservicefile v0.0.0-20240606120523-5a60cdf6a761 // indirect
	github.com/jackc/pgx/v5 v5.13.0 // indirect
	go.opentelemetry.io/auto/sdk v1.2.1 // indirect
	go.opentelemetry.io/otel v1.46.0 // indirect
	go.opentelemetry.io/otel/metric v1.46.0 // indirect
	go.opentelemetry.io/otel/trace v1.46.0 // indirect
	golang.org/x/text v0.41.0 // indirect
	google.golang.org/protobuf v1.36.11 // indirect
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

// The app's own module, in a directory whose name has a space, which go mod
// edit -replace quotes.
replace example.com/words => "./shared lib"
