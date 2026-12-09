package tracing

import (
	"context"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"
	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// Start starts a child of the span in ctx. Pass the returned context to
// nested work, infrastructure calls and slog's context methods. End the
// span when the work finishes, usually with defer span.End().
// It uses Encore's provider, independently of OpenTelemetry globals.
func Start(ctx context.Context, name string) (context.Context, *Span) {
	ctx, s := TracerProvider().Tracer(sdkcore.SDKScope).Start(ctx, name)
	return ctx, &Span{span: s}
}

// Span records an operation in Encore's telemetry pipeline. Its zero value
// records nothing. Methods are safe for concurrent use.
type Span struct{ span trace.Span }

// End finishes the span. Repeated calls have no effect.
func (s *Span) End() {
	if s.span != nil {
		s.span.End()
	}
}

// SetAttributes sets attributes, replacing any with the same key.
// Use bounded keys; put request-specific values in attributes, not span names.
func (s *Span) SetAttributes(attrs ...Attribute) {
	if s.span == nil {
		return
	}
	kvs := make([]attribute.KeyValue, len(attrs))
	for i, a := range attrs {
		kvs[i] = a.kv
	}
	s.span.SetAttributes(kvs...)
}

// RecordError records an exception and marks the span as an error.
// A nil error has no effect.
func (s *Span) RecordError(err error) {
	if s.span == nil || err == nil {
		return
	}
	s.span.RecordError(err)
	s.span.SetStatus(codes.Error, err.Error())
}

// Attribute is a typed span attribute. Its zero value is ignored.
type Attribute struct{ kv attribute.KeyValue }

// String returns a string attribute.
func String(key, value string) Attribute { return Attribute{attribute.String(key, value)} }

// Bool returns a boolean attribute.
func Bool(key string, value bool) Attribute { return Attribute{attribute.Bool(key, value)} }

// Int returns an integer attribute.
func Int(key string, value int) Attribute { return Attribute{attribute.Int(key, value)} }

// Int64 returns a 64-bit integer attribute.
func Int64(key string, value int64) Attribute { return Attribute{attribute.Int64(key, value)} }

// Float64 returns a floating-point attribute.
func Float64(key string, value float64) Attribute { return Attribute{attribute.Float64(key, value)} }
