package testscope

import (
	"bytes"
	"context"
	"errors"
	"strings"
	"testing"

	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/reqfields"
)

// The scope a call belongs to: the one on its context, or else the one
// running; with several running, none can be told apart.
func TestACallBelongsToTheTestOfItsContextOrTheOneRunning(t *testing.T) {
	if s, err := Lookup(context.Background()); s != nil || err != nil {
		t.Fatalf("with no test running: %v, %v", s, err)
	}

	a := adopt("a", nil)
	t.Cleanup(func() { a.close() })
	if s, err := Lookup(context.Background()); s != a || err != nil {
		t.Errorf("with one test running: %v, %v", s, err)
	}

	b := adopt("b", nil)
	if s, err := Lookup(With(context.Background(), b)); s != b || err != nil {
		t.Errorf("with b's context: %v, %v", s, err)
	}
	if _, err := Lookup(context.Background()); !errors.Is(err, ErrAmbiguous) {
		t.Errorf("with two running and no test's context: %v", err)
	}

	// Ended, it is no longer running, and its resources are gone.
	if !b.close() || b.close() {
		t.Error("b ended other than once")
	}
	if s, err := Lookup(context.Background()); s != a || err != nil {
		t.Errorf("once b ended: %v, %v", s, err)
	}
	if _, err := b.Postgres("db"); err == nil {
		t.Error("an ended test opened a database")
	}
}

// A goroutine that outlives its test keeps the test's context: its calls
// fail, rather than use the process's instances.
func TestAnEndedTestsContextStaysItsTests(t *testing.T) {
	s := adopt("ended", nil)
	ctx := With(context.Background(), s)
	s.close()
	if active.Load() != 0 {
		t.Skip("another test is running")
	}
	got, err := Lookup(ctx)
	if got != s || err != nil {
		t.Fatalf("the ended test's context: %v, %v", got, err)
	}
	if _, err := got.Postgres("db"); err == nil {
		t.Error("an ended test opened a database")
	}
	if got, err := Lookup(context.Background()); got != nil || err != nil {
		t.Errorf("no test's context, none running: %v, %v", got, err)
	}
}

func TestOverridesAreRestored(t *testing.T) {
	if _, ok := Secret("key"); ok {
		t.Fatal("a secret is overridden before any test set it")
	}
	restore := SetSecret("key", "one")
	inner := SetSecret("key", "two")
	if v, _ := Secret("key"); v != "two" {
		t.Errorf("secret = %q, want two", v)
	}
	inner()
	if v, _ := Secret("key"); v != "one" {
		t.Errorf("secret = %q once restored, want one", v)
	}
	restore()
	if _, ok := Secret("key"); ok {
		t.Error("the secret is still overridden")
	}

	restore = SetConfig("limits", 5)
	if v, ok := Config("limits"); !ok || v != 5 {
		t.Errorf("config = %v, %v", v, ok)
	}
	restore()
	if _, ok := Config("limits"); ok {
		t.Error("the config is still overridden")
	}
}

// carried is what a system test carries: its id as the field's wire form,
// and a span.
func carried(id byte) *sdkcore.TestCarried {
	return &sdkcore.TestCarried{
		Field: "ImFiYyI",
		Span: trace.NewSpanContext(trace.SpanContextConfig{
			TraceID:    trace.TraceID{id},
			SpanID:     trace.SpanID{id},
			TraceFlags: trace.FlagsSampled,
			Remote:     true,
		}),
	}
}

// A system test's calls and messages carry the test where their context has
// none: its field, and its span for a context with no span.
func TestASystemTestIsAddedWhereTheContextHasNone(t *testing.T) {
	if active.Load() != 0 {
		t.Skip("another test is running")
	}
	bare := context.Background()
	if Outgoing(bare) != bare {
		t.Error("a context was changed with no test running")
	}

	// A test that is no system test carries nothing.
	plain := adopt("plain", nil)
	if ctx := With(bare, plain); Outgoing(ctx) != ctx {
		t.Error("a test that is no system test changed its context")
	}
	plain.close()

	s := adopt("s", carried(1))
	t.Cleanup(func() { s.close() })
	// The one test running is the test of a context that names none.
	for _, ctx := range []context.Context{bare, With(bare, s)} {
		out := Outgoing(ctx)
		if v, _ := reqfields.From(out).Get(reqfields.TestField); v != "ImFiYyI" {
			t.Errorf("the field is %q, want the test's", v)
		}
		if got := trace.SpanContextFromContext(out); !got.Equal(s.Carried.Span) {
			t.Errorf("the span is %v, want the test's", got)
		}
	}

	// What the test's own code does with a resource is the test's too: the
	// parent its spans are recorded under is the test's span, with its id.
	parent := sdkcore.SpanParent(With(bare, s))
	tid := s.Carried.Span.TraceID()
	if len(parent) <= sdkcore.SpanContextLen || !bytes.Equal(parent[:16], tid[:]) {
		t.Errorf("a resource call's parent is %x, want the test's span and field", parent)
	} else if got := string(parent[sdkcore.SpanContextLen+1:]); got != "ImFiYyI" {
		t.Errorf("a resource call's parent carries %q, want the test's field", got)
	}

	// What the context holds already is kept.
	own := trace.NewSpanContext(trace.SpanContextConfig{TraceID: trace.TraceID{9}, SpanID: trace.SpanID{9}})
	ctx, err := reqfields.Set(trace.ContextWithSpanContext(bare, own), reqfields.TestField, "Im90aGVyIg")
	if err != nil {
		t.Fatal(err)
	}
	out := Outgoing(ctx)
	if v, _ := reqfields.From(out).Get(reqfields.TestField); v != "Im90aGVyIg" {
		t.Errorf("the context's own field became %q", v)
	}
	if got := trace.SpanContextFromContext(out); !got.Equal(own) {
		t.Errorf("the context's own span became %v", got)
	}

	// A context whose fields are as big as an app's may be carries the
	// test too: the field is Encore's, and not counted among them.
	full := With(bare, s)
	for _, name := range []string{"a", "b"} {
		if full, err = reqfields.Set(full, name, strings.Repeat("x", reqfields.MaxSize/2)); err != nil {
			t.Fatal(err)
		}
	}
	if v, _ := reqfields.From(Outgoing(full)).Get(reqfields.TestField); v != "ImFiYyI" {
		t.Errorf("a full context carries %q, want the test's field", v)
	}

	// A process that records no spans has none to continue.
	spanless, forget := Fake("spanless", &sdkcore.TestCarried{Field: "InNwIg"})
	out = Outgoing(With(bare, spanless))
	if v, _ := reqfields.From(out).Get(reqfields.TestField); v != "InNwIg" {
		t.Errorf("the field is %q, want the test's", v)
	}
	if trace.SpanContextFromContext(out).IsValid() {
		t.Error("a test without a span gave its context one")
	}

	// With several running, a call whose context names none panics, rather
	// than carry none. What is only recorded, as an operation's span, is
	// recorded as no test's.
	if r := recovered(func() { Outgoing(bare) }); !isErr(r, ErrAmbiguous) {
		t.Errorf("a context that names no test of several panicked with %v, want ErrAmbiguous", r)
	}
	if parent := sdkcore.SpanParent(bare); parent != nil {
		t.Errorf("an operation's parent, with no test told, is %x", parent)
	}
	forget()
}

// recovered is what f panicked with, nil if it returned.
func recovered(f func()) (r any) {
	defer func() { r = recover() }()
	f()
	return nil
}

// isErr says r is an error that is target.
func isErr(r any, target error) bool {
	err, ok := r.(error)
	return ok && errors.Is(err, target)
}

// What a system test publishes is sent, where another test's is recorded.
func TestASystemTestsMessagesAreNotRecorded(t *testing.T) {
	if active.Load() != 0 {
		t.Skip("another test is running")
	}
	bare := context.Background()
	plain := adopt("plain", nil)
	if s, err := Recorder(bare); s != plain || err != nil {
		t.Errorf("a test's message is recorded for %v, %v", s, err)
	}
	plain.close()

	a := adopt("a", carried(1))
	if s, err := Recorder(With(bare, a)); s != nil || err != nil {
		t.Errorf("a system test's message is recorded for %v, %v", s, err)
	}
	// Whichever test it is for. One that cannot be told is not recorded
	// either: Outgoing refuses to send it.
	b := adopt("b", carried(2))
	if s, err := Recorder(bare); s != nil || err != nil {
		t.Errorf("with several system tests running: %v, %v", s, err)
	}
	a.close()
	b.close()
	// Ended, its context is still a system test's.
	if s, err := Recorder(With(bare, a)); s != nil || err != nil {
		t.Errorf("an ended system test's message is recorded for %v, %v", s, err)
	}
}
