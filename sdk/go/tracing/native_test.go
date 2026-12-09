package tracing_test

import (
	"context"
	"errors"
	"testing"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"
	"go.opentelemetry.io/otel/trace/noop"

	"sdk.encore.dev/v2/tracing"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

func TestNativeAndExplicitSpansShareContextWithoutGlobals(t *testing.T) {
	rec := tracingtest.Install(t)
	emptyProp := propagation.NewCompositeTextMapPropagator()
	tp, prop := noop.NewTracerProvider(), &struct{ propagation.TextMapPropagator }{emptyProp}
	otel.SetTracerProvider(tp)
	otel.SetTextMapPropagator(prop)
	parent := remoteParent(t)
	ctx := trace.ContextWithRemoteSpanContext(context.Background(), parent)
	ctx, outer := tracing.Start(ctx, "native outer")
	outer.SetAttributes(tracing.String("order.id", "a"), tracing.Int("items", 1), tracing.Bool("valid", true), tracing.Int64("size", 2), tracing.Float64("price", 3.5))
	outer.SetAttributes(tracing.Int("items", 3))
	ctx, middle := tracing.TracerProvider().Tracer("explicit").Start(ctx, "explicit middle")
	ctx, inner := tracing.Start(ctx, "native inner")
	inner.RecordError(nil)
	inner.RecordError(errors.New("rejected"))
	inner.End()
	inner.End()
	middle.End()
	outer.End()
	a, b, c := rec.Find(t, "native outer"), rec.Find(t, "explicit middle"), rec.Find(t, "native inner")
	if a.TraceID != parent.TraceID() || b.TraceID != a.TraceID || c.TraceID != a.TraceID || a.ParentSpanID != parent.SpanID() || b.ParentSpanID != a.SpanID || c.ParentSpanID != b.SpanID {
		t.Fatalf("broken ancestry: %+v %+v %+v", a, b, c)
	}
	if v, _ := a.Attr("items"); v.AsInt64() != 3 {
		t.Errorf("items = %v", v)
	}
	if len(a.Attrs) != 5 || c.StatusCode != codes.Error || c.StatusMessage != "rejected" || len(c.Events) != 1 || c.Events[0].Name != "exception" {
		t.Fatalf("span data: %+v %+v", a, c)
	}
	if len(rec.Spans()) != 3 {
		t.Fatal("End not idempotent")
	}
	if otel.GetTracerProvider() != tp || otel.GetTextMapPropagator() != prop {
		t.Fatal("OTel globals changed")
	}
}

func TestNativeZeroSpan(t *testing.T) {
	var s tracing.Span
	s.SetAttributes(tracing.String("a", "b"))
	s.RecordError(errors.New("ignored"))
	s.End()
}
