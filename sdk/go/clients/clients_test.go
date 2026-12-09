package clients

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"reflect"
	"strings"
	"testing"

	"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/internal/svclookup"
	"sdk.encore.dev/v2/internal/testscope"
	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/tracing"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func TestTransportWithOTelHTTP(t *testing.T) {
	const addr = "http://legacy-otelhttp.test"
	prev := svclookup.Resolve
	svclookup.Resolve = func(string) (string, bool, error) { return addr, true, nil }
	t.Cleanup(func() { svclookup.Resolve = prev })

	rec := tracingtest.Install(t)
	propagator := tracing.Propagator()
	ctx := propagator.Extract(t.Context(), propagation.MapCarrier{
		"traceparent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
		"tracestate":  "vendor=1",
	})
	parent := trace.SpanContextFromContext(ctx)
	ctx = reqctx.NewField[string]("otelhttp-plan", reqctx.FieldConfig{}).With(ctx, "pro")
	var headers http.Header
	client := &http.Client{Transport: Transport(otelhttp.NewTransport(
		roundTripFunc(func(r *http.Request) (*http.Response, error) {
			headers = r.Header.Clone()
			return &http.Response{StatusCode: http.StatusOK, Body: http.NoBody, Request: r}, nil
		}),
		otelhttp.WithTracerProvider(tracing.TracerProvider()),
		otelhttp.WithPropagators(propagator),
	))}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, serviceURL("catalog"), nil)
	if err != nil {
		t.Fatal(err)
	}
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()

	spans := rec.Spans()
	if len(spans) != 1 || len(rec.Started()) != 1 {
		t.Fatalf("%d started, %d ended; want exactly one span", len(rec.Started()), len(spans))
	}
	span := spans[0]
	if span.ScopeName != "go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp" || span.Kind != trace.SpanKindClient || span.ParentSpanID != parent.SpanID() {
		t.Errorf("want otelhttp CLIENT span parented by caller, got %+v", span)
	}
	wire := trace.SpanContextFromContext(propagator.Extract(t.Context(), propagation.HeaderCarrier(headers)))
	if wire.SpanID() != span.SpanID || wire.TraceID() != parent.TraceID() || wire.TraceState().String() != "vendor=1" {
		t.Errorf("trace headers do not identify the client span: %v", wire)
	}
	if got := headers.Get("X-Encore-Meta-Ctx-Otelhttp-Plan"); got != "InBybyI" {
		t.Errorf("Request Context header = %q, want encoded plan", got)
	}
}

func TestTransportSendsRequestContextOnlyToServices(t *testing.T) {
	var got []http.Header
	record := func(w http.ResponseWriter, r *http.Request) {
		got = append(got, r.Header.Clone())
	}
	thirdParty := httptest.NewServer(http.HandlerFunc(record))
	defer thirdParty.Close()
	service := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/billing/redirect" {
			http.Redirect(w, r, thirdParty.URL+"/landed", http.StatusFound)
			return
		}
		record(w, r)
	}))
	defer service.Close()

	prev := svclookup.Resolve
	svclookup.Resolve = func(name string) (string, bool, error) { return service.URL + "/" + name, true, nil }
	t.Cleanup(func() { svclookup.Resolve = prev })

	plan := reqctx.NewField[string]("plan", reqctx.FieldConfig{})
	ctx := plan.With(context.Background(), "pro")
	client := &http.Client{Transport: Transport(nil)}
	do := func(url string, header http.Header) *http.Request {
		t.Helper()
		req, err := http.NewRequestWithContext(ctx, "GET", url, nil)
		if err != nil {
			t.Fatal(err)
		}
		req.Header = header
		resp, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
		return req
	}

	// The headers a handler received, as one copying them onto its own
	// requests passes them on: its caller's Request Context, its trace.
	const traceparent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
	inbound := func() http.Header {
		return http.Header{
			"X-Encore-Meta-Ctx-Plan":  {"InN0YWxlIg"},
			"X-Encore-Meta-Ctx-Stale": {"x"},
			"Traceparent":             {traceparent},
			"Tracestate":              {"vendor=1"},
			"Baggage":                 {"k=v"},
			"Accept":                  {"application/json"},
		}
	}

	toService := do(serviceURL("billing")+"/invoices", inbound())
	toThirdParty := do(thirdParty.URL+"/hook", inbound())
	do(thirdParty.URL+"/hook", http.Header{})
	do(serviceURL("billing")+"/redirect", inbound())
	if len(got) != 4 {
		t.Fatalf("%d requests received, want 4", len(got))
	}

	// A service receives the context's fields in place of the copied ones.
	if v := got[0].Get("X-Encore-Meta-Ctx-Plan"); v != "InBybyI" {
		t.Errorf("the service received plan %q", v)
	}
	if v := got[0].Get("X-Encore-Meta-Ctx-Stale"); v != "" {
		t.Errorf("the service received the caller's own field %q", v)
	}
	if v := got[0].Get("Traceparent"); v != traceparent {
		t.Errorf("the service received traceparent %q", v)
	}

	// A third party receives no field, whether copied or the context's, and
	// every other header as it was.
	for i, desc := range map[int]string{1: "a request to a third party", 2: "a request to a third party", 3: "a redirect to a third party"} {
		for key := range got[i] {
			if strings.HasPrefix(strings.ToLower(key), "x-encore-meta-ctx-") {
				t.Errorf("%s carried %s: %v", desc, key, got[i])
			}
		}
	}
	for _, key := range []string{"Traceparent", "Tracestate", "Baggage", "Accept"} {
		if got[1].Get(key) != inbound().Get(key) {
			t.Errorf("a request to a third party sent %s %q, want %q", key, got[1].Get(key), inbound().Get(key))
		}
	}

	// The requests the transport was given are as they were made.
	for desc, req := range map[string]*http.Request{"service": toService, "third party": toThirdParty} {
		if !reflect.DeepEqual(req.Header, inbound()) {
			t.Errorf("the transport changed the request to the %s it was given: %v", desc, req.Header)
		}
	}
}

// fakeServices makes every service's base URL the server's, with the
// service's name as its path.
func fakeServices(t *testing.T, srv *httptest.Server) {
	t.Helper()
	prev := svclookup.Resolve
	svclookup.Resolve = func(name string) (string, bool, error) { return srv.URL + "/" + name + "/", true, nil }
	t.Cleanup(func() { svclookup.Resolve = prev })
}

// spanContext is an unsampled remote span context whose tracestate carries
// Encore's mark, as the span of a request a service handles does.
func spanContext(t *testing.T) trace.SpanContext {
	t.Helper()
	state, err := trace.ParseTraceState("encore=r,vendor=1")
	if err != nil {
		t.Fatal(err)
	}
	return trace.NewSpanContext(trace.SpanContextConfig{
		TraceID:    trace.TraceID{0x0a, 0xf7, 0x65, 0x19, 0x16, 0xcd, 0x43, 0xdd, 0x84, 0x48, 0xeb, 0x21, 0x1c, 0x80, 0x31, 0x9c},
		SpanID:     trace.SpanID{0xb7, 0xad, 0x6b, 0x71, 0x69, 0x20, 0x33, 0x31},
		TraceState: state,
		Remote:     true,
	})
}

func TestTransportContinuesTheTraceOnlyOfServiceCalls(t *testing.T) {
	var got []http.Header
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		got = append(got, r.Header.Clone())
	}))
	defer srv.Close()
	fakeServices(t, srv)

	// A third party at another origin than the services'.
	thirdParty := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		got = append(got, r.Header.Clone())
	}))
	defer thirdParty.Close()

	ctx := trace.ContextWithRemoteSpanContext(context.Background(), spanContext(t))
	client := &http.Client{Transport: Transport(nil)}
	send := func(url string, header http.Header) {
		t.Helper()
		req, err := http.NewRequestWithContext(ctx, "GET", url, nil)
		if err != nil {
			t.Fatal(err)
		}
		if header != nil {
			req.Header = header
		}
		resp, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
	}

	const own = "00-11111111111111111111111111111111-2222222222222222-01"
	send(serviceURL("billing")+"/invoices", nil)
	send(serviceURL("billing")+"/invoices", http.Header{"Traceparent": {own}})
	send(thirdParty.URL+"/hook", nil)
	// A tracestate of another trace, without its traceparent.
	send(serviceURL("billing")+"/invoices", http.Header{"Tracestate": {"encore=rc,stale=1"}})

	if len(got) != 4 {
		t.Fatalf("%d requests received, want 4", len(got))
	}
	if v := got[3].Get("Tracestate"); v != "encore=r,vendor=1" {
		t.Errorf("a service call with a stale tracestate sent %q, want the span's", v)
	}

	// A request built by hand may leave its header nil; http.Client fills
	// one in, but the transport may be called directly.
	u, _ := url.Parse(serviceURL("billing") + "/bare")
	resp, err := Transport(nil).RoundTrip((&http.Request{Method: "GET", URL: u}).WithContext(ctx))
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if v := got[4].Get("Traceparent"); v == "" {
		t.Error("a request without a header was sent no traceparent")
	}
	const want = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00"
	if v := got[0].Get("Traceparent"); v != want {
		t.Errorf("a service call sent traceparent %q, want %q", v, want)
	}
	if v := got[0].Get("Tracestate"); v != "encore=r,vendor=1" {
		t.Errorf("a service call sent tracestate %q, want the span's, with Encore's mark", v)
	}
	if v := got[1].Get("Traceparent"); v != own {
		t.Errorf("a service call with a traceparent of its own sent %q, want it kept", v)
	}
	if v := got[2].Get("Traceparent"); v != "" {
		t.Errorf("a third-party call was given traceparent %q", v)
	}
}

// In a system test a call carries the test where its context does not: the
// field with the test's id, and the test's span for a context with none.
func TestTransportCarriesASystemTest(t *testing.T) {
	var got []http.Header
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		got = append(got, r.Header.Clone())
	}))
	defer srv.Close()
	fakeServices(t, srv)
	thirdParty := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		got = append(got, r.Header.Clone())
	}))
	defer thirdParty.Close()

	state, err := trace.ParseTraceState("encore=rc")
	if err != nil {
		t.Fatal(err)
	}
	test, forget := testscope.Fake("test", &sdkcore.TestCarried{
		Field: "InRlc3Qi",
		Span: trace.NewSpanContext(trace.SpanContextConfig{
			TraceID:    trace.TraceID{1},
			SpanID:     trace.SpanID{2},
			TraceState: state,
			Remote:     true,
		}),
	})
	defer forget()

	client := &http.Client{Transport: Transport(nil)}
	send := func(ctx context.Context, url string, header http.Header) {
		t.Helper()
		req, err := http.NewRequestWithContext(ctx, "GET", url, nil)
		if err != nil {
			t.Fatal(err)
		}
		if header != nil {
			req.Header = header
		}
		resp, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
	}

	const (
		field  = "X-Encore-Meta-Ctx-Encore-Test"
		parent = "00-01000000000000000000000000000000-0200000000000000-00"
		own    = "00-11111111111111111111111111111111-2222222222222222-01"
	)
	// The test's context, and one that names no test while it is the only
	// one running.
	send(testscope.With(context.Background(), test), serviceURL("billing")+"/invoices", nil)
	send(context.Background(), serviceURL("billing")+"/invoices", nil)
	// A context with a span, and a request with a traceparent, keep theirs.
	send(trace.ContextWithRemoteSpanContext(context.Background(), spanContext(t)), serviceURL("billing")+"/invoices", nil)
	send(context.Background(), serviceURL("billing")+"/invoices", http.Header{"Traceparent": {own}})
	// As does a context with the field.
	other, err := reqfields.Set(context.Background(), reqfields.TestField, "Im90aGVyIg")
	if err != nil {
		t.Fatal(err)
	}
	send(other, serviceURL("billing")+"/invoices", nil)
	// Who a request is made for is no business of a third party's.
	send(context.Background(), thirdParty.URL+"/hook", nil)

	if len(got) != 6 {
		t.Fatalf("%d requests received, want 6", len(got))
	}
	for i, want := range []struct{ field, traceparent, tracestate string }{
		{"InRlc3Qi", parent, "encore=rc"},
		{"InRlc3Qi", parent, "encore=rc"},
		{"InRlc3Qi", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00", "encore=r,vendor=1"},
		{"InRlc3Qi", own, ""},
		{"Im90aGVyIg", parent, "encore=rc"},
		{"", "", ""},
	} {
		h := got[i]
		if h.Get(field) != want.field || h.Get("Traceparent") != want.traceparent || h.Get("Tracestate") != want.tracestate {
			t.Errorf("request %d carried field %q, traceparent %q, tracestate %q; want %+v",
				i, h.Get(field), h.Get("Traceparent"), h.Get("Tracestate"), want)
		}
	}

	// With several tests running, a call to a service whose context names
	// none panics, rather than go out carrying no test. One to anything else
	// carries none anyway.
	_, forgetOther := testscope.Fake("other", &sdkcore.TestCarried{Field: "Im90aGVyIg"})
	defer forgetOther()
	r := func() (r any) {
		defer func() { r = recover() }()
		send(context.Background(), serviceURL("billing")+"/invoices", nil)
		return nil
	}()
	if err, _ := r.(error); !errors.Is(err, testscope.ErrAmbiguous) {
		t.Errorf("a call that is no one test's panicked with %v, want ErrAmbiguous", r)
	}
	send(context.Background(), thirdParty.URL+"/hook", nil)
	if len(got) != 7 || got[6].Get(field) != "" {
		t.Errorf("%d requests received, want the third party's alone, without a test", len(got)-6)
	}
}

func TestClient(t *testing.T) {
	var paths []string
	var headers []http.Header
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		paths = append(paths, r.URL.RequestURI())
		headers = append(headers, r.Header.Clone())
	}))
	defer srv.Close()
	fakeServices(t, srv)

	billing := NewServiceClient("billing")
	if want := srv.URL + "/billing"; billing.BaseURL() != want {
		t.Errorf("BaseURL() = %q, want %q", billing.BaseURL(), want)
	}

	plan := reqctx.NewField[string]("plan", reqctx.FieldConfig{})
	ctx := plan.With(context.Background(), "pro")
	ctx = trace.ContextWithRemoteSpanContext(ctx, spanContext(t))
	for _, path := range []string{"/invoices?limit=1", "invoices", srv.URL + "/elsewhere"} {
		req, err := billing.NewRequest(ctx, http.MethodGet, path, nil)
		if err != nil {
			t.Fatal(err)
		}
		resp, err := billing.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
	}
	if want := []string{"/billing/invoices?limit=1", "/billing/invoices", "/elsewhere"}; !reflect.DeepEqual(paths, want) {
		t.Errorf("requested %v, want %v", paths, want)
	}
	for i, h := range headers {
		if h.Get("X-Encore-Meta-Ctx-Plan") == "" || h.Get("Traceparent") == "" {
			t.Errorf("request %d carried no Request Context or trace: %v", i, h)
		}
	}

	// Its methods send what their names say, to the service's paths.
	var sent []string
	srv.Config.Handler = http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		sent = append(sent, r.Method+" "+r.URL.Path+" "+r.Header.Get("Content-Type")+" "+string(body)+" "+r.Header.Get("X-Encore-Meta-Ctx-Plan"))
		paths = append(paths, r.URL.RequestURI())
		headers = append(headers, r.Header.Clone())
	})
	for _, call := range []func() (*http.Response, error){
		func() (*http.Response, error) { return billing.Get(ctx, "a") },
		func() (*http.Response, error) { return billing.Head(ctx, "/b") },
		func() (*http.Response, error) { return billing.Delete(ctx, "c") },
		func() (*http.Response, error) {
			return billing.Post(ctx, "d", "application/json", strings.NewReader(`{"n":1}`))
		},
		func() (*http.Response, error) { return billing.Put(ctx, "e", "text/plain", strings.NewReader("put")) },
		func() (*http.Response, error) { return billing.Patch(ctx, "f", "", strings.NewReader("patch")) },
	} {
		resp, err := call()
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
	}
	want := []string{
		"GET /billing/a   InBybyI",
		"HEAD /billing/b   InBybyI",
		"DELETE /billing/c   InBybyI",
		`POST /billing/d application/json {"n":1} InBybyI`,
		"PUT /billing/e text/plain put InBybyI",
		"PATCH /billing/f  patch InBybyI",
	}
	if !reflect.DeepEqual(sent, want) {
		t.Errorf("sent\n%q\nwant\n%q", sent, want)
	}

	// The http.Client it gives out sends as it does, and is the caller's to change.
	a, b := billing.HTTPClient(), billing.HTTPClient()
	if a == b {
		t.Error("HTTPClient returned the same client twice")
	}
	req, _ := http.NewRequestWithContext(ctx, http.MethodGet, billing.BaseURL()+"/x", nil)
	resp, err := a.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if h := headers[len(headers)-1]; h.Get("X-Encore-Meta-Ctx-Plan") == "" {
		t.Errorf("HTTPClient's request carried no Request Context: %v", h)
	}
}

// serviceURL is the named service's base URL, as env.Service looks it up.
func serviceURL(name string) string {
	u := env.Service(name).URL
	return u.String()
}
