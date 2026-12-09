package env

import (
	"log/slog"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// LogHandlerOptions configures [NewLogHandler].
type LogHandlerOptions struct {
	// Name is the logger's instrumentation scope name. When empty, it defaults
	// to the main module path, or "app" if unavailable.
	Name string
	// Level is the minimum log level emitted. When nil, it defaults to
	// slog.LevelInfo.
	Level slog.Leveler
	// AddSource includes caller location as code.* attributes on log records.
	AddSource bool
}

// NewLogHandler returns an [slog.Handler] that writes log records to stderr in
// Encore's log format via the runtime's console writer, automatically attaching
// the active trace and span IDs from the record's context. Passing nil uses the
// default options.
//
// [sdk.encore.dev/v2.Run] and [sdk.encore.dev/v2.Start] install a default
// handler, so slog.Info and the standard log package work out of the box. Use
// NewLogHandler to create a customized logger:
//
//	logger := slog.New(env.NewLogHandler(&env.LogHandlerOptions{Name: "billing", AddSource: true}))
//
// Records are written synchronously on the calling goroutine. As with all
// Encore processes, ENCORE_LOG_FORMAT ("pretty", "json", "gcp", "off") and
// ENCORE_NOLOG control the output format.
func NewLogHandler(opts *LogHandlerOptions) slog.Handler {
	if opts == nil {
		return sdkcore.NewSlogHandler(nil)
	}
	return sdkcore.NewSlogHandler(&sdkcore.SlogOptions{
		Name:      opts.Name,
		Level:     opts.Level,
		AddSource: opts.AddSource,
	})
}
