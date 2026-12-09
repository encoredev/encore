package pubsub

import (
	"context"
	"maps"
	"testing"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

func TestHandlerSpansParentOnTheDelivery(t *testing.T) {
	rec := tracingtest.Install(t)
	tid, _ := trace.TraceIDFromHex("0102030405060708090a0b0c0d0e0f10")
	sid, _ := trace.SpanIDFromHex("1112131415161718")
	delivery := trace.NewSpanContext(trace.SpanContextConfig{
		TraceID: tid, SpanID: sid, TraceFlags: trace.FlagsSampled, Remote: true,
	})

	ctx, _ := handlerContext(delivery, nil)
	_, span := otel.Tracer("test").Start(ctx, "handle")
	span.End()

	s := rec.Find(t, "handle")
	if s.TraceID != tid || s.ParentSpanID != sid {
		t.Fatalf("handler span %+v is not a child of the delivery", s)
	}
}

// The handler's spans carry the delivery's tracestate, the propagation mark
// the runtime gives it included, so the calls the handler makes send it on.
func TestHandlerSpansCarryTheDeliveryTraceState(t *testing.T) {
	tracingtest.Install(t)
	tid, _ := trace.TraceIDFromHex("0102030405060708090a0b0c0d0e0f10")
	sid, _ := trace.SpanIDFromHex("1112131415161718")
	ts, err := trace.ParseTraceState("encore=r")
	if err != nil {
		t.Fatal(err)
	}
	delivery := trace.NewSpanContext(trace.SpanContextConfig{
		TraceID: tid, SpanID: sid, TraceFlags: trace.FlagsSampled, Remote: true, TraceState: ts,
	})

	hctx, _ := handlerContext(delivery, nil)
	_, span := otel.Tracer("test").Start(hctx, "handle")
	defer span.End()
	if got := span.SpanContext().TraceState().Get("encore"); got != "r" {
		t.Fatalf("the handler's span has encore=%q, want r", got)
	}
}

// A handler's context is canceled when the graceful shutdown's time to drain
// is over: it derives from the shutdown's drain context.
func TestHandlersRunWithTheShutdownDrainContext(t *testing.T) {
	ctx, _ := handlerContext(trace.SpanContext{}, nil)
	if ctx.Done() != sdkcore.ShutdownDrainContext().Done() {
		t.Error("a handler's context does not end with the shutdown's drain context")
	}
}

var (
	msgTenant = reqctx.NewField[string]("msg-tenant", reqctx.FieldConfig{PubSub: true})
	msgLocal  = reqctx.NewField[string]("msg-local", reqctx.FieldConfig{})
)

// Request Context travels from the publisher's context to the handler's,
// out of the attributes the handler sees: every field is handed to the SDK
// runtime, which publishes the message with those declared with PubSub.
func TestMessagesCarryRequestContext(t *testing.T) {
	var sent map[string]string
	var sentKey string
	prev := publish
	publish = func(_ []byte, _ string, _ []byte, attrs map[string]string, orderingKey string) (string, error) {
		sent, sentKey = attrs, orderingKey
		return "id", nil
	}
	t.Cleanup(func() { publish = prev })

	ctx := msgTenant.With(context.Background(), "acme")
	ctx = msgLocal.With(ctx, "x")
	given := Attributes{"source": "web", "encore_ctx_forged": "x"}
	if _, err := NewTopic[string]("events", TopicConfig{}).Publish(ctx, "hi", given); err != nil {
		t.Fatal(err)
	}
	want := map[string]string{"source": "web", "encore_ctx_msg-tenant": "ImFjbWUi", "encore_ctx_msg-local": "Ingi", ContentTypeAttribute: "application/json"}
	if !maps.Equal(sent, want) {
		t.Errorf("published attributes %v, want %v", sent, want)
	}
	if len(given) != 2 {
		t.Errorf("Publish changed the caller's attributes: %v", given)
	}

	if _, err := NewOrderedTopic[string]("changes", TopicConfig{}).Publish(context.Background(), "hi", "k"); err != nil {
		t.Fatal(err)
	}
	if want := (map[string]string{ContentTypeAttribute: "application/json"}); !maps.Equal(sent, want) || sentKey != "k" {
		t.Errorf("published attributes %v and ordering key %q, want %v and %q", sent, sentKey, want, "k")
	}

	hctx, attrs := handlerContext(trace.SpanContext{}, map[string]string{"source": "web", "encore_ctx_msg-tenant": "ImFjbWUi"})
	if got, ok := msgTenant.Get(hctx); !ok || got != "acme" {
		t.Errorf("the handler's context has tenant %q, %v", got, ok)
	}
	if want := (map[string]string{"source": "web"}); !maps.Equal(attrs, want) {
		t.Errorf("the handler's attributes are %v, want %v", attrs, want)
	}
}
