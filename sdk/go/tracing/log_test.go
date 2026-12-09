package tracing_test

import (
	"bytes"
	"context"
	"encoding/json/v2"
	"log/slog"
	"os"
	"os/exec"
	"strings"
	"testing"

	"go.opentelemetry.io/otel/trace"

	encore "sdk.encore.dev/v2"
	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/tracing"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

func TestSlogCarriesNativeAndExplicitSpanIDs(t *testing.T) {
	const child = "ENCORE_TRACING_LOG_CHILD"
	if os.Getenv(child) == "1" {
		tracingtest.Install(t)
		// Makes Encore's handler slog's default.
		encore.Start()
		ctx, span := tracing.Start(context.Background(), "native")
		defer span.End()
		sc := trace.SpanContextFromContext(ctx)
		slog.InfoContext(ctx, "native", "expected_trace_id", sc.TraceID().String(), "expected_span_id", sc.SpanID().String())
		ctx, explicit := tracing.TracerProvider().Tracer("explicit").Start(ctx, "explicit")
		defer explicit.End()
		sc = explicit.SpanContext()
		slog.New(env.NewLogHandler(&env.LogHandlerOptions{Name: "custom"})).InfoContext(ctx, "explicit", "expected_trace_id", sc.TraceID().String(), "expected_span_id", sc.SpanID().String())
		return
	}
	cmd := exec.Command(os.Args[0], "-test.run=^TestSlogCarriesNativeAndExplicitSpanIDs$")
	for _, entry := range os.Environ() {
		if !strings.HasPrefix(entry, "ENCORE_NOLOG=") {
			cmd.Env = append(cmd.Env, entry)
		}
	}
	cmd.Env = append(cmd.Env, child+"=1", "ENCORE_LOG_FORMAT=json")
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if out, err := cmd.Output(); err != nil {
		t.Fatalf("child: %v\n%s\n%s", err, out, stderr.String())
	}
	lines := strings.Split(strings.TrimSpace(stderr.String()), "\n")
	if len(lines) != 2 {
		t.Fatalf("logs: %s", stderr.String())
	}
	var traceID, previousSpan string
	for i, line := range lines {
		var record map[string]any
		if err := json.Unmarshal([]byte(line), &record); err != nil {
			t.Fatalf("log: %s: %v", line, err)
		}
		if record["trace_id"] != record["expected_trace_id"] || record["span_id"] != record["expected_span_id"] || record["trace_id"] == "" {
			t.Errorf("IDs: %s", line)
		}
		if i == 0 {
			traceID = record["trace_id"].(string)
			previousSpan = record["span_id"].(string)
		} else if record["trace_id"] != traceID || record["span_id"] == previousSpan || record["logger"] != "custom" {
			t.Errorf("nested log: %s", line)
		}
	}
}
