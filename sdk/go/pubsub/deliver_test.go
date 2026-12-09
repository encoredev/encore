package pubsub

import (
	"bytes"
	"context"
	"errors"
	"maps"
	"testing"
	"time"

	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testscope"
)

// A test hands a subscription's handler a message it published as a delivery
// would: decoded, with the Request Context it carries in the handler's
// context, and none of the test's own.
func TestATestDeliversAsADeliveryWould(t *testing.T) {
	type signup struct{ User string }
	var got Message[*signup]
	var gotTenant string
	var hadLocal bool
	signups := NewTopic[*signup]("test-signups", TopicConfig{})
	sub := NewSubscription(signups, "welcome", SubscriptionConfig[*signup]{
		Handler: func(ctx context.Context, msg Message[*signup]) error {
			got = msg
			gotTenant, _ = msgTenant.Get(ctx)
			_, hadLocal = msgLocal.Get(ctx)
			if msg.DeliveryAttempt == 1 {
				return errors.New("not yet")
			}
			return nil
		},
	})

	name, decode := testscope.TopicOf(signups)
	if name != "test-signups" {
		t.Errorf("the topic is named %q", name)
	}
	if v, err := decode([]byte(`{"User":"ada"}`)); err != nil || v.(*signup).User != "ada" {
		t.Errorf("decode = %v, %v", v, err)
	}

	topic, subName, deliver := testscope.SubscriptionOf(sub)
	if topic != "test-signups" || subName != "welcome" {
		t.Errorf("the subscription is %s/%s", topic, subName)
	}
	ctx := msgLocal.With(context.Background(), "the test's")
	at := time.Unix(1700000000, 0)
	msg := testscope.Message{
		ID:          "m1",
		Data:        []byte(`{"User":"ada"}`),
		Attributes:  map[string]string{"source": "web", "encore_ctx_msg-tenant": "ImFjbWUi"},
		PublishTime: at,
		Attempt:     1,
	}
	if err := deliver(ctx, msg); err == nil || err.Error() != "not yet" {
		t.Errorf("the first attempt returned %v", err)
	}
	msg.Attempt = 2
	if err := deliver(ctx, msg); err != nil {
		t.Fatal(err)
	}
	if got.ID != "m1" || got.Data.User != "ada" || got.DeliveryAttempt != 2 || !got.PublishTime.Equal(at) {
		t.Errorf("the handler was handed %+v", got)
	}
	if want := (Attributes{"source": "web"}); !maps.Equal(got.Attributes, want) {
		t.Errorf("the handler's attributes are %v, want %v", got.Attributes, want)
	}
	if gotTenant != "acme" || hadLocal {
		t.Errorf("the handler's context has tenant %q, and the test's field: %v", gotTenant, hadLocal)
	}

	// A message that does not decode is not handed over.
	got = Message[*signup]{}
	if err := deliver(ctx, testscope.Message{ID: "m2", Data: []byte("nope"), Attempt: 1}); err == nil || got.ID != "" {
		t.Errorf("a message that does not decode was handled: %v, %+v", err, got)
	}
}

// What a system test publishes is sent, as outside tests, and carries the
// test: its id in the field's attribute, under the test's span where the
// context has none.
func TestASystemTestsMessagesAreSentAndCarryTheTest(t *testing.T) {
	type sent struct {
		parent []byte
		attrs  map[string]string
	}
	var one []sent
	prev, prevBatch := publish, publishBatch
	publish = func(parent []byte, _ string, _ []byte, attrs map[string]string, _ string) (string, error) {
		one = append(one, sent{parent, attrs})
		return "id", nil
	}
	var batch []sent
	publishBatch = func(parent []byte, _ string, entries []sdkcore.PublishEntry) ([]string, []error, error) {
		for _, e := range entries {
			batch = append(batch, sent{parent, e.Attrs})
		}
		return make([]string, len(entries)), make([]error, len(entries)), nil
	}
	t.Cleanup(func() { publish, publishBatch = prev, prevBatch })

	span := trace.NewSpanContext(trace.SpanContextConfig{
		TraceID: trace.TraceID{1}, SpanID: trace.SpanID{2}, TraceFlags: trace.FlagsSampled, Remote: true,
	})
	test, forget := testscope.Fake("test", &sdkcore.TestCarried{Field: "InRlc3Qi", Span: span})
	defer forget()
	// The parent says which test the publish is for, for the runtime's span
	// of it.
	parent := sdkcore.SpanParent(testscope.Outgoing(testscope.With(context.Background(), test)))
	if len(parent) <= sdkcore.SpanContextLen || !bytes.Equal(parent[16:24], []byte{2, 0, 0, 0, 0, 0, 0, 0}) {
		t.Fatalf("the test's parent is %x", parent)
	}

	events := NewTopic[string]("events", TopicConfig{})
	// With the test's context, and with one that names no test while it is
	// the only one running.
	ctx := msgTenant.With(testscope.With(context.Background(), test), "acme")
	if _, err := events.Publish(ctx, "hi", Attributes{"source": "web"}); err != nil {
		t.Fatal(err)
	}
	if _, err := events.Publish(context.Background(), "hi"); err != nil {
		t.Fatal(err)
	}
	if _, err := events.PublishBatch(ctx, []BatchMessage[string]{{Data: "a"}, {Data: "b", Attributes: Attributes{"source": "web"}}}); err != nil {
		t.Fatal(err)
	}

	if len(one) != 2 || len(batch) != 2 {
		t.Fatalf("%d messages and %d of a batch were sent, want 2 and 2", len(one), len(batch))
	}
	with := map[string]string{"source": "web", "encore_ctx_msg-tenant": "ImFjbWUi", "encore_ctx_encore-test": "InRlc3Qi", ContentTypeAttribute: "application/json"}
	without := map[string]string{"encore_ctx_msg-tenant": "ImFjbWUi", "encore_ctx_encore-test": "InRlc3Qi", ContentTypeAttribute: "application/json"}
	for i, want := range []struct {
		got   sent
		attrs map[string]string
	}{
		{one[0], with},
		{one[1], map[string]string{"encore_ctx_encore-test": "InRlc3Qi", ContentTypeAttribute: "application/json"}},
		{batch[0], without},
		{batch[1], with},
	} {
		if !maps.Equal(want.got.attrs, want.attrs) {
			t.Errorf("message %d's attributes are %v, want %v", i, want.got.attrs, want.attrs)
		}
		if !bytes.Equal(want.got.parent, parent) {
			t.Errorf("message %d is under %x, want the test's span %x", i, want.got.parent, parent)
		}
	}

	// With several tests running, a publish whose context names none
	// panics, rather than go out carrying no test.
	_, forgetOther := testscope.Fake("other", &sdkcore.TestCarried{Field: "Im90aGVyIg"})
	defer forgetOther()
	for name, publish := range map[string]func(){
		"a message": func() { events.Publish(context.Background(), "hi") },
		"a batch":   func() { events.PublishBatch(context.Background(), []BatchMessage[string]{{Data: "a"}}) },
	} {
		if r := panicked(publish); !isErr(r, testscope.ErrAmbiguous) {
			t.Errorf("%s that is no one test's panicked with %v, want ErrAmbiguous", name, r)
		}
	}
	if len(one) != 2 || len(batch) != 2 {
		t.Errorf("%d messages and %d of a batch were sent, want 2 and 2", len(one), len(batch))
	}
}

// panicked is what f panicked with, nil if it returned.
func panicked(f func()) (r any) {
	defer func() { r = recover() }()
	f()
	return nil
}

// isErr says r is an error that is target.
func isErr(r any, target error) bool {
	err, ok := r.(error)
	return ok && errors.Is(err, target)
}
