package tracing

import (
	"context"
	"fmt"
	"go.opentelemetry.io/otel/attribute"
	"sync"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"
	"go.opentelemetry.io/otel/trace/embedded"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/tracing/internal/testhook"
)

// TracerProvider returns Encore's OpenTelemetry TracerProvider, which records
// spans into the Encore runtime's telemetry pipeline. sdk.encore.dev/v2.Run
// and sdk.encore.dev/v2.Start register it as OpenTelemetry's global one when
// the app has registered none, so OpenTelemetry spans are exported alongside
// Encore spans. An app that opts out of that passes it to instrumentation
// libraries or registers it itself with otel.SetTracerProvider.
func TracerProvider() *Provider {
	if p, _ := testhook.Provider.Load().(*Provider); p != nil {
		return p
	}
	return tracerProvider()
}

var tracerProvider = sync.OnceValue(func() *Provider {
	return newProvider(sdkcore.CoreTelemetry{})
})

// Propagator returns Encore's composite TextMapPropagator, combining W3C Trace
// Context with Encore Request Context extraction (see
// sdk.encore.dev/v2/reqctx). As the global propagator, it has instrumented
// servers (such as otelhttp) extract both trace and Request Context.
// sdk.encore.dev/v2.Run and sdk.encore.dev/v2.Start register it as the global
// one when the app has registered none; an app that opts out of that
// registers it itself:
//
//	otel.SetTextMapPropagator(tracing.Propagator())
//
// On injection, Propagator writes only W3C Trace Context so outgoing calls to
// third parties never leak internal Request Context headers. Outgoing Request
// Context propagation to Encore services is handled by
// sdk.encore.dev/v2/clients.Transport.
func Propagator() propagation.TextMapPropagator {
	return propagation.NewCompositeTextMapPropagator(propagation.TraceContext{}, reqfields.Propagator{})
}

// Provider implements [trace.TracerProvider] on top of the Encore runtime's
// telemetry pipeline, which assigns trace/span IDs and timestamps.
type Provider struct {
	embedded.TracerProvider

	backend sdkcore.Telemetry
	tracers sync.Map // scope -> *tracer
}

var _ trace.TracerProvider = (*Provider)(nil)

// newProvider creates a Provider backed by backend.
func newProvider(backend sdkcore.Telemetry) *Provider {
	return &Provider{backend: backend}
}

func init() {
	testhook.NewProvider = func(backend sdkcore.Telemetry) any { return newProvider(backend) }
}

// Tracer returns a [trace.Tracer] for the given instrumentation scope name and
// version, reusing the same instance for identical scopes.
func (p *Provider) Tracer(name string, opts ...trace.TracerOption) trace.Tracer {
	cfg := trace.NewTracerConfig(opts...)
	sc := scope{name: name, version: cfg.InstrumentationVersion()}
	if t, ok := p.tracers.Load(sc); ok {
		return t.(*tracer)
	}
	t, _ := p.tracers.LoadOrStore(sc, &tracer{provider: p, scope: sc})
	return t.(*tracer)
}

// tracer starts spans in the runtime's telemetry pipeline.
type tracer struct {
	embedded.Tracer

	provider *Provider
	scope    scope
}

var _ trace.Tracer = (*tracer)(nil)

// Start creates a span as a child of the span in ctx (unless WithNewRoot is
// set) and returns the updated context and span. Any Request Context fields
// configured with Trace are attached as default span attributes that explicit
// span attributes may override.
func (t *tracer) Start(ctx context.Context, name string, opts ...trace.SpanStartOption) (context.Context, trace.Span) {
	cfg := trace.NewSpanStartConfig(opts...)
	var parent trace.SpanContext
	if !cfg.NewRoot() {
		parent = trace.SpanContextFromContext(ctx)
	}
	var parentBytes []byte
	var parentSpanID trace.SpanID
	var tracestate string
	if parent.IsValid() {
		b := ctxBytes(parent)
		parentBytes = b[:]
		parentSpanID = parent.SpanID()
		tracestate = parent.TraceState().String()
	}
	var startUnix uint64
	if ts := cfg.Timestamp(); !ts.IsZero() {
		startUnix = unixNanos(ts)
	}
	kind := packedKind(cfg.SpanKind())
	attrs, links := cfg.Attributes(), cfg.Links()
	if recorded := reqfields.SpanAttributes(ctx); len(recorded) > 0 {
		attrs = append(recorded, attrs...)
	}

	start, err := t.provider.backend.SpanStart(name, kind, parentBytes, tracestate, startUnix, encodeStart(t.scope, startAttrs(attrs, parent.IsValid()), nil))
	if err != nil {
		otel.Handle(fmt.Errorf("encore: failed to start span %q: %w", name, err))
		// Keep propagating the parent span context via a non-recording span.
		return ctx, trace.SpanFromContext(trace.ContextWithSpanContext(ctx, parent))
	}
	s := newSpan(t.provider, t.scope, start, name, kind, parentSpanID, attrs, links)
	return trace.ContextWithSpan(ctx, s), s
}

func packedKind(k trace.SpanKind) uint8 {
	switch k {
	case trace.SpanKindServer:
		return kindServer
	case trace.SpanKindClient:
		return kindClient
	case trace.SpanKindProducer:
		return kindProducer
	case trace.SpanKindConsumer:
		return kindConsumer
	default:
		return kindInternal
	}
}

// rootEndpointKey is the attribute the runtime picks a new trace's sampling
// rule by, the endpoint the span roots it for.
const rootEndpointKey = "encore.endpoint.name"

// startAttrs are the attributes a span's start hands the runtime: all it
// reads of them is the endpoint of a span that roots a trace, to decide
// whether the trace is sampled. The rest, and the links, go with the span's
// end, so they cross once.
func startAttrs(attrs []attribute.KeyValue, hasParent bool) []attribute.KeyValue {
	if hasParent {
		return nil
	}
	for i, a := range attrs {
		if a.Key == rootEndpointKey {
			return attrs[i : i+1]
		}
	}
	return nil
}
