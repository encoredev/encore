package sdkcore

import (
	"bytes"
	"context"
	"testing"

	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/internal/reqfields"
)

func TestSpanParentRoundTrip(t *testing.T) {
	if SpanParent(context.Background()) != nil {
		t.Fatal("parent without a span")
	}
	wire := make([]byte, SpanContextLen)
	for i := range 24 {
		wire[i] = byte(i + 1)
	}
	wire[24] = 1
	sc := remoteSpanContext(wire)
	if !sc.IsValid() || !sc.IsRemote() || !sc.IsSampled() {
		t.Fatalf("span context %v", sc)
	}
	got := SpanParent(trace.ContextWithRemoteSpanContext(context.Background(), sc))
	if !bytes.Equal(got, wire) {
		t.Fatalf("SpanParent = %x, want %x", got, wire)
	}
	if remoteSpanContext(wire[:24]).IsValid() || remoteSpanContext(make([]byte, SpanContextLen)).IsValid() {
		t.Fatal("invalid wire context decoded as valid")
	}
}

// Under test, the parent of what is done for a test goes on with the test:
// the runtime's spans of it carry the test's id, as the app's own do.
func TestSpanParentCarriesTheTestOfItsContext(t *testing.T) {
	wire := make([]byte, SpanContextLen)
	for i := range 24 {
		wire[i] = byte(i + 1)
	}
	// A context's flags never say the bytes go on: only the call does.
	wire[24] = 1 | spanParentTest
	spanned := trace.ContextWithRemoteSpanContext(context.Background(), remoteSpanContext(wire))
	if got := SpanParent(spanned); len(got) != SpanContextLen || got[24] != 1 {
		t.Fatalf("SpanParent = %x, want the 25 bytes with flags 01", got)
	}

	const test = "InQxIg"
	ctx, err := reqfields.Set(spanned, reqfields.TestField, test)
	if err != nil {
		t.Fatal(err)
	}
	want := append(append(bytes.Clone(wire), byte(len(test))), test...)
	if got := SpanParent(ctx); !bytes.Equal(got, want) {
		t.Errorf("SpanParent = %x, want %x", got, want)
	}
	if ctxPtr(SpanParent(ctx)) == nil {
		t.Error("a parent that goes on is not handed to the runtime")
	}

	// Without a span, what is done is the test's all the same.
	ctx, _ = reqfields.Set(context.Background(), reqfields.TestField, test)
	want = append(make([]byte, SpanContextLen), byte(len(test)))
	want[24] = spanParentTest
	if got := SpanParent(ctx); !bytes.Equal(got, append(want, test...)) {
		t.Errorf("SpanParent = %x, want %x", got, append(want, test...))
	}
}

// A delivery's context carries the tracestate the runtime hands the handler,
// the propagation mark included; an invalid one is dropped.
func TestDeliveryTraceState(t *testing.T) {
	wire := make([]byte, SpanContextLen)
	for i := range 24 {
		wire[i] = byte(i + 1)
	}
	sc := withTraceState(remoteSpanContext(wire), "encore=rc,rojo=00f067aa0ba902b7")
	if got := sc.TraceState().Get("encore"); got != "rc" {
		t.Fatalf("encore = %q, want rc", got)
	}
	if got := sc.TraceState().String(); got != "encore=rc,rojo=00f067aa0ba902b7" {
		t.Fatalf("tracestate %q", got)
	}
	if got := withTraceState(remoteSpanContext(wire), "not a tracestate").TraceState().Len(); got != 0 {
		t.Fatalf("invalid tracestate kept %d members", got)
	}
	if !withTraceState(remoteSpanContext(wire), "").IsValid() {
		t.Fatal("no tracestate lost the context")
	}
}
