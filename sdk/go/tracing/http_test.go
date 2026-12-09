package tracing_test

import (
	"bufio"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"testing"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"
	"go.opentelemetry.io/otel/trace/noop"

	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/tracing"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

var httpTenant = reqctx.NewField[string]("telemetry_tenant", reqctx.FieldConfig{Trace: true})

// traced serves h on the route pattern of a net/http.ServeMux, traced by
// Middleware.
func traced(pattern string, h http.Handler) http.Handler {
	mux := http.NewServeMux()
	mux.Handle(pattern, h)
	return tracing.Middleware(mux)
}

func TestHTTPRouteAndPropagation(t *testing.T) {
	rec := tracingtest.Install(t)
	tp := noop.NewTracerProvider()
	prop := &struct{ propagation.TextMapPropagator }{propagation.NewCompositeTextMapPropagator()}
	otel.SetTracerProvider(tp)
	otel.SetTextMapPropagator(prop)
	meterProvider := otel.GetMeterProvider()
	mux := http.NewServeMux()
	mux.Handle("POST /orders/{id}", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.PathValue("id") != "123" {
			t.Errorf("path value %q", r.PathValue("id"))
		}
		if tenant, _ := httpTenant.Get(r.Context()); tenant != "acme" {
			t.Errorf("tenant %q", tenant)
		}
		ctx, child := tracing.Start(r.Context(), "place order")
		defer child.End()
		out := http.Header{}
		tracing.Propagator().Inject(ctx, propagation.HeaderCarrier(out))
		if out.Get("traceparent") == "" || len(out) != 2 {
			t.Errorf("outbound headers %v", out)
		}
		w.WriteHeader(103)
		w.WriteHeader(201)
		w.WriteHeader(500)
	}))
	r := httptest.NewRequest("POST", "/orders/123?secret=ignored", nil)
	r.Header.Set("traceparent", "00-0102030405060708090a0b0c0d0e0f10-1112131415161718-01")
	r.Header.Set("tracestate", "k=v")
	reqctx.Inject(httpTenant.With(r.Context(), "acme"), r.Header)
	tracing.Middleware(mux).ServeHTTP(httptest.NewRecorder(), r)
	if otel.GetTracerProvider() != tp || otel.GetTextMapPropagator() != prop || otel.GetMeterProvider() != meterProvider {
		t.Fatal("Middleware changed OTel globals")
	}
	s, child := rec.Find(t, "POST /orders/{id}"), rec.Find(t, "place order")
	if s.Kind != trace.SpanKindServer || s.TraceID != remoteParent(t).TraceID() || s.ParentSpanID != remoteParent(t).SpanID() || child.ParentSpanID != s.SpanID {
		t.Fatalf("ancestry: %+v %+v", s, child)
	}
	for key, want := range map[string]string{"http.route": "/orders/{id}", "http.request.method": "POST", "encore.ctx.telemetry_tenant": `"acme"`} {
		if v, _ := s.Attr(attribute.Key(key)); v.AsString() != want {
			t.Errorf("%s = %v", key, v)
		}
	}
	if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != 201 {
		t.Errorf("status %v", v)
	}
	if s.StatusCode != codes.Unset {
		t.Errorf("status %v", s.StatusCode)
	}
}

func TestHTTPMethod(t *testing.T) {
	for _, tc := range []struct {
		requestMethod string
		wantMethod    string
		wantOriginal  string
	}{
		{requestMethod: "CuStOm", wantMethod: "_OTHER", wantOriginal: "CuStOm"},
		{requestMethod: "QUERY", wantMethod: "QUERY"},
	} {
		t.Run(tc.requestMethod, func(t *testing.T) {
			rec := tracingtest.Install(t)
			h := traced("/orders", http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}))
			h.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(tc.requestMethod, "/orders", nil))

			spans := rec.Spans()
			if len(spans) != 1 {
				t.Fatalf("got %d spans, want 1", len(spans))
			}
			s := spans[0]
			if want := tc.wantMethod + " /orders"; s.Name != want {
				t.Errorf("span name = %q, want %q", s.Name, want)
			}
			if v, _ := s.Attr("http.request.method"); v.AsString() != tc.wantMethod {
				t.Errorf("http.request.method = %q, want %q", v.AsString(), tc.wantMethod)
			}
			if v, ok := s.Attr("http.request.method_original"); ok != (tc.wantOriginal != "") || v.AsString() != tc.wantOriginal {
				t.Errorf("http.request.method_original = %q (present: %t), want %q", v.AsString(), ok, tc.wantOriginal)
			}
		})
	}
}

func TestHTTPStatusAndPanic(t *testing.T) {
	for _, tc := range []struct {
		name       string
		code       int
		panicValue any
		wantError  bool
	}{
		{name: "implicit", code: 0}, {name: "no content", code: 204}, {name: "switch protocols", code: 101},
		{name: "client error", code: 400}, {name: "server error", code: 503, wantError: true},
		{name: "panic", panicValue: "boom", wantError: true}, {name: "abort", panicValue: http.ErrAbortHandler, wantError: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rec := tracingtest.Install(t)
			h := tracing.Middleware(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if tc.panicValue != nil {
					panic(tc.panicValue)
				}
				if tc.code != 0 {
					w.WriteHeader(tc.code)
				} else {
					_, _ = io.WriteString(w, "ok")
				}
			}))
			func() {
				defer func() {
					if got := recover(); got != tc.panicValue {
						t.Errorf("panic = %v, want %v", got, tc.panicValue)
					}
				}()
				h.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest("CUSTOM123", "/private/id", nil))
			}()
			s := rec.Find(t, "_OTHER")
			if (s.StatusCode == codes.Error) != tc.wantError {
				t.Errorf("status %+v", s)
			}
			if _, ok := s.Attr("http.route"); ok {
				t.Error("empty route recorded")
			}
			if tc.panicValue != nil && (len(s.Events) != 1 || s.Events[0].Name != "exception") {
				t.Errorf("events %+v", s.Events)
			}
			if tc.panicValue != nil {
				if _, ok := s.Attr("http.response.status_code"); ok {
					t.Error("unwritten panic status invented")
				}
			} else {
				want := tc.code
				if want == 0 {
					want = 200
				}
				if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != int64(want) {
					t.Errorf("HTTP status %v, want %d", v, want)
				}
			}
		})
	}
}

// bareWriter deliberately has no optional interfaces.
type bareWriter struct {
	header http.Header
	code   int
}

func (w *bareWriter) Header() http.Header { return w.header }
func (w *bareWriter) Write(p []byte) (int, error) {
	if w.code == 0 {
		w.code = 200
	}
	return len(p), nil
}
func (w *bareWriter) WriteHeader(code int) {
	if code >= 200 && w.code == 0 {
		w.code = code
	}
}

type capableWriter struct {
	*bareWriter
	flushed bool
}

func (w *capableWriter) Flush() { w.flushed = true; w.WriteHeader(200) }
func (w *capableWriter) Hijack() (net.Conn, *bufio.ReadWriter, error) {
	return nil, nil, errors.New("hijack test")
}
func (w *capableWriter) ReadFrom(r io.Reader) (int64, error)  { return io.Copy(io.Discard, r) }
func (w *capableWriter) Push(string, *http.PushOptions) error { return http.ErrNotSupported }

func TestHTTPWriterOperations(t *testing.T) {
	for _, full := range []bool{false, true} {
		t.Run(map[bool]string{false: "bare", true: "capable"}[full], func(t *testing.T) {
			rec := tracingtest.Install(t)
			base := &bareWriter{header: http.Header{}}
			var original http.ResponseWriter = base
			if full {
				original = &capableWriter{bareWriter: base}
			}
			h := traced("/stream", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if err := w.(http.Pusher).Push("/asset", nil); !errors.Is(err, http.ErrNotSupported) {
					t.Errorf("Push = %v", err)
				}
				_, _, err := w.(http.Hijacker).Hijack()
				if full {
					if err == nil || err.Error() != "hijack test" {
						t.Errorf("Hijack = %v", err)
					}
					w.(http.Flusher).Flush()
					if !original.(*capableWriter).flushed {
						t.Error("Flush not delegated")
					}
				} else {
					if !errors.Is(err, http.ErrNotSupported) {
						t.Errorf("Hijack = %v", err)
					}
					if err := http.NewResponseController(w).Flush(); !errors.Is(err, http.ErrNotSupported) {
						t.Errorf("Flush = %v", err)
					}
					w.(http.Flusher).Flush() // Unsupported Flush has no effect.
				}
				w.WriteHeader(http.StatusNoContent)
			}))
			h.ServeHTTP(original, httptest.NewRequest("GET", "/stream", nil))
			want := int64(http.StatusNoContent)
			if full {
				want = http.StatusOK
			}
			s := rec.Find(t, "GET /stream")
			if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != want {
				t.Errorf("status %v, want %d", v, want)
			}
			if s.StatusCode != codes.Unset || len(s.Events) != 0 {
				t.Errorf("capability operations changed span: %+v", s)
			}
		})
	}
}

type brokenWriter struct{ *bareWriter }

func (w *brokenWriter) Write([]byte) (int, error) { return 0, io.ErrClosedPipe }

func TestHTTPWriteError(t *testing.T) {
	rec := tracingtest.Install(t)
	h := traced("/broken", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if _, err := w.Write([]byte("body")); !errors.Is(err, io.ErrClosedPipe) {
			t.Errorf("write error %v", err)
		}
	}))
	h.ServeHTTP(&brokenWriter{&bareWriter{header: http.Header{}}}, httptest.NewRequest("GET", "/broken", nil))
	s := rec.Find(t, "GET /broken")
	if s.StatusCode != codes.Error || len(s.Events) != 1 || s.Events[0].Name != "exception" {
		t.Fatalf("write failure: %+v", s)
	}
}

type hijackWriter struct{ *bareWriter }

func (w *hijackWriter) Hijack() (net.Conn, *bufio.ReadWriter, error) { return nil, nil, nil }

func TestHTTPHijackHasNoInventedStatus(t *testing.T) {
	rec := tracingtest.Install(t)
	h := traced("/upgrade", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _, err := http.NewResponseController(w).Hijack()
		if err != nil {
			t.Fatal(err)
		}
	}))
	h.ServeHTTP(&hijackWriter{&bareWriter{header: http.Header{}}}, httptest.NewRequest("GET", "/upgrade", nil))
	s := rec.Find(t, "GET /upgrade")
	if _, ok := s.Attr("http.response.status_code"); ok {
		t.Fatalf("hijacked status: %+v", s)
	}
}

type dedicatedStringWriter struct {
	*bareWriter
	writes, stringWrites int
	text                 string
	stringError          error
}

func (w *dedicatedStringWriter) Write(p []byte) (int, error) {
	w.writes++
	return w.bareWriter.Write(p)
}

func (w *dedicatedStringWriter) WriteString(text string) (int, error) {
	w.stringWrites++
	w.text = text
	w.bareWriter.WriteHeader(http.StatusOK)
	if w.stringError != nil {
		return 2, w.stringError
	}
	return len(text), nil
}

func TestHTTPWriteStringDelegates(t *testing.T) {
	for _, tc := range []struct {
		name    string
		err     error
		written int
	}{
		{name: "success", written: 4},
		{name: "error", err: io.ErrClosedPipe, written: 2},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rec := tracingtest.Install(t)
			original := &dedicatedStringWriter{bareWriter: &bareWriter{header: http.Header{}}, stringError: tc.err}
			h := traced("/text", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				n, err := io.WriteString(w, "text")
				if n != tc.written || !errors.Is(err, tc.err) {
					t.Errorf("WriteString = %d, %v; want %d, %v", n, err, tc.written, tc.err)
				}
				w.WriteHeader(http.StatusServiceUnavailable)
				if n, err := w.Write([]byte("bytes")); n != 5 || err != nil {
					t.Errorf("Write = %d, %v", n, err)
				}
			}))
			h.ServeHTTP(original, httptest.NewRequest("GET", "/text", nil))
			if original.writes != 1 || original.stringWrites != 1 || original.text != "text" {
				t.Errorf("delegation: Write calls=%d WriteString calls=%d text=%q", original.writes, original.stringWrites, original.text)
			}
			s := rec.Find(t, "GET /text")
			if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != 200 {
				t.Errorf("status %v", v)
			}
			if tc.err != nil {
				if s.StatusCode != codes.Error || s.StatusMessage != tc.err.Error() || len(s.Events) != 1 || s.Events[0].Name != "exception" {
					t.Errorf("WriteString error not recorded: status=%v message=%q events=%+v", s.StatusCode, s.StatusMessage, s.Events)
				}
			} else if s.StatusCode != codes.Unset || len(s.Events) != 0 {
				t.Errorf("successful WriteString: %+v", s)
			}
		})
	}
}

func TestHTTPWriteStringFallback(t *testing.T) {
	rec := tracingtest.Install(t)
	h := traced("/text", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if n, err := io.WriteString(w, "text"); n != 0 || !errors.Is(err, io.ErrClosedPipe) {
			t.Errorf("WriteString = %d, %v", n, err)
		}
		w.WriteHeader(http.StatusServiceUnavailable)
	}))
	h.ServeHTTP(&brokenWriter{&bareWriter{header: http.Header{}}}, httptest.NewRequest("GET", "/text", nil))
	s := rec.Find(t, "GET /text")
	if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != 200 {
		t.Errorf("status %v", v)
	}
	if s.StatusCode != codes.Error || len(s.Events) != 1 || s.StatusMessage != io.ErrClosedPipe.Error() {
		t.Errorf("write failure: %+v", s)
	}
}

type pushWriter struct {
	*bareWriter
	target  string
	options *http.PushOptions
}

func (w *pushWriter) Push(target string, options *http.PushOptions) error {
	w.target, w.options = target, options
	return io.ErrClosedPipe
}

func TestHTTPPushDelegation(t *testing.T) {
	rec := tracingtest.Install(t)
	original := &pushWriter{bareWriter: &bareWriter{header: http.Header{}}}
	options := &http.PushOptions{Method: http.MethodGet}
	h := traced("/push", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if err := w.(http.Pusher).Push("/asset", options); !errors.Is(err, io.ErrClosedPipe) {
			t.Errorf("Push = %v", err)
		}
		w.WriteHeader(http.StatusNoContent)
	}))
	h.ServeHTTP(original, httptest.NewRequest("GET", "/push", nil))
	if original.target != "/asset" || original.options != options {
		t.Errorf("Push arguments: %+v", original)
	}
	s := rec.Find(t, "GET /push")
	if v, _ := s.Attr("http.response.status_code"); v.AsInt64() != 204 {
		t.Errorf("status %v", v)
	}
	if s.StatusCode != codes.Unset || len(s.Events) != 0 {
		t.Errorf("push changed span: %+v", s)
	}
}
