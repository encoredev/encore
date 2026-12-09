package tracing_test

import (
	"errors"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"testing"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/shared/serverspan"
	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/tracing"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

func TestMiddlewareNamesTheSpanAfterTheMuxPattern(t *testing.T) {
	rec := tracingtest.Install(t)
	mux := http.NewServeMux()
	mux.HandleFunc("POST example.com/orders/{id}", func(w http.ResponseWriter, r *http.Request) {
		if tenant, _ := httpTenant.Get(r.Context()); tenant != "acme" {
			t.Errorf("tenant %q", tenant)
		}
		w.WriteHeader(http.StatusCreated)
	})
	r := httptest.NewRequest("POST", "http://example.com/orders/123", nil)
	r.Header.Set("traceparent", "00-0102030405060708090a0b0c0d0e0f10-1112131415161718-01")
	r.Header.Set("tracestate", "k=v")
	reqctx.Inject(httpTenant.With(r.Context(), "acme"), r.Header)
	tracing.Middleware(mux).ServeHTTP(httptest.NewRecorder(), r)

	s := rec.Find(t, "POST /orders/{id}")
	if s.Kind != trace.SpanKindServer || s.TraceID != remoteParent(t).TraceID() || s.ParentSpanID != remoteParent(t).SpanID() {
		t.Fatalf("ancestry: %+v", s)
	}
	for key, want := range map[string]string{"http.route": "/orders/{id}", "http.request.method": "POST"} {
		if v, _ := s.Attr(attribute.Key(key)); v.AsString() != want {
			t.Errorf("%s = %v", key, v.Emit())
		}
	}
	if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != 201 {
		t.Errorf("status %v", v.Emit())
	}
}

func TestMiddlewareNamesAnUnmatchedRequestByItsMethod(t *testing.T) {
	rec := tracingtest.Install(t)
	mux := http.NewServeMux()
	mux.HandleFunc("GET /orders/{id}", func(http.ResponseWriter, *http.Request) {})
	tracing.Middleware(mux).ServeHTTP(httptest.NewRecorder(), httptest.NewRequest("GET", "/elsewhere", nil))

	s := rec.Find(t, "GET")
	if _, ok := s.Attr("http.route"); ok {
		t.Error("a route for a request no route matched")
	}
	if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != 404 {
		t.Errorf("status %v", v.Emit())
	}
}

func TestSetRouteWinsOverThePattern(t *testing.T) {
	rec := tracingtest.Install(t)
	mux := http.NewServeMux()
	// A subtree pattern, which the route names more precisely.
	mux.HandleFunc("/orders/", func(w http.ResponseWriter, r *http.Request) {
		tracing.SetRoute(r.Context(), "/orders/{id}")
	})
	tracing.Middleware(mux).ServeHTTP(httptest.NewRecorder(), httptest.NewRequest("GET", "/orders/123", nil))
	rec.Find(t, "GET /orders/{id}")
}

func TestSetRouteNamesTheSpanForAnotherRouter(t *testing.T) {
	rec := tracingtest.Install(t)
	router := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		tracing.SetRoute(r.Context(), "/orders/{id}")
	})
	tracing.Middleware(router).ServeHTTP(httptest.NewRecorder(), httptest.NewRequest("GET", "/orders/123", nil))
	rec.Find(t, "GET /orders/{id}")

	// Without Middleware there is no span to name.
	tracing.SetRoute(httptest.NewRequest("GET", "/", nil).Context(), "/orders/{id}")
}

func TestMiddlewareTracesARequestOnce(t *testing.T) {
	rec := tracingtest.Install(t)
	inner := http.NewServeMux()
	inner.HandleFunc("GET /orders/{id}", func(http.ResponseWriter, *http.Request) {})
	tracing.Middleware(tracing.Middleware(inner)).ServeHTTP(httptest.NewRecorder(), httptest.NewRequest("GET", "/orders/1", nil))
	if spans := rec.Spans(); len(spans) != 1 {
		t.Fatalf("%d spans, want 1", len(spans))
	}
}

func TestMiddlewareLeavesOutWhatASensitiveRequestCarries(t *testing.T) {
	// The URL is recorded only for a route the runtime config has.
	if os.Getenv("SERVER_SENSITIVE_CHILD") != "1" {
		type obj = testruntime.Object
		config := testruntime.Encode(obj{
			"environment": obj{"app_id": "app", "env_name": "test", "cloud": "local"},
			"deployment": obj{"hosted_services": []obj{{"name": "app", "routes": []obj{{
				"path": "/orders/{id}", "methods": []string{"GET"}, "endpoint": obj{"name": "order"},
			}}}}},
		})
		cmd := exec.Command(os.Args[0], "-test.run=^"+t.Name()+"$")
		cmd.Env = append(os.Environ(), "SERVER_SENSITIVE_CHILD=1", "ENCORE_RUNTIME_CONFIG="+config)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("child: %v\n%s", err, out)
		}
		return
	}
	for _, sensitive := range []bool{false, true} {
		rec := tracingtest.Install(t)
		h := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			req := serverspan.From(r.Context())
			req.SetRoute("/orders/{id}")
			if sensitive {
				req.MarkSensitive()
			}
		})
		r := httptest.NewRequest("GET", "/orders/123", nil)
		r.Header.Set("User-Agent", "synthetic-agent")
		tracing.Middleware(h).ServeHTTP(httptest.NewRecorder(), r)

		s := rec.Find(t, "GET /orders/{id}")
		for _, key := range []string{"url.path", "user_agent.original"} {
			if v, ok := s.Attr(attribute.Key(key)); ok == sensitive {
				t.Errorf("sensitive %v: %s = %v", sensitive, key, v.Emit())
			}
		}
	}
}

func TestMiddlewareKeepsAHandlersErrorStatus(t *testing.T) {
	rec := tracingtest.Install(t)
	h := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		trace.SpanFromContext(r.Context()).SetStatus(codes.Error, "the order is gone")
		w.WriteHeader(http.StatusInternalServerError)
	})
	tracing.Middleware(h).ServeHTTP(httptest.NewRecorder(), httptest.NewRequest("GET", "/orders/1", nil))

	s := rec.Find(t, "GET")
	if s.StatusCode != codes.Error || s.StatusMessage != "the order is gone" {
		t.Errorf("status %v %q", s.StatusCode, s.StatusMessage)
	}
}

func TestMiddlewareRecordsAPanicAndPropagatesIt(t *testing.T) {
	rec := tracingtest.Install(t)
	mux := http.NewServeMux()
	mux.HandleFunc("GET /boom", func(http.ResponseWriter, *http.Request) { panic(errors.New("boom")) })
	func() {
		defer func() {
			if p := recover(); p == nil {
				t.Error("the panic was swallowed")
			}
		}()
		tracing.Middleware(mux).ServeHTTP(httptest.NewRecorder(), httptest.NewRequest("GET", "/boom", nil))
	}()
	s := rec.Find(t, "GET /boom")
	if s.StatusCode != codes.Error || len(s.Events) != 1 || s.Events[0].Name != "exception" {
		t.Errorf("status %v, events %+v", s.StatusCode, s.Events)
	}
}
