package sdkcore_test

import (
	"context"
	"testing"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/metrics"
	"sdk.encore.dev/v2/tracing"
)

// TestRuntimeInstallsNoOTelGlobals starts the runtime with Encore's tracing
// and metrics linked: the OpenTelemetry globals stay the API's, and Encore's
// providers record without them.
func TestRuntimeInstallsNoOTelGlobals(t *testing.T) {
	sdkcore.Get()
	if tp, ok := otel.GetTracerProvider().(*tracing.Provider); ok {
		t.Errorf("global tracer provider is Encore's: %v", tp)
	}
	if mp, ok := otel.GetMeterProvider().(*metrics.Provider); ok {
		t.Errorf("global meter provider is Encore's: %v", mp)
	}
	if fields := otel.GetTextMapPropagator().Fields(); len(fields) != 0 {
		t.Errorf("global propagator propagates %q", fields)
	}
	if _, span := otel.Tracer("app").Start(context.Background(), "s"); span.SpanContext().IsValid() {
		t.Error("the global tracer records")
	}
	_, span := tracing.TracerProvider().Tracer("encore").Start(context.Background(), "s")
	defer span.End()
	if !span.SpanContext().IsValid() {
		t.Error("Encore's tracer provider does not record")
	}
}

// TestSpanThroughTheABI starts and ends a span through the real runtime.
func TestSpanThroughTheABI(t *testing.T) {
	otel.SetErrorHandler(otel.ErrorHandlerFunc(func(err error) { t.Error(err) }))
	t.Cleanup(func() { otel.SetErrorHandler(otel.ErrorHandlerFunc(func(error) {})) })

	tp := tracing.TracerProvider()
	ctx, parent := tp.Tracer("test").Start(context.Background(), "parent",
		trace.WithAttributes(attribute.String("a", "x")))
	_, child := tp.Tracer("test").Start(ctx, "child")
	if !parent.SpanContext().IsValid() {
		t.Fatal("invalid span context")
	}
	if child.SpanContext().TraceID() != parent.SpanContext().TraceID() {
		t.Fatal("child is not in the parent's trace")
	}
	child.SetAttributes(attribute.StringSlice("s", []string{"a"}))
	child.End()
	parent.End()

	if err := (sdkcore.CoreTelemetry{}).SpanEnd([]byte{1, 2, 3}); err == nil {
		t.Error("a malformed end buffer was accepted")
	}
	if n := (sdkcore.CoreTelemetry{}).Dropped(); n != 0 {
		t.Errorf("dropped %d", n)
	}
}

// TestInstrumentThroughTheABI registers instruments and records through the
// real runtime, which, without a metrics destination, records nothing.
func TestInstrumentThroughTheABI(t *testing.T) {
	counter, err := metrics.MeterProvider().Meter("test").Int64Counter("requests")
	if err != nil {
		t.Fatal(err)
	}
	if counter.Enabled(t.Context()) {
		t.Error("counter enabled without a metrics destination")
	}

	m := sdkcore.CoreMeters{}
	c, err := m.Instrument(sdkcore.InstrumentDesc{
		ScopeName:  "test",
		ScopeAttrs: []byte(`{"lib":"x"}`),
		Kind:       sdkcore.InstrumentCounter,
		Number:     sdkcore.NumberI64,
		Name:       "c",
	})
	if err != nil {
		t.Fatal(err)
	}
	span := make([]byte, sdkcore.SpanContextLen)
	span[0], span[16], span[24] = 1, 1, 1
	c.RecordI64(1, []byte(`{"a":1}`), span)
	c.RecordI64(1, nil, nil)

	h, err := m.Instrument(sdkcore.InstrumentDesc{
		ScopeName:  "test",
		Kind:       sdkcore.InstrumentHistogram,
		Number:     sdkcore.NumberF64,
		Name:       "h",
		Unit:       "s",
		Boundaries: []float64{0.1, 1},
	})
	if err != nil {
		t.Fatal(err)
	}
	h.RecordF64(0.5, nil, nil)

	if _, err := m.Instrument(sdkcore.InstrumentDesc{ScopeName: "test", Kind: 99, Name: "x"}); err == nil {
		t.Error("an unknown instrument kind was accepted")
	}
}
