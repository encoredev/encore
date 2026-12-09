package tracing_test

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"maps"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"strings"
	"sync"
	"testing"
	"time"

	"google.golang.org/protobuf/encoding/protowire"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/tracing"
)

const httpRuntimeChild = "ENCORE_HTTP_ROUTE_RUNTIME_CHILD"

type orderRequest struct {
	name, method, path, appRoute, schemaRoute string
	query, requestType, requestBody           string
	responseType, responseBody                string
}

func TestHTTPRouteOTLPRoundTrip(t *testing.T) {
	requests := []orderRequest{
		{
			name: "http", method: http.MethodGet, path: "/orders/synthetic",
			appRoute: "/orders/{id}", schemaRoute: "/orders/{schema_id}", query: "token=private-query",
			responseType: "text/plain", responseBody: "synthetic",
		},
		{
			name: "graphql", method: http.MethodPost, path: "/graphql",
			appRoute: "/graphql", schemaRoute: "/graphql",
			requestType: "application/json", requestBody: `{"query":"query GetOrder { order { id } }","operationName":"GetOrder"}`,
			responseType: "application/graphql-response+json", responseBody: `{"data":{"order":{"id":"synthetic"}}}`,
		},
		{
			name: "grpc", method: http.MethodPost, path: "/orders.Orders/Get",
			appRoute: "/orders.Orders/Get", schemaRoute: "/orders.Orders/Get",
			// Uncompressed gRPC frames containing protobuf string field 1.
			requestType: "application/grpc", requestBody: "\x00\x00\x00\x00\x0b\x0a\x09synthetic",
			responseType: "application/grpc", responseBody: "\x00\x00\x00\x00\x07\x0a\x05found",
		},
	}
	if child := os.Getenv(httpRuntimeChild); child != "" {
		name, mode, _ := strings.Cut(child, "/")
		for _, req := range requests {
			if req.name == name {
				serveOrderRequest(t, req, mode != "no_pattern")
				if result := sdkcore.FinishShutdown(); result.Code() != 0 {
					t.Fatalf("runtime shutdown: %+v", result)
				}
				return
			}
		}
		t.Fatalf("unknown runtime child %q", child)
	}

	for _, req := range requests {
		t.Run(req.name, func(t *testing.T) {
			t.Run("deployed_schema", func(t *testing.T) { checkOrderExport(t, req, true, true) })
			t.Run("no_schema", func(t *testing.T) { checkOrderExport(t, req, false, true) })
		})
	}
	// Without either source of route metadata, the span has no http.route.
	t.Run("no_schema_no_pattern", func(t *testing.T) { checkOrderExport(t, requests[0], false, false) })
}

func checkOrderExport(t *testing.T, req orderRequest, deployed, usePattern bool) {
	t.Helper()
	var mu sync.Mutex
	var exports [][]byte
	receiver := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost || r.URL.Path != "/v1/traces" {
			http.NotFound(w, r)
			return
		}
		body, err := io.ReadAll(r.Body)
		if err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		mu.Lock()
		exports = append(exports, body)
		mu.Unlock()
		w.Header().Set("Content-Type", "application/x-protobuf")
	}))
	defer receiver.Close()

	type obj = testruntime.Object
	service := obj{"name": "orders"}
	wantName := req.method
	wantAttrs := map[string]any{"http.request.method": req.method, "http.response.status_code": uint64(http.StatusOK)}
	if usePattern {
		wantAttrs["http.route"] = req.appRoute
		wantName += " " + req.appRoute
	}
	if deployed {
		redaction := obj{"request_headers": []string{"user-agent"}}
		wantName = req.method + " " + req.schemaRoute
		wantAttrs["http.route"] = req.schemaRoute
		wantAttrs["url.path"] = req.path
		wantAttrs["user_agent.original"] = "[REDACTED]"
		if req.name == "http" {
			redaction["path_params"] = []string{"schema_id"}
			redaction["query"] = []string{"token"}
			wantAttrs["url.path"] = "/orders/REDACTED"
			wantAttrs["url.query"] = "token=REDACTED"
		}
		service["routes"] = []obj{{
			"path": req.schemaRoute, "methods": []string{req.method},
			"endpoint": obj{"name": "order", "recording": obj{"redaction": redaction}},
		}}
	}
	config := testruntime.Encode(obj{
		"environment": obj{"app_id": "app", "env_name": "test", "cloud": "local"},
		"deployment": obj{
			"hosted_services":   []obj{service},
			"observability":     obj{"tracing": []obj{{"rid": "traces", "provider": obj{"otlp_http": obj{"endpoint": receiver.URL}}}}},
			"graceful_shutdown": obj{"total": "5s"},
		},
	})
	ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
	defer cancel()
	child := req.name
	if !usePattern {
		child += "/no_pattern"
	}
	cmd := exec.CommandContext(ctx, os.Args[0], "-test.run=^TestHTTPRouteOTLPRoundTrip$")
	cmd.Env = append(os.Environ(), httpRuntimeChild+"="+child, "ENCORE_RUNTIME_CONFIG="+config)
	if output, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("runtime child: %v\n%s", err, output)
	}

	mu.Lock()
	defer mu.Unlock()
	var spans [][]byte
	for _, body := range exports {
		for _, secret := range []string{"synthetic", "private-query", "private-agent"} {
			if bytes.Contains(body, []byte(secret)) {
				t.Errorf("OTLP export contains %q", secret)
			}
		}
		for _, resource := range wireMessages(t, body, 1) {
			for _, scope := range wireMessages(t, resource, 2) {
				if got := string(wireFirst(t, wireFirst(t, scope, 1), 1)); got != "encore.sdk" {
					t.Errorf("OTLP scope = %q, want encore.sdk", got)
				}
				spans = append(spans, wireMessages(t, scope, 2)...)
			}
		}
	}
	if len(spans) != 1 {
		t.Fatalf("exported %d spans, want one", len(spans))
	}
	s := spans[0]
	name, kind := string(wireFirst(t, s, 5)), wireVarint(t, s, 6)
	attrs := map[string]any{}
	for _, attr := range wireMessages(t, s, 9) {
		key, value := string(wireFirst(t, attr, 1)), wireFirst(t, attr, 2)
		switch key {
		case "http.response.status_code":
			attrs[key] = wireVarint(t, value, 3)
		default:
			if text := wireFirst(t, value, 1); text != nil {
				attrs[key] = string(text)
			} else {
				attrs[key] = fmt.Sprintf("<AnyValue %x>", value)
			}
		}
	}
	t.Logf("OTLP span=%q kind=%d attrs=%v", name, kind, attrs)
	if name != wantName || kind != 2 {
		t.Errorf("want SERVER span named %q", wantName)
	}
	// Exact match also excludes rpc.*, GraphQL, and Encore protocol attributes.
	if !maps.Equal(attrs, wantAttrs) {
		t.Errorf("OTLP attrs = %v, want %v", attrs, wantAttrs)
	}
}

func serveOrderRequest(t *testing.T, req orderRequest, usePattern bool) {
	t.Helper()
	grpc := req.name == "grpc"
	protoMajor := 1
	if grpc {
		protoMajor = 2
	}
	var handler http.Handler = http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != req.method || r.URL.Path != req.path || r.URL.RawQuery != req.query || r.UserAgent() != "private-agent" ||
			r.Header.Get("Content-Type") != req.requestType || r.ProtoMajor != protoMajor || (grpc && r.Header.Get("TE") != "trailers") {
			http.Error(w, "unexpected request metadata", http.StatusBadRequest)
			return
		}
		if body, err := io.ReadAll(r.Body); err != nil || string(body) != req.requestBody {
			http.Error(w, "unexpected request body", http.StatusBadRequest)
			return
		}
		if req.name == "http" && usePattern && r.PathValue("id") != "synthetic" {
			http.Error(w, "unexpected path parameter", http.StatusBadRequest)
			return
		}
		w.Header().Set("Content-Type", req.responseType)
		if grpc {
			w.Header().Set("Trailer", "grpc-status")
		}
		if _, err := io.WriteString(w, req.responseBody); err != nil {
			t.Errorf("write response: %v", err)
		}
		if grpc {
			if err := http.NewResponseController(w).Flush(); err != nil {
				t.Errorf("flush gRPC message: %v", err)
			}
			w.Header().Set("grpc-status", "0")
		}
	})
	if usePattern {
		mux := http.NewServeMux()
		mux.Handle(req.method+" "+req.appRoute, handler)
		handler = mux
	}
	server := httptest.NewUnstartedServer(tracing.Middleware(handler))
	if grpc {
		server.EnableHTTP2 = true
		server.StartTLS()
	} else {
		server.Start()
	}
	defer server.Close()
	client := server.Client()
	client.Timeout = 30 * time.Second
	r, err := http.NewRequest(req.method, server.URL+req.path, strings.NewReader(req.requestBody))
	if err != nil {
		t.Fatal(err)
	}
	r.URL.RawQuery = req.query
	r.Header.Set("User-Agent", "private-agent")
	if req.requestType != "" {
		r.Header.Set("Content-Type", req.requestType)
	}
	if grpc {
		r.Header.Set("TE", "trailers")
	}
	resp, err := client.Do(r)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil || resp.StatusCode != http.StatusOK || resp.ProtoMajor != protoMajor || resp.Header.Get("Content-Type") != req.responseType || string(body) != req.responseBody {
		t.Fatalf("%s %s: %s status %d headers %v body %q error %v", req.method, req.path, resp.Proto, resp.StatusCode, resp.Header, body, err)
	}
	if grpc {
		if _, ok := resp.Header["Grpc-Status"]; ok || resp.Trailer.Get("Grpc-Status") != "0" {
			t.Fatalf("want grpc-status=0 only in trailers: headers %v trailers %v", resp.Header, resp.Trailer)
		}
	}
}

func wireVarint(t *testing.T, b []byte, field protowire.Number) uint64 {
	t.Helper()
	for len(b) > 0 {
		num, typ, n := protowire.ConsumeTag(b)
		if n < 0 {
			t.Fatal("invalid OTLP tag")
		}
		b = b[n:]
		if num == field && typ == protowire.VarintType {
			value, n := protowire.ConsumeVarint(b)
			if n < 0 {
				t.Fatal("invalid OTLP varint")
			}
			return value
		}
		n = protowire.ConsumeFieldValue(num, typ, b)
		if n < 0 {
			t.Fatal("invalid OTLP value")
		}
		b = b[n:]
	}
	return 0
}
