package encore

import (
	"sync"

	"go.opentelemetry.io/otel"

	"sdk.encore.dev/v2/tracing"
)

// The OpenTelemetry API's own globals, read as the package initializes:
// before a main can have registered any.
var (
	otelDefaultTracerProvider = otel.GetTracerProvider()
	otelDefaultPropagator     = otel.GetTextMapPropagator()
	otelGlobals               sync.Once
)

// installOTelGlobals registers Encore's tracer provider and propagator as
// OpenTelemetry's globals, once, each only where the app has registered none
// of its own: instrumentation that reads the globals then records through
// Encore, and an app with its own OpenTelemetry setup keeps it.
func installOTelGlobals() {
	otelGlobals.Do(func() {
		if otel.GetTracerProvider() == otelDefaultTracerProvider {
			otel.SetTracerProvider(tracing.TracerProvider())
		}
		if otel.GetTextMapPropagator() == otelDefaultPropagator {
			otel.SetTextMapPropagator(tracing.Propagator())
		}
	})
}
