// Package clientspan supplies the tracing policy for internal service calls.
package clientspan

import (
	"context"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/tracing"
)

// Start starts a CLIENT span for an internal request without explicit trace
// headers. With no valid sampled parent it leaves propagation unchanged.
func Start(ctx context.Context, name string, attrs ...attribute.KeyValue) (context.Context, trace.Span) {
	parent := trace.SpanContextFromContext(ctx)
	if !parent.IsValid() || !parent.IsSampled() {
		return ctx, nil
	}
	// Don't record Request Context headers as attributes of client spans.
	_, span := tracing.TracerProvider().Tracer(sdkcore.SDKScope).Start(reqfields.Without(ctx), name,
		trace.WithSpanKind(trace.SpanKindClient), trace.WithAttributes(attrs...))
	if !span.IsRecording() {
		return ctx, nil
	}
	return trace.ContextWithSpan(ctx, span), span
}

type rpcKey struct{}

type RPCHooks struct {
	Start         func(context.Context) context.Context
	TransportFail func(error)
}

// WithRPC selects RPC tracing instead of HTTP tracing. The RPC owns completion
// except when the transport fails without a response.
func WithRPC(ctx context.Context, hooks RPCHooks) context.Context {
	return context.WithValue(ctx, rpcKey{}, hooks)
}

func RPC(ctx context.Context) RPCHooks {
	hooks, _ := ctx.Value(rpcKey{}).(RPCHooks)
	return hooks
}
