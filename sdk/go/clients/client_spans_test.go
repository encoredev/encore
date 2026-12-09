package clients_test

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"slices"
	"strings"
	"testing"
	"time"

	"connectrpc.com/connect"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"
	"google.golang.org/protobuf/types/known/emptypb"
	"google.golang.org/protobuf/types/known/wrapperspb"

	"sdk.encore.dev/v2/appruntime/clientrt"
	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/clients/grpcclient"
	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

const (
	callerHeader = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
	callerState  = "encore=r,vendor=1"
	explicit     = "00-11111111111111111111111111111111-2222222222222222-01"
	rpcService   = "shop.v1.Catalog"
	routeHeader  = "x-encore-service"
)

func TestClientSpans(t *testing.T) {
	// Discovery config is process-wide and loaded once.
	const child = "ENCORE_CLIENT_SPANS_TEST_CHILD"
	if os.Getenv(child) == "" {
		ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, os.Args[0], "-test.run=^TestClientSpans$")
		cmd.Env = append(os.Environ(), child+"=1")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("client spans child: %v\n%s", err, out)
		}
		return
	}
	headers := make(chan http.Header, 2)
	external := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		headers <- r.Header.Clone()
	}))
	defer external.Close()
	mux := http.NewServeMux()
	mux.HandleFunc("/redirect", func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, external.URL, http.StatusFound)
	})
	mux.HandleFunc("/internal-redirect", func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, "/private-id", http.StatusFound)
	})
	mux.HandleFunc("/graphql", func(w http.ResponseWriter, r *http.Request) {
		io.WriteString(w, `{"data":{"item":"ok"}}`)
	})
	mux.HandleFunc("/", func(http.ResponseWriter, *http.Request) {})
	mux.HandleFunc("/inventory/items", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusNoContent)
	})
	mux.HandleFunc("/not-found", http.NotFound)
	mux.HandleFunc("/"+rpcService+"/Missing", http.NotFound)
	mux.Handle("/"+rpcService+"/Get", connect.NewUnaryHandler("/"+rpcService+"/Get",
		func(ctx context.Context, req *connect.Request[emptypb.Empty]) (*connect.Response[emptypb.Empty], error) {
			if req.Header().Get("X-Fail") != "" {
				return nil, connect.NewError(connect.CodeNotFound, errors.New("private-id"))
			}
			return connect.NewResponse(&emptypb.Empty{}), nil
		}))
	mux.Handle("/"+rpcService+"/Watch", connect.NewServerStreamHandler("/"+rpcService+"/Watch",
		func(ctx context.Context, req *connect.Request[emptypb.Empty], s *connect.ServerStream[emptypb.Empty]) error {
			if err := s.Send(&emptypb.Empty{}); err != nil {
				return err
			}
			if req.Header().Get("X-Block") != "" {
				<-ctx.Done()
			}
			return nil
		}))
	srv := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		headers <- r.Header.Clone()
		mux.ServeHTTP(w, r)
	}))
	srv.Config.Protocols = new(http.Protocols)
	srv.Config.Protocols.SetHTTP1(true)
	srv.Config.Protocols.SetUnencryptedHTTP2(true)
	srv.Start()
	defer srv.Close()

	type obj = testruntime.Object
	t.Setenv("ENCORE_RUNTIME_CONFIG", testruntime.Encode(obj{
		"environment": obj{"app_id": "app", "env_name": "test", "cloud": "local"},
		"deployment": obj{"service_discovery": obj{"services": obj{
			"catalog":   obj{"base_url": srv.URL},
			"inventory": obj{"base_url": srv.URL + "/inventory"},
		}}},
	}))
	plan := reqctx.NewField[string]("client-span-test", reqctx.FieldConfig{Trace: true})
	ctx := plan.With(t.Context(), "private-value")
	var propagator propagation.TraceContext
	ctx = propagator.Extract(ctx, propagation.MapCarrier{"traceparent": callerHeader, "tracestate": callerState})
	caller := trace.SpanContextFromContext(ctx)
	catalog := clients.NewServiceClient("catalog")
	inventory := clients.NewServiceClient("inventory")
	next := func(t *testing.T) http.Header {
		t.Helper()
		select {
		case h := <-headers:
			return h
		case <-time.After(5 * time.Second):
			t.Fatal("server received no request")
			return nil
		}
	}

	t.Run("HTTP", func(t *testing.T) {
		for _, tc := range []struct {
			name, path, method string
			status             int
			failed             bool
		}{
			{"manual", "/private-id?token=secret", "GET", 200, false},
			{"manual-absolute", inventory.BaseURL() + "/items", "GET", 204, false},
			{"manual-shared-origin", "/items", "GET", 204, false},
			{"openapi", "/not-found", "GET", 404, true},
			{"openapi-override", "/items", "GET", 204, false},
			{"openapi-routing-header", "/inventory/items", "GET", 204, false},
			{"graphql", "/graphql", "POST", 200, false},
			{"failure", "", "_OTHER", 0, true},
			{"internal-redirect", "/internal-redirect", "GET", 302, false},
			{"external-redirect", "/redirect", "GET", 302, false},
		} {
			t.Run(tc.name, func(t *testing.T) {
				rec := tracingtest.Install(t)
				var h http.Header
				var wantRoute []string
				switch tc.name {
				case "openapi-routing-header":
					wantRoute = []string{"billing"}
					opts := []clients.CallOption{clients.WithHeader(routeHeader, "billing")}
					if err := clientrt.CallEmpty(ctx, clientrt.Service("catalog"), nil, opts, &clientrt.Request{Method: tc.method, Path: tc.path}); err != nil {
						t.Fatal(err)
					}
				case "openapi":
					if err := clientrt.CallEmpty(ctx, clientrt.Service("catalog"), nil, nil, &clientrt.Request{Method: "GET", Path: tc.path}); clients.Code(err) != clients.NotFound {
						t.Fatalf("OpenAPI error = %v", err)
					}
				case "openapi-override":
					if err := clientrt.CallEmpty(ctx, clientrt.Service("catalog"), &clients.ClientSettings{BaseURL: inventory.BaseURL()}, nil, &clientrt.Request{Method: "GET", Path: tc.path}); err != nil {
						t.Fatal(err)
					}
				case "graphql":
					if got, err := clientrt.GraphQL[string](ctx, clientrt.Service("catalog"), nil, nil, tc.path, "query { item }", nil, "item", true); err != nil || got != "ok" {
						t.Fatalf("GraphQL = %q, %v", got, err)
					}
				case "failure":
					dialErr := errors.New("transport failed: private-id")
					client := &http.Client{Transport: clients.Transport(roundTripFunc(func(r *http.Request) (*http.Response, error) {
						h = r.Header.Clone()
						return nil, dialErr
					}))}
					req, _ := catalog.NewRequest(ctx, "PRIVATE-METHOD", "/private-id", nil)
					if _, err := client.Do(req); !errors.Is(err, dialErr) {
						t.Fatalf("transport error = %v", err)
					}
				default:
					client := catalog
					if tc.name == "manual-shared-origin" {
						client = inventory
					}
					resp, err := client.Get(ctx, tc.path)
					if err != nil {
						t.Fatal(err)
					}
					resp.Body.Close()
				}
				if h == nil {
					h = next(t)
				}
				if got := h.Values(routeHeader); !slices.Equal(got, wantRoute) {
					t.Errorf("routing header = %q, want %q", got, wantRoute)
				}
				if h.Get("X-Encore-Meta-Ctx-Client-Span-Test") == "" {
					t.Error("service received no Request Context")
				}
				attrs := []attribute.KeyValue{attribute.String("http.request.method", tc.method)}
				if tc.status != 0 {
					attrs = append(attrs, attribute.Int("http.response.status_code", tc.status))
				}
				if tc.status == 302 {
					r := next(t)
					if tc.name == "external-redirect" {
						if r.Get("Traceparent") != "" || r.Get("Tracestate") != "" || r.Get("X-Encore-Meta-Ctx-Client-Span-Test") != "" {
							t.Errorf("external redirect received internal headers: %v", r)
						}
					} else if r.Get("Traceparent") != h.Get("Traceparent") || r.Get("Tracestate") != callerState {
						t.Errorf("internal redirect lost the call's trace context: %v", r)
					}
				}
				checkClientSpan(t, rec, caller, h, tc.method, tc.failed, attrs...)
			})
		}
		t.Run("no span", func(t *testing.T) {
			rec := tracingtest.Install(t)
			unsampled := strings.TrimSuffix(callerHeader, "01") + "00"
			for _, tc := range []struct {
				ctx                    context.Context
				target, sent, received string
			}{
				{ctx, external.URL, "", ""},
				{ctx, "/", explicit, explicit},
				{t.Context(), "/", "", ""},
				{propagator.Extract(t.Context(), propagation.MapCarrier{"traceparent": unsampled}), "/", "", unsampled},
			} {
				req, _ := catalog.NewRequest(tc.ctx, "GET", tc.target, nil)
				if tc.sent != "" {
					req.Header["traceparent"] = []string{tc.sent}
				}
				resp, err := catalog.Do(req)
				if err != nil {
					t.Fatal(err)
				}
				resp.Body.Close()
				if h := next(t); h.Get("Traceparent") != tc.received {
					t.Errorf("traceparent = %q, want %q", h.Get("Traceparent"), tc.received)
				}
			}
			if got := rec.Started(); len(got) != 0 {
				t.Errorf("unexpected spans: %+v", got)
			}
		})
		t.Run("traceparent override", func(t *testing.T) {
			const requestState = "other=1"
			for _, parent := range []struct{ name, header string }{
				{"sampled", callerHeader},
				{"unsampled", strings.TrimSuffix(callerHeader, "01") + "00"},
			} {
				ctx := propagator.Extract(t.Context(), propagation.MapCarrier{"traceparent": parent.header, "tracestate": callerState})
				for _, tc := range []struct{ name, key, value string }{
					{"empty", "Traceparent", ""},
					{"empty noncanonical", "traceparent", ""},
					{"explicit", "traceparent", explicit},
				} {
					t.Run(parent.name+"/"+tc.name, func(t *testing.T) {
						rec := tracingtest.Install(t)
						req, _ := catalog.NewRequest(ctx, "GET", "/", nil)
						req.Header[tc.key] = []string{tc.value}
						req.Header.Set("Tracestate", requestState)
						resp, err := catalog.Do(req)
						if err != nil {
							t.Fatal(err)
						}
						resp.Body.Close()
						h := next(t)
						if len(h.Values("Traceparent")) != 1 {
							t.Fatalf("traceparent values = %q, want exactly one", h.Values("Traceparent"))
						}
						if tc.value == "" && parent.name == "sampled" {
							checkClientSpan(t, rec, caller, h, "GET", false,
								attribute.String("http.request.method", "GET"), attribute.Int("http.response.status_code", 200))
							return
						}
						wantParent, wantState := tc.value, requestState
						if wantParent == "" {
							wantParent, wantState = parent.header, callerState
						}
						if h.Get("Traceparent") != wantParent || h.Get("Tracestate") != wantState || len(rec.Started()) != 0 {
							t.Errorf("traceparent/tracestate = %q/%q and %d spans, want %q/%q and no spans",
								h.Get("Traceparent"), h.Get("Tracestate"), len(rec.Started()), wantParent, wantState)
						}
					})
				}
			}
		})
	})

	t.Run("gRPC", func(t *testing.T) {
		call := grpcclient.Call{Service: clientrt.Service("catalog")}
		for _, tc := range []struct {
			name, method string
			override     bool
			err          clients.ErrCode
			status       int
			opts         []clients.CallOption
		}{
			{"success", "Get", false, clients.OK, 0, nil},
			{"wire error", "Get", false, clients.NotFound, 5, []clients.CallOption{clients.WithHeader("X-Fail", "yes")}},
			{"HTTP error", "Missing", false, clients.Unimplemented, -1, nil},
			{"base URL override", "Get", true, clients.OK, 0, nil},
		} {
			t.Run(tc.name, func(t *testing.T) {
				rec := tracingtest.Install(t)
				c := call
				c.Procedure = "/" + rpcService + "/" + tc.method
				if tc.override {
					c.Service = clientrt.Service("inventory")
					c.Settings = &clients.ClientSettings{BaseURL: srv.URL}
				}
				if _, err := grpcclient.Unary[emptypb.Empty, emptypb.Empty](ctx, c, nil, tc.opts); clients.Code(err) != tc.err {
					t.Fatalf("RPC error = %v, want %s", err, tc.err)
				}
				checkRPCSpan(t, rec, caller, next(t), tc.method, tc.status, tc.err != clients.OK)
			})
		}
		t.Run("routing-header", func(t *testing.T) {
			rec := tracingtest.Install(t)
			c := call
			c.Procedure = "/" + rpcService + "/Get"
			opts := []clients.CallOption{clients.WithHeader(routeHeader, "billing")}
			if _, err := grpcclient.Unary[emptypb.Empty, emptypb.Empty](ctx, c, nil, opts); err != nil {
				t.Fatal(err)
			}
			h := next(t)
			if got := h.Values(routeHeader); !slices.Equal(got, []string{"billing"}) {
				t.Errorf("routing header = %q, want [billing]", got)
			}
			if h.Get("X-Encore-Meta-Ctx-Client-Span-Test") == "" {
				t.Error("service received no Request Context")
			}
			checkRPCSpan(t, rec, caller, h, "Get", 0, false)
		})
		t.Run("no span", func(t *testing.T) {
			rec := tracingtest.Install(t)
			c := call
			c.Procedure = "/" + rpcService + "/Get"
			if _, err := grpcclient.Unary[emptypb.Empty, emptypb.Empty](ctx, c, nil, []clients.CallOption{clients.WithHeader("traceparent", explicit)}); err != nil {
				t.Fatal(err)
			}
			if h := next(t); h.Get("Traceparent") != explicit {
				t.Errorf("explicit RPC traceparent = %q", h.Get("Traceparent"))
			}
			c.Settings = &clients.ClientSettings{BaseURL: external.URL, Transport: http.DefaultTransport}
			if _, err := grpcclient.Unary[emptypb.Empty, emptypb.Empty](ctx, c, nil, nil); err == nil {
				t.Error("external endpoint did not return gRPC status, want failure")
			}
			if h := next(t); h.Get("Traceparent") != "" || len(rec.Started()) != 0 {
				t.Errorf("external RPC: headers %v, spans %+v", h, rec.Started())
			}
		})
		t.Run("stream transport failure", func(t *testing.T) {
			rec := tracingtest.Install(t)
			dialErr := errors.New("transport failed: private-id")
			c := call
			c.Procedure = "/" + rpcService + "/Chat"
			c.Settings = &clients.ClientSettings{Transport: roundTripFunc(func(r *http.Request) (*http.Response, error) {
				defer r.Body.Close()
				// Consume the gRPC prefix and the three-byte protobuf message before failing.
				if _, err := io.CopyN(io.Discard, r.Body, 8); err != nil {
					return nil, err
				}
				headers <- r.Header.Clone()
				return nil, dialErr
			})}
			ctx, cancel := context.WithCancel(ctx)
			defer cancel()
			stream, err := grpcclient.BidiStreaming[wrapperspb.StringValue, emptypb.Empty](ctx, c, nil)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { stream.CloseResponse() })
			if err := stream.Send(wrapperspb.String("x")); err != nil {
				t.Fatalf("Send error = %v", err)
			}
			h := next(t)
			// Connect sends asynchronously; no read, close, or cancellation has run.
			for deadline := time.Now().Add(time.Second); len(rec.Spans()) == 0 && time.Now().Before(deadline); {
				time.Sleep(time.Millisecond)
			}
			checkRPCSpan(t, rec, caller, h, "Chat", -1, true)
			if _, err := stream.Receive(); !errors.Is(err, dialErr) || clients.Code(err) != clients.Unavailable {
				t.Errorf("Receive error = %v, want the original transport failure mapped to Unavailable", err)
			}
			if got := len(rec.Spans()); got != 1 {
				t.Errorf("ended spans after Receive = %d, want 1", got)
			}
		})
		for _, cancelStream := range []bool{false, true} {
			name := "stream EOF"
			if cancelStream {
				name = "stream cancel"
			}
			t.Run(name, func(t *testing.T) {
				rec := tracingtest.Install(t)
				call.Procedure = "/" + rpcService + "/Watch"
				ctx, cancel := context.WithCancel(ctx)
				defer cancel()
				var opts []clients.CallOption
				if cancelStream {
					opts = append(opts, clients.WithHeader("X-Block", "yes"))
				}
				stream, err := grpcclient.ServerStreaming[emptypb.Empty, emptypb.Empty](ctx, call, nil, opts)
				if err != nil {
					t.Fatal(err)
				}
				defer func() {
					cancel()
					stream.Close()
				}()
				if !stream.Receive() {
					t.Fatalf("first Receive failed: %v", stream.Err())
				}
				h := next(t)
				if started, ended := len(rec.Started()), len(rec.Spans()); started != 1 || ended != 0 {
					t.Errorf("after first message: %d started, %d ended; want 1, 0", started, ended)
				}
				status := 0
				if cancelStream {
					status = -1
					cancel() // Do not receive or close to drive span termination.
					for deadline := time.Now().Add(time.Second); len(rec.Spans()) == 0 && time.Now().Before(deadline); {
						time.Sleep(time.Millisecond)
					}
				} else if stream.Receive() || stream.Err() != nil {
					t.Fatalf("stream did not end cleanly: %v", stream.Err())
				}
				checkRPCSpan(t, rec, caller, h, "Watch", status, cancelStream)
			})
		}
	})
}

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func checkRPCSpan(t *testing.T, rec *tracingtest.Recorder, caller trace.SpanContext, header http.Header, method string, status int, failed bool) {
	t.Helper()
	var attrs []attribute.KeyValue
	if status >= 0 {
		attrs = append(attrs, attribute.Int("encore.grpc.status_code", status))
	}
	checkClientSpan(t, rec, caller, header, rpcService+"/"+method, failed, attrs...)
}

func checkClientSpan(t *testing.T, rec *tracingtest.Recorder, caller trace.SpanContext, header http.Header, name string, failed bool, attrs ...attribute.KeyValue) {
	t.Helper()
	started, spans := rec.Started(), rec.Spans()
	if len(started) != 1 || len(spans) != 1 {
		t.Fatalf("%d started, %d ended; want exactly one span", len(started), len(spans))
	}
	s := spans[0]
	if s.ScopeName != "encore.sdk" || s.Kind != trace.SpanKindClient || s.Name != name || s.ParentSpanID != caller.SpanID() || s.TraceID != caller.TraceID() {
		t.Errorf("not a caller-owned CLIENT span named %q: %+v", name, s)
	}
	var propagator propagation.TraceContext
	out := trace.SpanContextFromContext(propagator.Extract(context.Background(), propagation.HeaderCarrier(header)))
	if out.SpanID() != s.SpanID || out.TraceID() != s.TraceID || !out.IsSampled() || out.TraceState().String() != callerState || s.Tracestate != callerState {
		t.Errorf("wire traceparent/tracestate %q/%q do not match span %+v", header.Get("Traceparent"), header.Get("Tracestate"), s)
	}
	if (s.StatusCode == codes.Error) != failed || s.StatusMessage != "" || len(s.Events) != 0 || len(s.Attrs) != len(attrs) {
		t.Errorf("unexpected status, events or attributes: %+v", s)
	}
	for _, a := range attrs {
		if got, ok := s.Attr(a.Key); !ok || got != a.Value {
			t.Errorf("attribute %q = %v, want %v", a.Key, got, a.Value)
		}
	}
}
