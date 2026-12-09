package metrics

import (
	"bytes"
	"context"
	"testing"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/tracing"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

func TestNativeAndOTelMetricsShareActiveSpanContext(t *testing.T) {
	m := installFake(t)
	tracingtest.Install(t)
	native := NewCounter[uint64]("native")
	explicit, err := metricsProvider().Meter("explicit").Int64Counter("explicit")
	if err != nil {
		t.Fatal(err)
	}
	ctx, span := tracing.Start(context.Background(), "native")
	defer span.End()
	contexts := []context.Context{ctx}
	ctx, other := tracing.TracerProvider().Tracer("explicit").Start(ctx, "explicit")
	defer other.End()
	contexts = append(contexts, ctx)
	for _, ctx := range contexts {
		native.Increment(ctx)
		explicit.Add(ctx, 2)
		records := m.take()
		if len(records) != 2 {
			t.Fatalf("records %+v", records)
		}
		for _, r := range records {
			if !bytes.Equal(r.span, sdkcore.SpanParent(ctx)) {
				t.Errorf("%s parent %x, want %x", r.inst, r.span, sdkcore.SpanParent(ctx))
			}
		}
		if records[0].inst != "svc.native" || records[1].inst != "explicit" || records[0].value != 1 || records[1].value != 2 {
			t.Errorf("records %+v", records)
		}
	}
}
