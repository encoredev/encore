package sdkcore

// The log/slog handler printing the Encore log format through the core's
// console writer, which the SDK installs as slog's default. A record is:
//
//   - its time; a zero time is the time it is printed.
//   - its level as the OpenTelemetry severity number slog level + 9,
//     clamped to 1–24, written as its range: trace, debug, info, warn,
//     error, or fatal.
//   - its message, and logger: [SlogOptions.Name].
//   - the span in its context.
//   - code.function.name, code.file.path, code.line.number: the caller, with
//     [SlogOptions.AddSource].
//   - exception.type and exception.message: the first attribute whose value
//     is an error, in place of that attribute; later errors are their
//     message.
//   - the attributes, with JSON types: groups flattened to dotted keys
//     (WithGroup("req").With("id", 7) is "req.id":7), durations as strings
//     ("1.5s"), other values as encoding/json marshals them. Of attributes
//     with the same key, the last.
//
// An attribute named like a reserved key, e.g. "message", with a value valid
// for it is that field, in place of the record's; one with an invalid value,
// or named like a key of the caller or the exception the record has, is
// written as "raw.<key>".

import (
	"context"
	"encoding/json/v2"
	"fmt"
	"log/slog"
	"math"
	"reflect"
	goruntime "runtime"
	"runtime/debug"
	"slices"
	"strconv"
	"sync"
	"time"
	"unicode/utf8"

	"go.opentelemetry.io/otel/trace"
)

// SlogOptions configures [NewSlogHandler].
type SlogOptions struct {
	// Name is the logger name, the records' instrumentation scope. Empty is
	// the main module's path, or "app" when the binary has none.
	Name string
	// Level is the minimum level written; nil is slog.LevelInfo.
	Level slog.Leveler
	// AddSource writes the caller as code.* attributes.
	AddSource bool
}

// slogHandler is a [slog.Handler] printing the Encore log format.
type slogHandler struct {
	name      string
	target    string
	level     slog.Leveler
	addSource bool
	// attrs are those of WithAttrs, keys already prefixed.
	attrs []field
	// prefix is the dotted group path of WithGroup, with a trailing dot.
	prefix string
}

// field is an attribute with its flattened key.
type field struct {
	key string
	val slog.Value
}

var _ slog.Handler = (*slogHandler)(nil)

// NewSlogHandler returns a handler printing each record with [EmitLog];
// opts may be nil.
func NewSlogHandler(opts *SlogOptions) slog.Handler {
	h := &slogHandler{level: slog.LevelInfo}
	if opts != nil {
		h.name = opts.Name
		h.addSource = opts.AddSource
		if opts.Level != nil {
			h.level = opts.Level
		}
	}
	if h.name == "" {
		h.name = defaultName()
	}
	return h
}

// SDKLogger writes SDK diagnostics with the given module target.
func SDKLogger(target string) *slog.Logger {
	return slog.New(&slogHandler{level: slog.LevelInfo, target: target})
}

// defaultName is the main module's path, else "app".
var defaultName = sync.OnceValue(func() string {
	if bi, ok := debug.ReadBuildInfo(); ok && bi.Main.Path != "" {
		return bi.Main.Path
	}
	return "app"
})

// Enabled reports whether the level and the console allow the record.
func (h *slogHandler) Enabled(_ context.Context, level slog.Level) bool {
	return level >= h.level.Level() && consoleEnabled()
}

// encoding is a record's buffers, pooled.
type encoding struct {
	rec   LogRecord
	attrs []byte
}

var encodings = sync.Pool{New: func() any {
	return &encoding{attrs: make([]byte, 0, 1024)}
}}

// Handle prints r as one line.
func (h *slogHandler) Handle(ctx context.Context, r slog.Record) error {
	// Keep small records on the stack, as slog.Record does for its first five attributes.
	var small [5]field
	fields := small[:0]
	if n := len(h.attrs) + r.NumAttrs(); n > len(small) {
		fields = make([]field, 0, n)
	}
	fields = append(fields, h.attrs...)
	r.Attrs(func(a slog.Attr) bool {
		fields = appendField(fields, h.prefix, a)
		return true
	})

	e := encodings.Get().(*encoding)
	e.rec = LogRecord{
		Severity:      uint8(min(max(int(r.Level)+9, 1), 24)),
		Time:          r.Time,
		Message:       r.Message,
		Logger:        h.name,
		RuntimeTarget: h.target,
	}
	if h.addSource && r.PC != 0 {
		f, _ := goruntime.CallersFrames([]uintptr{r.PC}).Next()
		e.rec.Source = LogSource{Function: f.Function, File: f.File, Line: f.Line}
	}
	e.attrs = appendAttrs(e.attrs[:0], &e.rec.Exception, fields)
	e.rec.Attrs = e.attrs
	if ctx != nil {
		e.rec.Span = trace.SpanContextFromContext(ctx)
	}
	EmitLog(&e.rec)
	e.rec = LogRecord{}
	if cap(e.attrs) <= 64<<10 {
		encodings.Put(e)
	}
	return nil
}

// WithAttrs returns a copy of h adding attrs to every record.
func (h *slogHandler) WithAttrs(attrs []slog.Attr) slog.Handler {
	if len(attrs) == 0 {
		return h
	}
	c := *h
	c.attrs = slices.Clip(h.attrs)
	for _, a := range attrs {
		c.attrs = appendField(c.attrs, h.prefix, a)
	}
	return &c
}

// WithGroup returns a copy of h nesting later attributes under name.
func (h *slogHandler) WithGroup(name string) slog.Handler {
	if name == "" {
		return h
	}
	c := *h
	c.prefix = h.prefix + name + "."
	return &c
}

// appendField appends a under prefix: groups flatten to dotted keys, a
// group without a key inlines, and empty attributes and groups drop.
func appendField(fields []field, prefix string, a slog.Attr) []field {
	a.Value = a.Value.Resolve()
	if a.Equal(slog.Attr{}) {
		return fields
	}
	if a.Value.Kind() == slog.KindGroup {
		p := prefix
		if a.Key != "" {
			p += a.Key + "."
		}
		for _, g := range a.Value.Group() {
			fields = appendField(fields, p, g)
		}
		return fields
	}
	return append(fields, field{key: prefix + a.Key, val: a.Value})
}

// appendAttrs appends a JSON object of fields, the first error as the
// exception in place of its attribute.
func appendAttrs(b []byte, exception *LogException, fields []field) []byte {
	b = append(b, '{')
	found := false
	for _, f := range fields {
		if f.val.Kind() == slog.KindAny && !found {
			if err, ok := f.val.Any().(error); ok {
				found = true
				*exception = LogException{Type: typeName(err), Message: err.Error()}
				continue
			}
		}
		b = appendString(b, f.key)
		b = append(b, ':')
		b = appendValue(b, f.val)
		b = append(b, ',')
	}
	if b[len(b)-1] == ',' {
		b = b[:len(b)-1]
	}
	return append(b, '}')
}

// typeName is err's type as OpenTelemetry's RecordError names it: the
// package path and name, or the type's string for unnamed types.
func typeName(err error) string {
	t := reflect.TypeOf(err)
	if t.PkgPath() == "" && t.Name() == "" {
		return t.String()
	}
	return t.PkgPath() + "." + t.Name()
}

func appendValue(b []byte, v slog.Value) []byte {
	switch v.Kind() {
	case slog.KindString:
		return appendString(b, v.String())
	case slog.KindInt64:
		return strconv.AppendInt(b, v.Int64(), 10)
	case slog.KindUint64:
		return strconv.AppendUint(b, v.Uint64(), 10)
	case slog.KindFloat64:
		f := v.Float64()
		if math.IsNaN(f) || math.IsInf(f, 0) {
			return appendString(b, strconv.FormatFloat(f, 'g', -1, 64))
		}
		return strconv.AppendFloat(b, f, 'g', -1, 64)
	case slog.KindBool:
		return strconv.AppendBool(b, v.Bool())
	case slog.KindDuration:
		return appendString(b, v.Duration().String())
	case slog.KindTime:
		return appendString(b, v.Time().Format(time.RFC3339Nano))
	}
	a := v.Any()
	if err, ok := a.(error); ok {
		return appendString(b, err.Error())
	}
	// A map with its keys sorted, so that equal values print alike, and a
	// duration as one is above: encoding/json/v2 has no form for it.
	if j, err := json.Marshal(a, json.Deterministic(true), durationsAsText); err == nil {
		return append(b, j...)
	}
	return appendString(b, fmt.Sprintf("%+v", a))
}

var durationsAsText = json.WithMarshalers(json.MarshalFunc(func(d time.Duration) ([]byte, error) {
	return json.Marshal(d.String())
}))

const hex = "0123456789abcdef"

// appendString appends s as a JSON string; invalid UTF-8 becomes U+FFFD.
func appendString(b []byte, s string) []byte {
	b = append(b, '"')
	start := 0
	for i := 0; i < len(s); {
		c := s[i]
		if c >= 0x20 && c != '"' && c != '\\' && c < utf8.RuneSelf {
			i++
			continue
		}
		if c < utf8.RuneSelf {
			b = append(b, s[start:i]...)
			switch c {
			case '"', '\\':
				b = append(b, '\\', c)
			case '\n':
				b = append(b, '\\', 'n')
			case '\r':
				b = append(b, '\\', 'r')
			case '\t':
				b = append(b, '\\', 't')
			default:
				b = append(b, '\\', 'u', '0', '0', hex[c>>4], hex[c&0xf])
			}
			i++
			start = i
			continue
		}
		r, size := utf8.DecodeRuneInString(s[i:])
		if r == utf8.RuneError && size == 1 {
			b = append(b, s[start:i]...)
			b = append(b, "\ufffd"...)
			i++
			start = i
			continue
		}
		i += size
	}
	b = append(b, s[start:]...)
	return append(b, '"')
}
