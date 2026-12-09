//go:build encore_gateway

package gateway

// A gateway program served in-process by the real core: the gateway variant
// of the library, linked under the encore_gateway tag, in front of a fake
// runtime proxy.

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync"
	"testing"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/encoreenv"
	"sdk.encore.dev/v2/internal/testruntime"
)

type obj = testruntime.Object

var (
	// proxy is the fake runtime proxy every service URL points at.
	proxy *httptest.Server
	// forwarded are the requests the gateway forwarded to it.
	forwarded = make(chan *http.Request, 16)
	// gatewayURL is where the gateway listens.
	gatewayURL string
)

func TestMain(m *testing.M) {
	proxy = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		r.Body = io.NopCloser(bytes.NewReader(body))
		forwarded <- r
		w.Header().Set("Content-Type", "text/plain")
		fmt.Fprintf(w, "hello from %s", r.Header.Get("X-Encore-Service"))
	}))
	defer proxy.Close()

	port := freePort()
	gatewayURL = fmt.Sprintf("http://127.0.0.1:%d", port)
	os.Setenv("ENCORE_GATEWAY_LISTEN", fmt.Sprintf("tcp:127.0.0.1:%d", port))
	encoded := testruntime.Set(obj{
		"environment": obj{
			"app_id": "test-app", "app_slug": "test-app", "env_id": "test-env", "env_name": "test",
			"env_type": "development", "cloud": "local",
		},
		"deployment": obj{
			"deploy_id":       "test-deploy",
			"hosted_services": []obj{{"name": "edge"}},
			"hosted_gateways": []string{"edge"},
			"service_discovery": obj{"services": obj{
				"users": obj{"base_url": proxy.URL + "/users"},
			}},
		},
		"infra": obj{"resources": obj{"gateways": []obj{{
			"rid": "gw:edge", "encore_name": "edge",
			"routes": []obj{{"path": "/users/{id}", "methods": []string{"GET", "POST"}, "service": "users"}},
		}}}},
	})
	encoreenv.Set("ENCORE_RUNTIME_CONFIG", encoded)
	os.Exit(m.Run())
}

func freePort() int {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		panic(err)
	}
	defer l.Close()
	return l.Addr().(*net.TCPAddr).Port
}

func TestAGatewayProgramServesItsMiddlewareThroughTheCore(t *testing.T) {
	var mu sync.Mutex
	var bodies []string
	var completed []*Completed
	// The state each OnComplete saw, which is dropped after.
	states := map[int]any{}
	auth := &Middleware{
		Name: "auth",
		OnRequest: func(ctx context.Context, req *Request) error {
			token, ok := strings.CutPrefix(req.Header("authorization"), "Bearer ")
			if !ok {
				return Reject(Unauthenticated, "missing token")
			}
			req.SetHeader("X-User", token)
			req.SetState(token)
			return Set(req, testCurrentUser, testUser{ID: token})
		},
		OnRequestBody: func(ctx context.Context, req *Request, chunk []byte, end bool) {
			mu.Lock()
			bodies = append(bodies, string(chunk))
			mu.Unlock()
		},
		OnResponse: func(ctx context.Context, req *Request, resp *Response) {
			resp.SetHeader("X-Authenticated-As", req.State().(string))
		},
		OnComplete: func(ctx context.Context, done *Completed) {
			mu.Lock()
			completed = append(completed, done)
			states[done.Status] = done.Request.State()
			mu.Unlock()
		},
	}
	// Takes only OnComplete, for requests with a tenant.
	var audited sync.WaitGroup
	audited.Add(1)
	audit := &Middleware{
		Name:  "audit",
		Match: Header("x-tenant", Present()),
		OnComplete: func(ctx context.Context, done *Completed) {
			if done.Request.Header("x-tenant") == "acme" {
				audited.Done()
			}
		},
	}

	d, err := start([]*Middleware{auth, audit})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := start([]*Middleware{auth}); err == nil {
		t.Error("served twice")
	}

	// Refused: never forwarded.
	resp := do(t, "GET", "/users/7", nil, nil)
	if resp.StatusCode != 401 || !strings.Contains(resp.body, `"code":"unauthenticated"`) {
		t.Errorf("%d %s", resp.StatusCode, resp.body)
	}

	// Let through, edited, with its Request Context.
	resp = do(t, "POST", "/users/7", map[string]string{"Authorization": "Bearer u42", "X-Tenant": "acme"}, []byte("payload"))
	if resp.StatusCode != 200 || resp.body != "hello from users" || resp.Header.Get("X-Authenticated-As") != "u42" {
		t.Errorf("%d %s %v", resp.StatusCode, resp.body, resp.Header)
	}
	select {
	case r := <-forwarded:
		if r.Header.Get("X-User") != "u42" || r.Header.Get("X-Encore-Meta-Ctx-User") != "eyJpZCI6InU0MiJ9" {
			t.Errorf("forwarded %v", r.Header)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("not forwarded")
	}
	if len(forwarded) != 0 {
		t.Error("the refused request was forwarded")
	}
	waitFor(t, &audited)

	// The graceful shutdown: the gateway stops, every hook due is called,
	// and the dispatcher drains before the infrastructure closes.
	if result := sdkcore.FinishShutdown(); result != sdkcore.ShutdownSuccess {
		t.Errorf("shutdown %v", result)
	}
	select {
	case <-d.done:
	default:
		t.Error("the shutdown completed before the hooks drained")
	}
	mu.Lock()
	defer mu.Unlock()
	if strings.Join(bodies, "") != "payload" {
		t.Errorf("bodies %q", bodies)
	}
	if len(completed) != 2 {
		t.Fatalf("%d completed", len(completed))
	}
	byStatus := map[int]*Completed{}
	for _, c := range completed {
		byStatus[c.Status] = c
	}
	if c := byStatus[401]; c == nil || c.RejectedBy != "auth" {
		t.Errorf("refused: %+v", c)
	}
	if c := byStatus[200]; c == nil || c.RejectedBy != "" || c.RequestBodySize != 7 || states[200] != "u42" ||
		c.UpstreamDuration <= 0 || c.Request.Route != "/users/{id}" {
		t.Errorf("served: %+v; state %v", c, states[200])
	}
	if states[401] != nil {
		t.Errorf("a refused request has state %v", states[401])
	}
}

type response struct {
	*http.Response
	body string
}

func do(t *testing.T, method, path string, header map[string]string, body []byte) response {
	t.Helper()
	req, err := http.NewRequest(method, gatewayURL+path, bytes.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	for k, v := range header {
		req.Header.Set(k, v)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	b, _ := io.ReadAll(resp.Body)
	return response{resp, string(b)}
}

func waitFor(t *testing.T, wg *sync.WaitGroup) {
	t.Helper()
	done := make(chan struct{})
	go func() { wg.Wait(); close(done) }()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("timed out")
	}
}
