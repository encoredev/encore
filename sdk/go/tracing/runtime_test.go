package tracing_test

import (
	"bufio"
	"bytes"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"google.golang.org/protobuf/encoding/protowire"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/internal/teststop"
	"sdk.encore.dev/v2/storage/redis"
	"sdk.encore.dev/v2/tracing"
)

// The real runtime exports infrastructure children of both span APIs over OTLP.
func TestRuntimeInfrastructureContinuesBothSpanAPIs(t *testing.T) {
	const child = "ENCORE_TRACING_RUNTIME_CHILD"
	if os.Getenv(child) == "1" {
		db := redis.NewDatabase("telemetry", redis.DatabaseConfig{})
		h := traced("/orders/{id}", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.RequestURI() != "/orders/go-e2e-private?token=go-e2e-query" || r.UserAgent() != "go-e2e-agent" {
				t.Fatal("handler request was modified")
			}
			ctx, native := tracing.Start(r.Context(), "native")
			defer native.End()
			if _, err := db.String.Incr(ctx, "native", 1); err != nil {
				t.Fatal(err)
			}
			ctx, explicit := tracing.TracerProvider().Tracer("explicit").Start(ctx, "explicit")
			defer explicit.End()
			if _, err := db.String.Incr(ctx, "explicit", 1); err != nil {
				t.Fatal(err)
			}
			_, inner := tracing.Start(ctx, "inner")
			inner.End()
			w.WriteHeader(201)
		}))
		req := httptest.NewRequest("POST", "/orders/go-e2e-private?token=go-e2e-query", nil)
		req.Header.Set("User-Agent", "go-e2e-agent")
		req.Header.Set("traceparent", "00-0102030405060708090a0b0c0d0e0f10-1112131415161718-01")
		h.ServeHTTP(httptest.NewRecorder(), req)
		// Before it says it is ready: the stop signal begins Encore's
		// shutdown, which exports the spans and exits.
		sdkcore.WatchShutdownSignals()
		fmt.Println("ready")
		select {}
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go answerRedis(conn)
		}
	}()
	var mu sync.Mutex
	var bodies [][]byte
	receiver := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		b, _ := io.ReadAll(r.Body)
		if r.URL.Path == "/v1/traces" {
			mu.Lock()
			bodies = append(bodies, b)
			mu.Unlock()
		}
	}))
	defer receiver.Close()
	type obj = testruntime.Object
	config := testruntime.Encode(obj{
		"environment": obj{"app_id": "app", "env_name": "test", "cloud": "local"},
		"deployment": obj{
			"hosted_services": []obj{{"name": "telemetry", "routes": []obj{{
				"path": "/orders/{id}", "methods": []string{"POST"},
				"endpoint": obj{"name": "orders", "recording": obj{"redaction": obj{"path_params": []string{"id"}, "query": []string{"token"}, "request_headers": []string{"user-agent"}}}},
			}}}},
			"observability":     obj{"tracing": []obj{{"rid": "traces", "provider": obj{"otlp_http": obj{"endpoint": receiver.URL}}}}},
			"graceful_shutdown": obj{"total": "5s"},
		},
		"infra": obj{
			"resources": obj{"redis_clusters": []obj{{
				"rid": "redis", "servers": []obj{{"rid": "server", "host": ln.Addr().String(), "kind": "primary"}},
				"databases": []obj{{"rid": "db", "encore_name": "telemetry", "conn_pools": []obj{{"role_rid": "role", "max_connections": 2}}}},
			}}},
			"credentials": obj{"redis_roles": []obj{{"rid": "role"}}},
		},
	})
	cmd := teststop.Command(os.Args[0], "-test.run=^TestRuntimeInfrastructureContinuesBothSpanAPIs$", "-test.timeout=25s")
	cmd.Env = append(os.Environ(), child+"=1", "ENCORE_RUNTIME_CONFIG="+config)
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = cmd.Process.Kill()
		_ = cmd.Wait()
	}()
	ready := make(chan bool, 1)
	go func() {
		lines := bufio.NewScanner(stdout)
		for lines.Scan() {
			if lines.Text() == "ready" {
				ready <- true
				return
			}
		}
		ready <- false
	}()
	select {
	case ok := <-ready:
		if !ok {
			t.Fatalf("child exited: %v\n%s", cmd.Wait(), stderr.String())
		}
	case <-time.After(20 * time.Second):
		t.Fatal("child not ready")
	}
	if err := teststop.Signal(cmd.Process); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("child: %v\n%s", err, stderr.String())
		}
	case <-time.After(15 * time.Second):
		t.Fatal("child did not drain")
	}
	mu.Lock()
	defer mu.Unlock()
	spans := map[string]wireSpan{}
	var infra []wireSpan
	for _, body := range bodies {
		for _, secret := range []string{"go-e2e-private", "go-e2e-query", "go-e2e-agent"} {
			if bytes.Contains(body, []byte(secret)) {
				t.Fatal("OTLP export contains a private request value")
			}
		}
		for _, resource := range wireMessages(t, body, 1) {
			for _, scope := range wireMessages(t, resource, 2) {
				for _, b := range wireMessages(t, scope, 2) {
					s := wireSpan{traceID: string(wireFirst(t, b, 1)), spanID: string(wireFirst(t, b, 2)), parent: string(wireFirst(t, b, 4)), name: string(wireFirst(t, b, 5))}
					if s.name == "POST /orders/{id}" {
						found := false
						for _, attr := range wireMessages(t, b, 9) {
							if string(wireFirst(t, attr, 1)) == "url.path" {
								found = string(wireFirst(t, wireFirst(t, attr, 2), 1)) == "/orders/REDACTED"
							}
						}
						if !found {
							t.Fatal("server span has no redacted path")
						}
					}
					spans[s.name] = s
					// Infrastructure spans have the parent of the corresponding API call.
					if s.name != "POST /orders/{id}" && s.name != "native" && s.name != "explicit" && s.name != "inner" {
						infra = append(infra, s)
					}
				}
			}
		}
	}
	server, native, explicit, inner := spans["POST /orders/{id}"], spans["native"], spans["explicit"], spans["inner"]
	remoteTraceID := remoteParent(t).TraceID()
	if server.spanID == "" || native.parent != server.spanID || explicit.parent != native.spanID || inner.parent != explicit.spanID || server.traceID != string(remoteTraceID[:]) {
		t.Fatalf("ancestry: %+v", spans)
	}
	nativeInfra, explicitInfra := false, false
	for _, s := range infra {
		if s.traceID != server.traceID {
			t.Errorf("infrastructure trace: %+v", s)
		}
		nativeInfra = nativeInfra || s.parent == native.spanID
		explicitInfra = explicitInfra || s.parent == explicit.spanID
	}
	if !nativeInfra || !explicitInfra {
		t.Fatalf("infrastructure children native=%v explicit=%v; spans=%+v infra=%+v", nativeInfra, explicitInfra, spans, infra)
	}
}

type wireSpan struct{ name, traceID, spanID, parent string }

func wireMessages(t *testing.T, b []byte, field protowire.Number) [][]byte {
	t.Helper()
	var out [][]byte
	for len(b) > 0 {
		num, typ, n := protowire.ConsumeTag(b)
		if n < 0 {
			t.Fatal("invalid OTLP tag")
		}
		b = b[n:]
		if typ == protowire.BytesType {
			value, n := protowire.ConsumeBytes(b)
			if n < 0 {
				t.Fatal("invalid OTLP bytes")
			}
			if num == field {
				out = append(out, value)
			}
			b = b[n:]
		} else {
			n := protowire.ConsumeFieldValue(num, typ, b)
			if n < 0 {
				t.Fatal("invalid OTLP value")
			}
			b = b[n:]
		}
	}
	return out
}

func wireFirst(t *testing.T, b []byte, field protowire.Number) []byte {
	if values := wireMessages(t, b, field); len(values) > 0 {
		return values[0]
	}
	return nil
}

// answerRedis handles connection setup and INCRBY, not Redis semantics.
func answerRedis(conn net.Conn) {
	defer conn.Close()
	r := bufio.NewReader(conn)
	for {
		line, err := r.ReadString('\n')
		if err != nil {
			return
		}
		if !strings.HasPrefix(line, "*") {
			return
		}
		count, err := strconv.Atoi(strings.TrimSpace(line[1:]))
		if err != nil || count < 1 {
			return
		}
		args := make([]string, count)
		for i := range args {
			line, err = r.ReadString('\n')
			if err != nil || !strings.HasPrefix(line, "$") {
				return
			}
			size, err := strconv.Atoi(strings.TrimSpace(line[1:]))
			if err != nil || size < 0 {
				return
			}
			value := make([]byte, size+2)
			if _, err = io.ReadFull(r, value); err != nil {
				return
			}
			args[i] = string(value[:size])
		}
		reply := "+OK\r\n"
		if args[0] == "PING" {
			reply = "+PONG\r\n"
		}
		if args[0] == "INCRBY" {
			reply = ":1\r\n"
		}
		if _, err := io.WriteString(conn, reply); err != nil {
			return
		}
	}
}
