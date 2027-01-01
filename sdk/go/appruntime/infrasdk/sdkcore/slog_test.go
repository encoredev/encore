//go:build unix

package sdkcore

import (
	"context"
	"encoding/json/jsontext"
	"encoding/json/v2"
	"errors"
	"fmt"
	"log/slog"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"

	"go.opentelemetry.io/otel/trace"
)

type cardError struct{ code int }

func (e cardError) Error() string { return fmt.Sprintf("card declined (%d)", e.code) }

func TestSlogLine(t *testing.T) {
	h := NewSlogHandler(&SlogOptions{Name: "users"})
	sc := trace.NewSpanContext(trace.SpanContextConfig{
		TraceID:    trace.TraceID{0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e, 0x47, 0x36},
		SpanID:     trace.SpanID{0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7},
		TraceFlags: trace.FlagsSampled,
	})
	ts := time.Date(2024, 5, 1, 14, 0, 0, 123456000, time.FixedZone("CEST", 2*3600))
	r := slog.NewRecord(ts, slog.LevelWarn+1, "charge failed", 0)
	r.AddAttrs(
		slog.Any("err", cardError{code: 51}),
		slog.Group("req", slog.Int("id", 7), slog.Duration("took", 1500*time.Millisecond)),
		slog.String("message", "a"),
		slog.Int("logger", 1),
	)
	lines := stderrLines(t, func() {
		if err := h.WithAttrs([]slog.Attr{slog.String("svc", "users")}).Handle(trace.ContextWithSpanContext(context.Background(), sc), r); err != nil {
			t.Fatal(err)
		}
	})
	want := `{"time":"2024-05-01T12:00:00.123456Z","level":"warn","message":"a","logger":"users",` +
		`"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7","sampled":true,` +
		`"exception.message":"card declined (51)","exception.type":"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore.cardError",` +
		`"raw.logger":1,"req.id":7,"req.took":"1.5s","svc":"users"}`
	if len(lines) != 1 || lines[0] != want {
		t.Errorf("got  %q\nwant %s", lines, want)
	}
}

func TestSlogADurationInAValueIsText(t *testing.T) {
	type retry struct {
		Wait time.Duration `json:"wait"`
	}
	got := slogFields(t, func() {
		slog.New(NewSlogHandler(nil)).Info("m", slog.Any("retry", retry{Wait: 2 * time.Second}))
	})
	if len(got) != 1 || !reflect.DeepEqual(got[0]["retry"], map[string]any{"wait": "2s"}) {
		t.Errorf("got %v", got)
	}
}

// slogFields are the attributes of the lines f prints, without the fields
// every line has.
func slogFields(t *testing.T, f func()) []map[string]any {
	t.Helper()
	var got []map[string]any
	for _, line := range stderrLines(t, f) {
		var m map[string]any
		if err := json.Unmarshal([]byte(line), &m); err != nil {
			t.Fatalf("%s: %v", line, err)
		}
		delete(m, "time")
		delete(m, "level")
		got = append(got, m)
	}
	return got
}

func TestSlogAddSource(t *testing.T) {
	got := slogFields(t, func() { slog.New(NewSlogHandler(&SlogOptions{AddSource: true})).Info("here") })
	m := got[0]
	if m["code.function.name"] != "sdk.encore.dev/v2/appruntime/infrasdk/sdkcore.TestSlogAddSource.func1" {
		t.Errorf("function %v", m["code.function.name"])
	}
	if f, _ := m["code.file.path"].(string); !strings.HasSuffix(f, "/sdkcore/slog_test.go") {
		t.Errorf("file %v", m["code.file.path"])
	}
	if l, _ := m["code.line.number"].(float64); l < 1 {
		t.Errorf("line %v", m["code.line.number"])
	}
}

func TestSlogDefaultName(t *testing.T) {
	got := slogFields(t, func() { slog.New(NewSlogHandler(nil)).Info("x") })
	if got[0]["logger"] != defaultName() || defaultName() == "" {
		t.Errorf("logger %v", got[0]["logger"])
	}
}

func TestSlogWithAttrsIsACopy(t *testing.T) {
	got := slogFields(t, func() {
		base := slog.New(NewSlogHandler(&SlogOptions{Name: "n"}))
		a := base.With("a", 1)
		a.With("b", 2).Info("one")
		a.With("c", 3).Info("two")
		base.WithGroup("g").Info("three", "d", 4)
	})
	for _, m := range got {
		delete(m, "logger")
		delete(m, "message")
	}
	want := []map[string]any{{"a": 1.0, "b": 2.0}, {"a": 1.0, "c": 3.0}, {"g.d": 4.0}}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("got %v, want %v", got, want)
	}
}

func TestSlogManyFields(t *testing.T) {
	got := slogFields(t, func() {
		l := slog.New(NewSlogHandler(nil)).With("app", "users")
		l.Info("group", slog.Group("req", "a", 1, "b", 2, "c", 3, "d", 4, "e", 5))
		l.Info("plain", "a", 1, "b", 2, "c", 3, "d", 4, "e", 5)
	})
	for _, m := range got {
		delete(m, "logger")
		delete(m, "message")
	}
	want := []map[string]any{
		{"app": "users", "req.a": 1.0, "req.b": 2.0, "req.c": 3.0, "req.d": 4.0, "req.e": 5.0},
		{"app": "users", "a": 1.0, "b": 2.0, "c": 3.0, "d": 4.0, "e": 5.0},
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("got %v, want %v", got, want)
	}
}

func TestSlogEnabledRespectsLevel(t *testing.T) {
	ctx := context.Background()
	h := NewSlogHandler(nil)
	if h.Enabled(ctx, slog.LevelDebug) || !h.Enabled(ctx, slog.LevelInfo) {
		t.Error("default level is not info")
	}
	h = NewSlogHandler(&SlogOptions{Level: slog.LevelWarn})
	if h.Enabled(ctx, slog.LevelInfo) || !h.Enabled(ctx, slog.LevelWarn) || !h.Enabled(ctx, slog.LevelError) {
		t.Error("level warn not honoured")
	}
}

func TestSlogConsoleOff(t *testing.T) {
	for _, tc := range []struct{ format, noLog string }{
		{"off", ""},
		{"json", "1"},
	} {
		t.Run(tc.format, func(t *testing.T) {
			t.Setenv("ENCORE_LOG_FORMAT", tc.format)
			t.Setenv("ENCORE_NOLOG", tc.noLog)
			lines := stderrLines(t, func() {
				logger := slog.New(NewSlogHandler(nil))
				if logger.Enabled(context.Background(), slog.LevelError) {
					t.Fatal("disabled console accepts errors")
				}
				logger.Error("host")
				Log(LogError, "test", "sdk", nil)
				EmitLog(&LogRecord{Severity: 17, Message: "direct"})
			})
			if len(lines) != 1 || lines[0] != "" {
				t.Fatalf("disabled console printed %q", lines)
			}
		})
	}
}

// Records logged concurrently print as whole lines.
func TestSlogLinesAreWhole(t *testing.T) {
	lines := stderrLines(t, func() {
		l := slog.New(NewSlogHandler(nil))
		var wg sync.WaitGroup
		for i := range 50 {
			wg.Go(func() { l.With("i", i).Info(strings.Repeat("x", 2000)) })
		}
		wg.Wait()
	})
	if len(lines) != 50 {
		t.Fatalf("%d lines", len(lines))
	}
	for _, s := range lines {
		if !jsontext.Value(s).IsValid() {
			t.Fatalf("line %q", s)
		}
	}
}

// InitLogging installs the handler as slog's default, so the standard log
// package prints through it too, while importing the package alone does not.
func TestSlogIsTheDefaultAfterInitLogging(t *testing.T) {
	if _, ok := slog.Default().Handler().(*slogHandler); ok {
		t.Fatalf("slog's default handler was replaced on import: %T", slog.Default().Handler())
	}
	got := slogFields(t, func() {
		InitLogging()
		if _, ok := slog.Default().Handler().(*slogHandler); !ok {
			t.Fatalf("slog's default handler is %T after InitLogging", slog.Default().Handler())
		}
		slog.Info("hello", "err", errors.New("boom"))
	})
	if len(got) != 1 || got[0]["message"] != "hello" || got[0]["exception.message"] != "boom" {
		t.Errorf("got %v", got)
	}
}

func BenchmarkSlogHandle(b *testing.B) {
	l := slog.New(NewSlogHandler(&SlogOptions{Name: "users"}))
	sc := trace.NewSpanContext(trace.SpanContextConfig{TraceID: trace.TraceID{1}, SpanID: trace.SpanID{2}, TraceFlags: trace.FlagsSampled})
	ctx := trace.ContextWithSpanContext(context.Background(), sc)
	err := errors.New("boom")
	b.ReportAllocs()
	for b.Loop() {
		l.InfoContext(ctx, "adding user", "user", "grace", "id", 42, "ok", true, "err", err)
	}
}
