package encore_test

import (
	"context"
	"os"
	"slices"
	"testing"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"
	"go.opentelemetry.io/otel/trace/noop"

	encore "sdk.encore.dev/v2"
	"sdk.encore.dev/v2/tracing"
)

// sayOTelGlobals says whether OpenTelemetry's global tracer provider is
// Encore's and records, and whether its global propagator propagates the
// trace context.
func sayOTelGlobals() {
	_, encores := otel.GetTracerProvider().(*tracing.Provider)
	_, span := otel.Tracer("app").Start(context.Background(), "s")
	span.End()
	propagates := slices.Contains(otel.GetTextMapPropagator().Fields(), "traceparent")
	say("encores=%v records=%v propagates=%v", encores, span.SpanContext().IsValid(), propagates)
}

// Start makes Encore's tracer provider and propagator OpenTelemetry's
// globals: what reads them records through Encore.
func TestStartRegistersEncoresOTelGlobals(t *testing.T) {
	if inChild() {
		sayOTelGlobals()
		encore.Start(encore.WithoutLogging(), encore.WithoutSubscriptions())
		sayOTelGlobals()
		// Again changes nothing.
		encore.Start(encore.WithoutLogging(), encore.WithoutSubscriptions())
		sayOTelGlobals()
		os.Exit(0)
	}
	c := startChild(t, freeAddr(t))
	c.expect("encores=false records=false propagates=false")
	c.expect("encores=true records=true propagates=true")
	c.expect("encores=true records=true propagates=true")
	if _, code := c.exit(); code != 0 {
		t.Fatalf("child exited %d; stderr:\n%s", code, c.stderr.String())
	}
}

// An app that registered its own before Start keeps them.
func TestStartKeepsTheAppsOTelGlobals(t *testing.T) {
	if inChild() {
		var own trace.TracerProvider = noop.NewTracerProvider()
		otel.SetTracerProvider(own)
		otel.SetTextMapPropagator(propagation.Baggage{})
		encore.Start(encore.WithoutLogging(), encore.WithoutSubscriptions())
		say("provider=%v fields=%v", otel.GetTracerProvider() == own, otel.GetTextMapPropagator().Fields())
		os.Exit(0)
	}
	c := startChild(t, freeAddr(t))
	c.expect("provider=true fields=[baggage]")
	if _, code := c.exit(); code != 0 {
		t.Fatalf("child exited %d; stderr:\n%s", code, c.stderr.String())
	}
}

// WithoutTracing leaves OpenTelemetry's globals alone.
func TestStartWithoutTracingRegistersNoOTelGlobals(t *testing.T) {
	if inChild() {
		encore.Start(encore.WithoutLogging(), encore.WithoutTracing(), encore.WithoutSubscriptions())
		sayOTelGlobals()
		os.Exit(0)
	}
	c := startChild(t, freeAddr(t))
	c.expect("encores=false records=false propagates=false")
	if _, code := c.exit(); code != 0 {
		t.Fatalf("child exited %d; stderr:\n%s", code, c.stderr.String())
	}
}
