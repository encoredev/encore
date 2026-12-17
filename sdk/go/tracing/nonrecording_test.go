package tracing

import (
	"context"
	"testing"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// The runtime assigns span identities but needs no end for an unsampled span.
type unsampledBackend struct {
	sdkcore.Telemetry
	starts, ends int
}

func (b *unsampledBackend) SpanStart(_ string, _ uint8, parent []byte, _ string, _ uint64, _ []byte) (sdkcore.SpanStart, error) {
	b.starts++
	var start sdkcore.SpanStart
	copy(start.Ctx[:], parent)
	if parent == nil {
		start.Ctx[0] = byte(b.starts)
	}
	start.Ctx[16] = byte(b.starts)
	start.Tracestate = "vendor=abc"
	return start, nil
}

func (b *unsampledBackend) SpanEnd([]byte) error {
	b.ends++
	return nil
}

func TestUnsampledSpansOnlyPropagate(t *testing.T) {
	backend := &unsampledBackend{}
	provider := &Provider{backend: backend}
	ctx, span := provider.Tracer("test").Start(context.Background(), "root", trace.WithAttributes(attribute.String("k", "v")))
	sc := span.SpanContext()
	if span.IsRecording() || !sc.IsValid() || sc.IsSampled() || sc.IsRemote() || sc.TraceState().String() != "vendor=abc" {
		t.Fatalf("unexpected root context %v", sc)
	}
	if trace.SpanFromContext(ctx) != span || span.TracerProvider() != provider {
		t.Fatal("non-recording span lost its context or provider")
	}
	span.AddEvent("work")
	span.SetAttributes(attribute.Int("n", 1))
	_, child := span.TracerProvider().Tracer("other").Start(ctx, "child")
	if c := child.SpanContext(); child.IsRecording() || !c.IsValid() || c.TraceID() != sc.TraceID() || c.SpanID() == sc.SpanID() {
		t.Fatalf("child context %v does not continue %v", c, sc)
	}
	child.End()
	span.End()
	span.End()
	if backend.starts != 2 || backend.ends != 0 {
		t.Fatalf("got %d starts and %d ends, want 2 starts and no ends", backend.starts, backend.ends)
	}
}
