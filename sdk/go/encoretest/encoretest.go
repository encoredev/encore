// Package encoretest gives each test isolated infrastructure—databases, Redis
// databases, and object buckets that no other test sees—along with a record of
// published Pub/Sub messages.
//
//	func TestSignup(t *testing.T) {
//		t.Parallel()
//		ctx := encoretest.Begin(t)
//
//		if err := Signup(ctx, "ada"); err != nil {
//			t.Fatal(err)
//		}
//		if got := encoretest.Published(ctx, Signups); len(got) != 1 {
//			t.Fatalf("published %d signups, want 1", len(got))
//		}
//		if _, err := encoretest.Deliver(ctx, SendWelcome); err != nil {
//			t.Fatal(err)
//		}
//	}
//
// [Begin] returns a context bound to the test: calls made with it (or a
// derived context) use that test's isolated resources, which are provisioned on
// first use and released when the test ends. Calls made with an unbound context
// (such as context.Background() deep in a library) still resolve to the test if
// made on the test's goroutine, on any goroutine it spawned (via pprof labels
// inherited by child goroutines), or when only one test is running. When
// multiple tests are running concurrently on an unassociated goroutine, the
// call fails and asks for the test's context. When no test is running (such as
// in TestMain), calls use the shared instances for the test binary.
//
// A subtest shares its parent's infrastructure unless it calls [Begin] itself.
//
// # Pub/Sub
//
// In unit tests, publishing records messages for the test without sending them
// to a broker, and subscriptions do not run automatically—even if the test
// calls encore.Start. Use [Published] to inspect recorded messages and
// [Deliver] to run a subscription handler against them.
//
// # Secrets and configs
//
// [SetSecret] and [SetConfig] override a secret or config value for the
// duration of the test without affecting other tests. Because Secret.Value and
// Config.Get do not take a context, they identify the current test from the
// calling goroutine, just like calls with an unbound context.
//
// # Fixtures
//
// By default, each test starts with empty, migrated resources. A test can
// instead start from a [Fixture]—a saved state produced once by a setup
// function and copied for every test that uses it.
//
// # System tests
//
// A test inside a service package runs in isolation as that service: calls to
// other services are not answered and published messages are not handled
// automatically. A test in a system test suite (a directory containing
// encore.systest.json) runs against the full application instead, and also
// starts with [Begin]. System-test-specific helpers—such as waiting for the
// application to settle and inspecting recorded telemetry—live in
// [sdk.encore.dev/v2/encoretest/system].
//
// Run tests with `encore test`, which provisions the required infrastructure.
package encoretest

import (
	"context"
	"errors"
	"fmt"
	"runtime/pprof"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/internal/systest"
	"sdk.encore.dev/v2/internal/testscope"
	"sdk.encore.dev/v2/pubsub"
)

// notATest is the error message when a helper is used outside test mode.
const notATest = "not running as a test: run it with your test runner or `encore test`"

const (
	// publishedInSystemTest is the error message when Published is called in a system test.
	publishedInSystemTest = "messages published in a system test are delivered to services rather than recorded locally; " +
		"wait for the app to settle and inspect system.Telemetry instead"

	// deliverInSystemTest is the error message when Deliver is called in a system test.
	deliverInSystemTest = "subscriptions run automatically in system tests inside the services that declare them; " +
		"use system.Settled to wait for messages to be handled"
)

// Option configures [Begin]. Available options are [WithFixture] and
// [WithoutFixture].
type Option interface {
	apply(*options)
}

type options struct {
	// fixture is the starting fixture; nil means empty initial resources when chose is true.
	fixture *Fixture
	chose   bool
}

type optionFunc func(*options)

func (f optionFunc) apply(o *options) { f(o) }

// WithFixture starts the test from f instead of the default fixture set by
// [UseFixture] or empty resources.
func WithFixture(f *Fixture) Option {
	return optionFunc(func(o *options) { o.fixture, o.chose = f, true })
}

// WithoutFixture starts the test from empty, migrated resources, overriding any
// default fixture set by [UseFixture].
func WithoutFixture() Option {
	return optionFunc(func(o *options) { o.fixture, o.chose = nil, true })
}

var (
	// begun reports whether any test has called Begin.
	begun atomic.Bool

	// tests maps active tests that called Begin to their scopes.
	testsMu sync.Mutex
	tests   = map[testing.TB]*testscope.Scope{}
)

// Begin creates isolated infrastructure for t and returns a context bound to
// it. Calls made with that context (or a derived context) use t's instances.
// The context is canceled just before the instances are released when t ends.
//
// In a system test, resources are shared with the application's services for
// that test, and calls and messages made with the context carry the test ID.
// When t finishes, its outcome is reported to the test session, and if t
// failed, it logs what the test triggered in the application.
//
// The test starts from the fixture specified in opts, or from the default
// fixture set by [UseFixture], building it first if needed. If neither is set,
// the test starts from empty, migrated resources.
func Begin(t testing.TB, opts ...Option) context.Context {
	t.Helper()
	begun.Store(true)
	if !sdkcore.TestScopesEnabled() {
		t.Fatal("encoretest: " + notATest)
	}

	o := options{}
	if f := defaultFixture.Load(); f != nil {
		o.fixture, o.chose = f, true
	}
	for _, opt := range opts {
		opt.apply(&o)
	}
	if o.fixture != nil {
		if err := o.fixture.build(); err != nil {
			t.Fatalf("encoretest: %v", err)
		}
	}

	s, err := testscope.Begin(t)
	if err != nil {
		t.Fatalf("encoretest: %v", err)
	}
	testsMu.Lock()
	tests[t] = s
	testsMu.Unlock()
	t.Cleanup(func() {
		t.Helper()
		testsMu.Lock()
		delete(tests, t)
		testsMu.Unlock()
		systest.Report(t, s)
		s.End()
	})
	ctx := claimGoroutine(t.Context(), s)

	if o.chose {
		name := ""
		if o.fixture != nil {
			name = o.fixture.name
		}
		if err := sdkcore.TestUseFixture(s.ID, name); err != nil {
			t.Fatalf("encoretest: %v", err)
		}
	}
	return testscope.With(ctx, s)
}

// testLabel is the pprof label key storing a test's ID on its goroutines.
const testLabel = "encore.test"

// claimGoroutine associates the calling goroutine (and any goroutines it
// spawns; see testscope.Scope.ClaimGoroutine) with s via pprof labels. It
// returns ctx carrying those labels so pprof.Do preserves them.
func claimGoroutine(ctx context.Context, s *testscope.Scope) context.Context {
	ctx = pprof.WithLabels(ctx, pprof.Labels(testLabel, s.ID))
	pprof.SetGoroutineLabels(ctx)
	s.ClaimGoroutine()
	return ctx
}

// scope returns the test scope associated with ctx.
func scope(ctx context.Context) (*testscope.Scope, error) { return testscope.Of(ctx) }

// fatal fails the test for s, or panics during fixture setup where there is no testing.TB.
func fatal(s *testscope.Scope, format string, args ...any) {
	if s != nil && s.T != nil {
		s.T.Helper()
	}
	testscope.Fatal(s, format, args...)
}

// Published returns the messages published to topic during the test associated
// with ctx, in publish order—both from the test itself and from code it
// called. Each message has DeliveryAttempt 1 and its attributes stripped of
// Encore's internal Request Context entries, matching what a handler receives.
//
// Published fails the test if a message cannot be decoded as T, or if called
// in a system test (where published messages are delivered to services rather
// than recorded locally).
func Published[T any](ctx context.Context, topic pubsub.Subscribable[T]) []pubsub.Message[T] {
	s, err := scope(ctx)
	if err != nil {
		fatal(nil, "%v", err)
	}
	if s.Carried != nil {
		fatal(s, "encoretest: %s", publishedInSystemTest)
	}
	name, decode := testscope.TopicOf(topic)
	published, err := sdkcore.TestPublished(s.ID, name)
	if err != nil {
		fatal(s, "encoretest: %v", err)
	}
	msgs := make([]pubsub.Message[T], 0, len(published))
	for _, p := range published {
		data, err := decode(p.Data)
		if err != nil {
			fatal(s, "encoretest: failed to decode message %s published to topic %s: %v", p.ID, name, err)
		}
		_, attrs := reqfields.FromMessage(context.Background(), p.Attributes)
		msgs = append(msgs, pubsub.Message[T]{
			ID:              p.ID,
			Data:            data.(T),
			RawData:         p.Data,
			Attributes:      attrs,
			PublishTime:     time.Unix(0, p.PublishTimeUnixNanos),
			DeliveryAttempt: 1,
			OrderingKey:     p.OrderingKey,
		})
	}
	return msgs
}

// Deliver runs sub's handler on each unhandled message published to sub's
// topic during the test associated with ctx, one at a time in publish order,
// and returns the number of messages handled. In unit tests, messages are not
// delivered unless Deliver is called.
//
// As in production, the handler only receives messages matching sub's filter,
// with a context derived from ctx carrying the message's Request Context and
// DeliveryAttempt starting at 1. Messages published by the handler to the same
// topic are also delivered during the same Deliver call.
//
// Deliver stops at the first handler error and returns it. That message
// remains unhandled, so a subsequent Deliver call delivers it again with an
// incremented DeliveryAttempt. Retry policies, ack deadlines, and dead-letter
// topics are not applied.
//
// Deliver returns an error in system tests, where subscriptions run
// automatically in their declaring services; use
// [sdk.encore.dev/v2/encoretest/system.Settled] to wait for them instead.
func Deliver[T any](ctx context.Context, sub *pubsub.Subscription[T]) (int, error) {
	s, err := scope(ctx)
	if err != nil {
		return 0, err
	}
	if s.Carried != nil {
		return 0, errors.New("encoretest: " + deliverInSystemTest)
	}
	topic, name, deliver := testscope.SubscriptionOf(sub)
	handled := 0
	for {
		msg, err := sdkcore.TestNextDelivery(s.ID, topic, name)
		if err != nil {
			return handled, fmt.Errorf("encoretest: %w", err)
		}
		if msg == nil {
			return handled, nil
		}
		if handled == sdkcore.MaxDeliveries {
			return handled, fmt.Errorf("encoretest: subscription %s handled %d messages in a single Deliver call "+
				"with more still queued (does its handler publish back to topic %s on every message?)",
				name, handled, topic)
		}
		err = deliver(ctx, testscope.Message{
			ID:          msg.ID,
			Data:        msg.Data,
			Attributes:  msg.Attributes,
			OrderingKey: msg.OrderingKey,
			PublishTime: time.Unix(0, msg.PublishTimeUnixNanos),
			Attempt:     msg.Attempt,
		})
		if settleErr := sdkcore.TestSettleDelivery(s.ID, topic, name, err == nil); settleErr != nil && err == nil {
			err = fmt.Errorf("encoretest: %w", settleErr)
		}
		if err != nil {
			return handled, err
		}
		handled++
	}
}
