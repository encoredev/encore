package tracing_test

import (
	"context"
	"errors"
	"testing"
	"time"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/tracing/tracingtest"
)

func remoteParent(t *testing.T) trace.SpanContext {
	t.Helper()
	tid, _ := trace.TraceIDFromHex("0102030405060708090a0b0c0d0e0f10")
	sid, _ := trace.SpanIDFromHex("1112131415161718")
	ts, err := trace.ParseTraceState("k=v")
	if err != nil {
		t.Fatal(err)
	}
	return trace.NewSpanContext(trace.SpanContextConfig{
		TraceID: tid, SpanID: sid, TraceFlags: trace.FlagsSampled, TraceState: ts, Remote: true,
	})
}

func TestStartContinuesTheParent(t *testing.T) {
	rec := tracingtest.Install(t)
	parent := remoteParent(t)
	ctx := trace.ContextWithRemoteSpanContext(context.Background(), parent)

	ctx, span := otel.Tracer("test").Start(ctx, "op",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attribute.String("a", "x")))
	if trace.SpanFromContext(ctx) != span {
		t.Fatal("returned context does not carry the span")
	}
	sc := span.SpanContext()
	if sc.TraceID() != parent.TraceID() || sc.SpanID() == parent.SpanID() || !sc.IsSampled() {
		t.Fatalf("span context %v does not continue %v", sc, parent)
	}
	if sc.TraceState().String() != "k=v" {
		t.Errorf("tracestate %q", sc.TraceState())
	}
	started := rec.Started()
	if len(started) != 1 || started[0].Kind != 2 || started[0].Tracestate != "k=v" || len(started[0].Parent) != 25 {
		t.Fatalf("started %+v", started)
	}
	if !span.IsRecording() {
		t.Fatal("span not recording")
	}
	span.End()
	if span.IsRecording() {
		t.Fatal("ended span recording")
	}

	s := rec.Find(t, "op")
	if s.Kind != trace.SpanKindClient || s.ParentSpanID != parent.SpanID() || s.SpanID != sc.SpanID() {
		t.Errorf("span %+v", s)
	}
	if v, _ := s.Attr("a"); v.AsString() != "x" {
		t.Errorf("attr a = %v", v)
	}
	if s.Tracestate != "k=v" {
		t.Errorf("tracestate %q", s.Tracestate)
	}
}

func TestNewRootIgnoresTheParent(t *testing.T) {
	rec := tracingtest.Install(t)
	ctx := trace.ContextWithRemoteSpanContext(context.Background(), remoteParent(t))
	_, span := otel.Tracer("test").Start(ctx, "root", trace.WithNewRoot())
	span.End()
	s := rec.Find(t, "root")
	if s.ParentSpanID.IsValid() || s.TraceID == remoteParent(t).TraceID() {
		t.Fatalf("root span %+v has a parent", s)
	}
	if s.Kind != trace.SpanKindInternal {
		t.Errorf("kind %v", s.Kind)
	}
}

func TestEndIsIdempotentAndFreezesTheSpan(t *testing.T) {
	rec := tracingtest.Install(t)
	_, span := otel.Tracer("test").Start(context.Background(), "op")
	span.End()
	span.SetAttributes(attribute.String("late", "x"))
	span.SetName("renamed")
	span.End()
	spans := rec.Spans()
	if len(spans) != 1 {
		t.Fatalf("%d spans ended, want 1", len(spans))
	}
	if _, ok := spans[0].Attr("late"); ok || spans[0].Name != "op" {
		t.Fatalf("ended span changed: %+v", spans[0])
	}
}

func TestSpanData(t *testing.T) {
	rec := tracingtest.Install(t)
	start := time.Unix(1_700_000_000, 0)
	_, span := otel.Tracer("test").Start(context.Background(), "op", trace.WithTimestamp(start))
	span.SetAttributes(attribute.Int("n", 1), attribute.String("s", "a"))
	span.SetAttributes(attribute.Int("n", 2))
	span.SetName("renamed")
	span.AddEvent("ev", trace.WithTimestamp(start.Add(time.Second)), trace.WithAttributes(attribute.Bool("b", true)))
	span.RecordError(errors.New("boom"))
	span.AddLink(trace.Link{SpanContext: remoteParent(t), Attributes: []attribute.KeyValue{attribute.Int("l", 3)}})
	span.SetStatus(codes.Error, "failed")
	span.End(trace.WithTimestamp(start.Add(2 * time.Second)))

	s := rec.Find(t, "renamed")
	if len(s.Attrs) != 2 || s.Attrs[0].Key != "n" || s.Attrs[0].Value.AsInt64() != 2 {
		t.Errorf("attrs %v, want n replaced in place", s.Attrs)
	}
	if s.StartUnixNanos != uint64(start.UnixNano()) || s.EndUnixNanos != uint64(start.Add(2*time.Second).UnixNano()) {
		t.Errorf("start %d end %d", s.StartUnixNanos, s.EndUnixNanos)
	}
	if len(s.Events) != 2 || s.Events[0].Name != "ev" || s.Events[0].TimeUnixNanos != uint64(start.Add(time.Second).UnixNano()) {
		t.Fatalf("events %+v", s.Events)
	}
	exc := s.Events[1]
	if exc.Name != "exception" || len(exc.Attrs) != 2 ||
		exc.Attrs[0].Value.AsString() != "*errors.errorString" || exc.Attrs[1].Value.AsString() != "boom" {
		t.Errorf("exception event %+v", exc)
	}
	if len(s.Links) != 1 || s.Links[0].SpanID != remoteParent(t).SpanID() || s.Links[0].Tracestate != "k=v" {
		t.Errorf("links %+v", s.Links)
	}
	if s.StatusCode != codes.Error || s.StatusMessage != "failed" {
		t.Errorf("status %v %q", s.StatusCode, s.StatusMessage)
	}
}

func TestStatusOkIsFinal(t *testing.T) {
	rec := tracingtest.Install(t)
	_, span := otel.Tracer("test").Start(context.Background(), "op")
	span.SetStatus(codes.Ok, "ignored")
	span.SetStatus(codes.Error, "late")
	span.SetStatus(codes.Unset, "")
	span.End()
	s := rec.Find(t, "op")
	if s.StatusCode != codes.Ok || s.StatusMessage != "" {
		t.Fatalf("status %v %q", s.StatusCode, s.StatusMessage)
	}
}

func TestSpanTracerProvider(t *testing.T) {
	tracingtest.Install(t)
	_, span := otel.Tracer("test").Start(context.Background(), "op")
	defer span.End()
	if span.TracerProvider() == nil {
		t.Fatal("no provider")
	}
	_, child := span.TracerProvider().Tracer("other").Start(trace.ContextWithSpan(context.Background(), span), "child")
	defer child.End()
	if child.SpanContext().TraceID() != span.SpanContext().TraceID() {
		t.Fatal("child of the span's provider is not in its trace")
	}
}

func TestSpansCarryTheTracerScope(t *testing.T) {
	rec := tracingtest.Install(t)
	lib := otel.GetTracerProvider().Tracer("lib", trace.WithInstrumentationVersion("1.2.3"))
	if otel.GetTracerProvider().Tracer("lib", trace.WithInstrumentationVersion("1.2.3")) != lib {
		t.Fatal("same scope, different tracer")
	}
	if otel.GetTracerProvider().Tracer("lib") == lib {
		t.Fatal("different version, same tracer")
	}
	_, span := lib.Start(context.Background(), "op")
	span.End()
	if st := rec.Started(); len(st) != 1 || st[0].ScopeName != "lib" || st[0].ScopeVersion != "1.2.3" {
		t.Fatalf("started %+v", st)
	}
	if s := rec.Find(t, "op"); s.ScopeName != "lib" || s.ScopeVersion != "1.2.3" {
		t.Fatalf("scope %q %q", s.ScopeName, s.ScopeVersion)
	}
}

func unsampled(t *testing.T) trace.SpanContext {
	t.Helper()
	return remoteParent(t).WithTraceFlags(0)
}

// The test recorder keeps completed spans for inspection even when their
// sampling flags make IsRecording report false.
func TestUnsampledParentIsNotRecording(t *testing.T) {
	rec := tracingtest.Install(t)
	parent := unsampled(t)
	ctx := trace.ContextWithRemoteSpanContext(context.Background(), parent)
	ctx, span := otel.Tracer("test").Start(ctx, "op",
		trace.WithAttributes(attribute.String("a", "x")),
		trace.WithLinks(trace.Link{SpanContext: parent}))
	if span.IsRecording() {
		t.Fatal("span under an unsampled parent is recording")
	}
	sc := span.SpanContext()
	if sc.TraceID() != parent.TraceID() || sc.SpanID() == parent.SpanID() || !sc.SpanID().IsValid() || sc.IsSampled() {
		t.Fatalf("span context %v does not continue %v unsampled", sc, parent)
	}
	// The attributes and links cross with the span's end, not its start.
	st := rec.Started()
	if len(st) != 1 || st[0].Parent[24] != 0 || len(st[0].Attrs) != 0 || len(st[0].Links) != 0 {
		t.Fatalf("started %+v", st)
	}
	_, child := otel.Tracer("test").Start(ctx, "child")
	if child.SpanContext().TraceID() != parent.TraceID() || child.SpanContext().IsSampled() || child.IsRecording() {
		t.Fatalf("child %v", child.SpanContext())
	}
	if st := rec.Started(); st[1].Parent[24] != 0 {
		t.Fatalf("child started with flags %x", st[1].Parent[24])
	}
	child.End()
	span.End()
	if spans := rec.Spans(); len(spans) != 2 {
		t.Fatalf("ended %+v", spans)
	}
}

func TestUnsampledRootIsNotRecording(t *testing.T) {
	rec := tracingtest.Install(t)
	rec.SetRootFlags(0)
	_, span := otel.Tracer("test").Start(context.Background(), "root")
	if span.IsRecording() || span.SpanContext().IsSampled() {
		t.Fatal("unsampled root is recording")
	}
	span.End()
	if spans := rec.Spans(); len(spans) != 1 {
		t.Fatalf("ended %+v", spans)
	}
}

func TestSampledParentRecords(t *testing.T) {
	rec := tracingtest.Install(t)
	ctx := trace.ContextWithRemoteSpanContext(context.Background(), remoteParent(t))
	_, span := otel.Tracer("test").Start(ctx, "op", trace.WithAttributes(attribute.String("a", "x")))
	if !span.IsRecording() {
		t.Fatal("not recording")
	}
	span.End()
	if v, _ := rec.Find(t, "op").Attr("a"); v.AsString() != "x" {
		t.Fatalf("attr a = %v", v)
	}
}

// A span's start hands the runtime only what it decides sampling by: the
// endpoint of a span that roots a trace. Its attributes cross with its end.
func TestAStartCarriesOnlyTheEndpointOfARoot(t *testing.T) {
	rec := tracingtest.Install(t)
	endpoint := attribute.String("encore.endpoint.name", "Get")
	ctx, root := otel.Tracer("test").Start(context.Background(), "root",
		trace.WithAttributes(attribute.String("a", "x"), endpoint))
	_, child := otel.Tracer("test").Start(ctx, "child", trace.WithAttributes(endpoint))
	child.End()
	root.End()

	st := rec.Started()
	if len(st) != 2 || len(st[0].Attrs) != 1 || st[0].Attrs[0] != endpoint || len(st[1].Attrs) != 0 {
		t.Fatalf("started %+v", st)
	}
	for _, s := range rec.Spans() {
		if s.Name == "root" && len(s.Attrs) != 2 {
			t.Errorf("root ended with %v", s.Attrs)
		}
	}
}
