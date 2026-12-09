package tracing

import (
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"os"
	"strings"
	"testing"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

// goldenPath is the fixture every packed encoder reproduces; its inputs are
// documented in sdk/ts/infra/internal/otel/encode.test.ts.
const goldenPath = "../../../crates/encore_telemetry/src/testdata/golden.hex"

func mustHex(t *testing.T, s string) []byte {
	t.Helper()
	b, err := hex.DecodeString(s)
	if err != nil {
		t.Fatal(err)
	}
	return b
}

func goldenSpan(t *testing.T) []byte {
	var ctx [ctxLen]byte
	copy(ctx[:], mustHex(t, "0102030405060708090a0b0c0d0e0f10"+"0a0b0c0d0e0f1011"+"01"))
	var parent trace.SpanID
	copy(parent[:], mustHex(t, "1112131415161718"))
	h := &packedHeader{
		scope:          scope{name: "svc", version: "1.2.3"},
		name:           "svc.Op",
		kind:           kindClient,
		statusCode:     statusError,
		statusMessage:  "boom",
		tracestate:     "vendor=k:v,other=x",
		ctx:            ctx,
		parentSpanID:   parent,
		startUnixNanos: 1_700_000_000_000_000_000,
		startMonoNanos: 42,
		endUnixNanos:   1_700_000_000_000_001_000,
	}
	attrs := []attribute.KeyValue{
		attribute.String("s", "héllo"),
		attribute.Bool("b", true),
		attribute.Int64("i", -7),
		attribute.Float64("f", 1.5),
		attribute.Int64("big", 9007199254740993),
		attribute.StringSlice("sa", []string{"x", "y"}),
		attribute.BoolSlice("ba", []bool{true, false}),
		attribute.Int64Slice("ia", []int64{1, -2, 3}),
		attribute.Float64Slice("fa", []float64{1.5, 2}),
	}
	events := []packedEvent{
		{name: "exception", timeUnixNanos: 1_700_000_000_000_000_500, attrs: []attribute.KeyValue{attribute.String("exception.message", "boom")}},
		{name: "retry", timeUnixNanos: 1_700_000_000_000_000_700},
	}
	ts, err := trace.ParseTraceState("k=v")
	if err != nil {
		t.Fatal(err)
	}
	var tid trace.TraceID
	copy(tid[:], mustHex(t, "3132333435363738393a3b3c3d3e3f40"))
	var sid trace.SpanID
	copy(sid[:], mustHex(t, "4142434445464748"))
	links := []trace.Link{{
		SpanContext: trace.NewSpanContext(trace.SpanContextConfig{
			TraceID: tid, SpanID: sid, TraceFlags: trace.FlagsSampled, TraceState: ts,
		}),
		Attributes: []attribute.KeyValue{attribute.Int("l", 3)},
	}}
	return encodeEnd(h, attrs, events, links)
}

func TestEncodeEndMatchesGolden(t *testing.T) {
	want, err := os.ReadFile(goldenPath)
	if err != nil {
		t.Fatal(err)
	}
	got := hex.EncodeToString(goldenSpan(t))
	if got != strings.TrimSpace(string(want)) {
		t.Fatalf("packed bytes differ from %s\ngot:  %s\nwant: %s", goldenPath, got, want)
	}
}

func TestEncodeStart(t *testing.T) {
	var sc trace.SpanContext
	buf := encodeStart(scope{name: "lib"}, []attribute.KeyValue{attribute.String("a", "x")}, []trace.Link{{SpanContext: sc}})
	le := binary.LittleEndian
	if buf[0] != packedVersion {
		t.Fatalf("version %d", buf[0])
	}
	if n := le.Uint32(buf[4:]); n != 1 {
		t.Errorf("span attrs %d", n)
	}
	if n := le.Uint32(buf[20:]); n != 1 {
		t.Errorf("links %d", n)
	}
	for i, b := range buf[48:104] {
		if b != 0 {
			t.Fatalf("header byte %d = %d", 48+i, b)
		}
	}
	if n := le.Uint32(buf[108:]); n != 3 {
		t.Errorf("scope name len %d", n)
	}
	if n := le.Uint32(buf[116:]); n != 0 {
		t.Errorf("scope version len %d", n)
	}
}

func TestEncodeCapsCounts(t *testing.T) {
	var attrs []attribute.KeyValue
	for i := range maxCount + 5 {
		attrs = append(attrs, attribute.Int(fmt.Sprintf("k%d", i), i))
	}
	attrs = append(attrs, attribute.KeyValue{Key: "", Value: attribute.StringValue("x")})
	buf := encodeStart(scope{name: "lib"}, attrs, nil)
	if n := binary.LittleEndian.Uint32(buf[4:]); n != maxCount {
		t.Fatalf("span attrs %d, want %d", n, maxCount)
	}
}

func TestEncodeSkipsInvalidAttrs(t *testing.T) {
	buf := encodeStart(scope{name: "lib"}, []attribute.KeyValue{
		{Key: "", Value: attribute.StringValue("x")},
		{Key: "empty"},
		attribute.ByteSlice("bytes", []byte{1}),
		attribute.Map("map", attribute.String("k", "v")),
	}, nil)
	if n := binary.LittleEndian.Uint32(buf[4:]); n != 0 {
		t.Fatalf("span attrs %d, want 0", n)
	}
}
