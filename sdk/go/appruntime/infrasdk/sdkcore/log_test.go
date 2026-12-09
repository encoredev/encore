//go:build unix

package sdkcore

import (
	"bytes"
	"encoding/json/v2"
	"os"
	"os/exec"
	"strings"
	"testing"
	"time"

	"go.opentelemetry.io/otel/trace"
)

// stderrChildEnv names the test a child process of the test binary runs f
// for, in stderrLines.
const stderrChildEnv = "SDKCORE_STDERR_CHILD"

// stderrLines returns the lines f writes to stderr, which the core writes.
// f runs in a child process of the test binary, running the calling test up
// to here: one in which no runtime has started. A started runtime prints
// lines of its own from its threads, such as the database proxy's as it
// begins to listen, which would land among f's.
func stderrLines(t *testing.T, f func()) []string {
	t.Helper()
	if os.Getenv(stderrChildEnv) == t.Name() {
		f()
		os.Exit(0)
	}
	cmd := exec.Command(os.Args[0], "-test.run=^"+t.Name()+"$")
	cmd.Env = append(os.Environ(), stderrChildEnv+"="+t.Name())
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if out, err := cmd.Output(); err != nil {
		t.Fatalf("child exited with %v; output:\n%s%s", err, out, stderr.Bytes())
	}
	return strings.Split(strings.TrimSuffix(stderr.String(), "\n"), "\n")
}

func TestEmitLog(t *testing.T) {
	sc := trace.NewSpanContext(trace.SpanContextConfig{
		TraceID:    trace.TraceID{0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e, 0x47, 0x36},
		SpanID:     trace.SpanID{0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7},
		TraceFlags: trace.FlagsSampled,
	})
	r := &LogRecord{
		Severity: 17,
		Time:     time.Date(2024, 5, 1, 14, 0, 0, 123456000, time.FixedZone("CEST", 2*3600)),
		Message:  "charge failed",
		Logger:   "billing",
		Span:     sc,
		Exception: LogException{
			Type:    "CardError",
			Message: "declined",
		},
		Source: LogSource{Function: "billing.Charge", File: "billing.go", Line: 12},
		Attrs:  []byte(`{"n":1,"message":7,"exception.type":"mine"}`),
	}
	want := `{"time":"2024-05-01T12:00:00.123456Z","level":"error","message":"charge failed","logger":"billing","trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7","sampled":true,"code.file.path":"billing.go","code.function.name":"billing.Charge","code.line.number":12,"exception.message":"declined","exception.type":"CardError","n":1,"raw.exception.type":"mine","raw.message":7}`
	lines := stderrLines(t, func() { EmitLog(r) })
	if len(lines) != 1 || lines[0] != want {
		t.Errorf("got %q\nwant %s", lines, want)
	}
}

func TestLogPrintsUnderTheRuntimesLogger(t *testing.T) {
	lines := stderrLines(t, func() {
		Log(LogTrace, "sdk.encore.dev/v2/test", "acked", map[string]any{"n": 3})
		Log(LogError, "t", "no fields", nil)
	})
	if len(lines) != 2 {
		t.Fatalf("%d lines: %q", len(lines), lines)
	}
	var m map[string]any
	if err := json.Unmarshal([]byte(lines[0]), &m); err != nil {
		t.Fatalf("%s: %v", lines[0], err)
	}
	for k, v := range map[string]any{
		"level":                 "trace",
		"message":               "acked",
		"logger":                "encore.sdk",
		"encore.runtime.target": "sdk.encore.dev/v2/test",
		"n":                     3.0,
	} {
		if m[k] != v {
			t.Errorf("%s = %v, want %v in %s", k, m[k], v, lines[0])
		}
	}
	if !strings.Contains(lines[1], `"level":"error","message":"no fields","logger":"encore.sdk"`) {
		t.Errorf("line %s", lines[1])
	}
}
