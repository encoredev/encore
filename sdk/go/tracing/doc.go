// Package tracing records spans through Encore's telemetry pipeline.
//
// Start an operation with [Start], pass its context to nested work, and
// defer [Span.End]. [Span.SetAttributes] records typed attributes;
// [Span.RecordError] records an exception and an error status:
//
//	ctx, span := tracing.Start(ctx, "place_order")
//	defer span.End()
//	span.SetAttributes(tracing.String("order.id", id))
//	if err := save(ctx); err != nil {
//		span.RecordError(err)
//		return err
//	}
//
// [Middleware] traces incoming net/http requests, extracting W3C trace
// context and Encore Request Context (sdk.encore.dev/v2/reqctx), and names
// each request's span after the net/http.ServeMux pattern it matched.
// sdk.encore.dev/v2.Run wraps the handler it serves with it; a main that
// serves otherwise wraps its router once:
//
//	srv := &http.Server{Handler: tracing.Middleware(mux)}
//
// With another router, name the span from its middleware with [SetRoute].
// Use net/http.ResponseController for optional writer operations; see the
// [Middleware] contract in sdk/go/README.md.
//
// Infrastructure spans inherit the span in the context they receive.
// slog.InfoContext and slog.ErrorContext carry its trace and span IDs through
// the Encore log handler (sdk.encore.dev/v2/env.NewLogHandler), which
// sdk.encore.dev/v2.Run and sdk.encore.dev/v2.Start make slog's default.
// Metrics use sdk.encore.dev/v2/metrics; neither requires OpenTelemetry setup.
//
// # OpenTelemetry interoperability
//
// sdk.encore.dev/v2.Run and sdk.encore.dev/v2.Start register
// [TracerProvider] and [Propagator] as OpenTelemetry's global tracer provider
// and propagator, so spans started through the OpenTelemetry API, by the app
// or by an instrumentation library such as otelhttp, are recorded in the
// app's traces. Each is registered only when the app has registered none by
// then, and neither with sdk.encore.dev/v2.WithoutTracing. Encore registers
// no other OpenTelemetry global.
//
// An app with a global tracer provider or propagator of its own passes
// Encore's to instrumentation options instead:
//
//	otelhttp.WithTracerProvider(tracing.TracerProvider())
//	otelhttp.WithPropagators(tracing.Propagator())
//
// Native and OpenTelemetry spans share the same context and can nest in
// either direction. Do not wrap a handler in both Middleware and otelhttp.
// Propagator injects trace context only; Encore service transports handle
// Request Context forwarding to the app's services.
package tracing
