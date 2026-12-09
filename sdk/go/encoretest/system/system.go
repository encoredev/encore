// Package system provides helpers for system tests: waiting for the
// application to settle, reaching it with custom clients or a managed browser,
// and inspecting recorded telemetry.
//
// While a test inside a service package runs in isolation, a test in a system
// test suite (a package directory containing encore.systest.json) runs against
// the full application in a test session. Services start lazily on first
// request—just as under `encore run`—using the test secrets, test configs, and
// session infrastructure. System tests begin with
// [sdk.encore.dev/v2/encoretest.Begin], just like unit tests.
//
//	var billing = postgres.Named("billing")
//
//	func TestPlacingAnOrderChargesTheCard(t *testing.T) {
//		ctx := encoretest.Begin(t)
//
//		order, err := orders.Place(ctx, &orders.PlaceParams{SKU: "tee", Qty: 2})
//		if err != nil {
//			t.Fatal(err)
//		}
//		// Wait for billing's subscription to process the order event.
//		system.Settled(ctx)
//
//		var amount int64
//		err = billing.QueryRow(ctx, "SELECT amount FROM charges WHERE order_id = $1", order.ID).Scan(&amount)
//		if err != nil || amount != 4000 {
//			t.Fatalf("charged %d, %v; want 4000", amount, err)
//		}
//	}
//
// A system test can call any service and access any resource declared by the
// application, either by name or through a service's own declaration.
//
// By default, each test gets isolated instances of every database, Redis
// database, and object bucket (with databases migrated and other resources
// empty). All service work triggered by the test operates on that test's
// isolated data, allowing tests to run safely in parallel.
//
// A test can also start from an [sdk.encore.dev/v2/encoretest.Fixture]. Its
// setup calls into the application, and once all resulting work settles, the
// resulting state across every database, bucket, and Redis database is saved
// and copied for each test using the fixture.
//
// Background work not tied to a request (such as a worker loop or polling job)
// runs against the session's shared data, which isolated tests do not see. To
// test such behavior, set "data": "shared" in encore.systest.json so tests
// share that data with the background workers and with each other.
//
// Messages published in a system test are delivered to their subscriptions in
// the services that declare them. Use [Settled] to wait for processing to
// finish; [sdk.encore.dev/v2/encoretest.Deliver] and
// [sdk.encore.dev/v2/encoretest.Published] are not used in system tests.
// Similarly, secrets and configs cannot be overridden per test because
// services read their own values from secrets.test.toml and test config files.
//
// Each test is assigned an ID that propagates automatically across all calls
// and messages it triggers, enabling [Telemetry] and automatic failure logs.
// Calls using the context from encoretest.Begin carry this ID, as do calls
// with an unbound context on the test's goroutine (or a child goroutine) or
// when only one test is running; otherwise, calling without a test context
// while multiple tests run panics. Custom clients outside the Encore SDK can
// connect via [URL] and propagate the test ID using [Headers].
//
// To test application frontends, use [Browser] to connect a browser automation
// tool to a headless Chromium managed by Encore. Requests made by pages carry
// the test ID automatically, and page activity is recorded on failure.
//
// Run system tests with `encore test`, or `go test` inside the suite directory.
package system

import (
	"context"
	"errors"
	"net/http"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testscope"
)

// notASystemTest is the error message when a system helper is called outside a system test.
const notASystemTest = "not a system test: only tests in a system test suite " +
	"(a directory containing encore.systest.json) run against the application"

// SettleOption configures [Settled]. See [Within].
type SettleOption interface {
	applySettle(*settleOptions)
}

// TelemetryOption configures [Telemetry]. Available options are [Within] and
// [WithoutSettling].
type TelemetryOption interface {
	applyTelemetry(*telemetryOptions)
}

// WaitOption configures both [Settled] and [Telemetry]. See [Within].
type WaitOption interface {
	SettleOption
	TelemetryOption
}

type settleOptions struct {
	// timeout is the maximum time to wait for settling; 0 uses the 30s default.
	timeout time.Duration
}

type telemetryOptions struct {
	settleOptions
	// now returns recorded telemetry immediately without waiting to settle.
	now bool
}

type within time.Duration

func (w within) applySettle(o *settleOptions)       { o.timeout = time.Duration(w) }
func (w within) applyTelemetry(o *telemetryOptions) { o.timeout = time.Duration(w) }

// Within sets the maximum duration [Settled] and [Telemetry] wait for the
// application to settle, overriding the 30-second default. A timeout of zero
// or less keeps the default.
func Within(timeout time.Duration) WaitOption {
	return within(timeout)
}

type telemetryOptionFunc func(*telemetryOptions)

func (f telemetryOptionFunc) applyTelemetry(o *telemetryOptions) { f(o) }

// WithoutSettling instructs [Telemetry] to return whatever has been recorded
// so far without waiting for the application to settle.
func WithoutSettling() TelemetryOption {
	return telemetryOptionFunc(func(o *telemetryOptions) { o.now = true })
}

// systemScope returns the system test scope for ctx. Outside a system test, it
// returns any test scope from ctx along with the error to fail it with.
func systemScope(ctx context.Context) (*testscope.Scope, error) {
	s, err := testscope.Of(ctx)
	if s != nil && s.Carried != nil {
		return s, nil
	}
	// In a system test, surface the missing/ambiguous context error directly.
	if err != nil && sdkcore.TestSystem() {
		return nil, err
	}
	return s, errors.New("system: " + notASystemTest)
}

// Settled blocks until all work triggered by the test associated with ctx has
// completed: no in-flight requests to services or gateways, and no Pub/Sub
// messages queued, in progress, or awaiting retry. It waits up to 30 seconds
// (or the duration passed to [Within]) and fails the test with details of any
// remaining work if the timeout expires.
//
// Settled only waits for work carrying this test's ID—not work from other
// parallel tests or unrelated background activity. If a service drops its
// request context when calling another service, that downstream work loses the
// test ID, is not waited for, and runs against shared data instead; check
// [Telemetry] to identify calls that lost context.
//
// In suites configured with "data": "shared", Settled waits for all in-flight
// work across the application.
//
//	orders.Place(ctx, params)   // publishes order-placed
//	system.Settled(ctx)         // billing has handled it
//
// Detached goroutines that continue running after a service responds are not
// tracked by Settled.
//
// Settled fails the test if called outside a system test.
func Settled(ctx context.Context, opts ...SettleOption) {
	s, err := systemScope(ctx)
	if s != nil && s.T != nil {
		s.T.Helper()
	}
	if err != nil {
		testscope.Fatal(s, "%v", err)
	}
	var o settleOptions
	for _, opt := range opts {
		opt.applySettle(&o)
	}
	// Block until the test session reports that the app has settled.
	if err := sdkcore.TestSettled(s.ID, o.timeout); err != nil {
		testscope.Fatal(s, "system: %v", err)
	}
}

// URL returns the base URL of the named gateway or frontend in the test
// session, for use with custom clients such as http.Client or WebSocket
// clients. Frontends start lazily on first connection.
//
// Clients from sdk.encore.dev/v2/clients and generated clients propagate the
// test context automatically. Custom clients should attach [Headers] to their
// requests.
//
// URL fails the test if no gateway or frontend with the given name exists, or
// if called outside a system test.
func URL(ctx context.Context, name string) string {
	// Session URLs are shared across tests; ctx is only used to fail the test.
	s, _ := testscope.Lookup(ctx)
	if s != nil && s.T != nil {
		s.T.Helper()
	}
	if !sdkcore.TestSystem() {
		testscope.Fatal(s, "system: %s", notASystemTest)
	}
	url, err := sdkcore.TestSystemURL(name)
	if err != nil {
		testscope.Fatal(s, "system: %v", err)
	}
	return url
}

// Headers returns the HTTP headers needed for a custom client to associate a
// request with the test of ctx, including the test's Request Context ID and
// active trace context.
//
//	req, err := http.NewRequestWithContext(ctx, "GET", system.URL(ctx, "api")+"/health", nil)
//	if err != nil {
//		t.Fatal(err)
//	}
//	req.Header = system.Headers(ctx)
//
// Headers fails the test if called outside a system test.
func Headers(ctx context.Context) http.Header {
	s, err := systemScope(ctx)
	if s != nil && s.T != nil {
		s.T.Helper()
	}
	if err != nil {
		testscope.Fatal(s, "%v", err)
	}
	header := make(http.Header, len(s.Carried.Headers))
	for _, h := range s.Carried.Headers {
		header.Set(h[0], h[1])
	}
	return header
}

// Telemetry returns everything the application recorded for the test of ctx
// after waiting for it to settle (see [Settled]): all spans triggered by the
// test—including service requests, inter-service calls, database queries, and
// Pub/Sub deliveries—along with log lines emitted in those traces. Pass
// [Within] to change the settle timeout or [WithoutSettling] to read telemetry
// immediately.
//
// Each span's [Span.What] classifies the operation so tests can assert on it:
//
//	recorded := system.Telemetry(ctx)
//	if n := len(recorded.Requests(system.What{Service: "catalog"})); n != 1 {
//		t.Errorf("catalog was called %d times, want once", n)
//	}
//	for _, d := range recorded.Deliveries() {
//		if !d.What.Handled {
//			t.Errorf("%s was not handled", d.Name)
//		}
//	}
//	if errs := recorded.Errors(); len(errs) > 0 {
//		t.Errorf("the app reported errors: %v", errs)
//	}
//
// [Recorded.String] formats the call tree logged on test failure, and
// [Recorded.Shape] strips run-specific values (IDs, timestamps, durations) for
// stable snapshot comparisons.
//
// Telemetry fails the test if the application does not settle in time or if
// called outside a system test.
func Telemetry(ctx context.Context, opts ...TelemetryOption) *Recorded {
	s, err := systemScope(ctx)
	if s != nil && s.T != nil {
		s.T.Helper()
	}
	if err != nil {
		testscope.Fatal(s, "%v", err)
	}
	var o telemetryOptions
	for _, opt := range opts {
		opt.applyTelemetry(&o)
	}
	recorded, err := telemetry(s, !o.now, o.timeout)
	if err != nil {
		testscope.Fatal(s, "system: %v", err)
	}
	return recorded
}

// telemetry fetches recorded telemetry for s from the test session, optionally
// waiting for the app to settle first.
func telemetry(s *testscope.Scope, settle bool, timeout time.Duration) (*Recorded, error) {
	data, err := sdkcore.TestTelemetry(s.ID, settle, timeout)
	if err != nil {
		return nil, err
	}
	return parseRecorded(data)
}
