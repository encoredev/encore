package sdkcore

/*
#include "encore_sdk_core.h"
*/
import "C"

import (
	"encoding/json/v2"
	"log/slog"
	"math"
	"sync"
	"time"
	"unsafe"

	"go.opentelemetry.io/otel/trace"
)

// The core fixes the console format on first use. Check it once so disabled
// logging can skip building records without a cgo call on every log line.
var consoleEnabled = sync.OnceValue(func() bool { return C.encore_log_enabled() != 0 })

// LogRecord is a log record for [EmitLog]. An empty string is none.
type LogRecord struct {
	// Severity is the OpenTelemetry severity number, 1–24; 0 is none.
	Severity uint8
	// Time is when the record was made; zero is now.
	Time    time.Time
	Message string
	// Logger is the logger name.
	Logger string
	// Span is the record's span; invalid is none.
	Span trace.SpanContext
	// Exception is the record's exception.
	Exception LogException
	// Source is the caller.
	Source LogSource
	// RuntimeTarget is the runtime module a line of the runtime's own comes
	// from. Such a line logs under the runtime's logger, in place of Logger.
	RuntimeTarget string
	// Attrs is a JSON object of the user's attributes; empty is none.
	Attrs []byte

	// ctx holds Span's wire form for the call.
	ctx [SpanContextLen]byte
}

// LogException is a log record's exception. An empty string is none.
type LogException struct {
	Type    string
	Message string
	// Stacktrace is the stack trace in the language's native format.
	Stacktrace string
}

// LogSource is the caller of a log record. An empty string or 0 is none.
type LogSource struct {
	// Function is the function's fully qualified name.
	Function string
	File     string
	Line     int
	Column   int
}

// EmitLog prints r on stderr in the Encore log format, through the SDK
// core's console writer, which the runtime's own lines go through too, on
// the calling goroutine. The core names r's fields: an attribute named like
// a reserved key is that field when its value is valid for it, raw.<key>
// otherwise, and one named like a key of r's own fields is raw.<key>.
// ENCORE_LOG_FORMAT and ENCORE_NOLOG choose the format. It does not need
// the runtime. r is reused for the call, so pooled records save an
// allocation.
func EmitLog(r *LogRecord) {
	c := C.EncoreLogRecord{
		level:                C.uint8_t(r.Severity),
		message:              bytesRef(r.Message),
		logger:               bytesRef(r.Logger),
		exception_type:       bytesRef(r.Exception.Type),
		exception_message:    bytesRef(r.Exception.Message),
		exception_stacktrace: bytesRef(r.Exception.Stacktrace),
		code_function:        bytesRef(r.Source.Function),
		code_file:            bytesRef(r.Source.File),
		code_line:            C.uint32_t(max(0, min(r.Source.Line, math.MaxUint32))),
		code_column:          C.uint32_t(max(0, min(r.Source.Column, math.MaxUint32))),
		runtime_target:       bytesRef(r.RuntimeTarget),
		attrs_json: C.EncoreBytesRef{
			data: (*C.uint8_t)(unsafe.Pointer(unsafe.SliceData(r.Attrs))),
			len:  C.size_t(len(r.Attrs)),
		},
	}
	if r.Span.IsValid() {
		tid, sid := r.Span.TraceID(), r.Span.SpanID()
		copy(r.ctx[:16], tid[:])
		copy(r.ctx[16:24], sid[:])
		r.ctx[24] = byte(r.Span.TraceFlags())
		c.span_ctx = (*C.uint8_t)(unsafe.Pointer(&r.ctx[0]))
	}
	if !r.Time.IsZero() {
		c.time_unix_nanos = C.uint64_t(r.Time.UnixNano())
	}
	C.encore_log_emit(c)
}

// bytesRef is s for the call it is passed to.
func bytesRef(s string) C.EncoreBytesRef {
	return C.EncoreBytesRef{data: (*C.uint8_t)(unsafe.Pointer(unsafe.StringData(s))), len: C.size_t(len(s))}
}

// Levels of the SDK's own log lines, as the runtime's: see [Log].
const (
	LogError uint8 = 1 + iota
	LogWarn
	LogInfo
	LogDebug
	LogTrace
)

// Log prints one of the SDK's own log lines, from the Go package target,
// as the runtime's lines are: under the runtime's logger, with fields as its
// attributes. It does not need the runtime.
func Log(level uint8, target, message string, fields map[string]any) {
	if !consoleEnabled() {
		return
	}
	r := LogRecord{Severity: lineSeverity(level), Message: message, RuntimeTarget: target}
	if len(fields) > 0 {
		if b, err := json.Marshal(fields); err == nil {
			r.Attrs = b
		}
	}
	logSink(&r)
}

// logSink prints the SDK's own lines; tests replace it.
var logSink = EmitLog

var initLoggingOnce sync.Once

// InitLogging installs Encore's structured handler as slog's default logger.
// Subsequent calls are no-ops.
func InitLogging() {
	initLoggingOnce.Do(func() {
		slog.SetDefault(slog.New(NewSlogHandler(nil)))
	})
}

func init() {
	// The runtime's own lines print as Go's records do, through the core's
	// console writer.
	C.encore_log_print_runtime_lines()
}

// lineSeverity is the OpenTelemetry severity number of a line's level.
func lineSeverity(level uint8) uint8 {
	switch level {
	case LogError:
		return 17
	case LogWarn:
		return 13
	case LogInfo:
		return 9
	case LogDebug:
		return 5
	}
	return 1
}
