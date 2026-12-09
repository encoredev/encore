package tracing_test

import (
	"go.opentelemetry.io/otel/attribute"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"testing"

	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/tracing"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

func TestHTTPRedactedTarget(t *testing.T) {
	if os.Getenv("HTTP_REDACTION_CHILD") != "1" {
		type obj = testruntime.Object
		config := testruntime.Encode(obj{
			"environment": obj{"app_id": "app", "env_name": "test", "cloud": "local"},
			"deployment": obj{"hosted_services": []obj{{"name": "app", "routes": []obj{{
				"path": "/private/{id}", "methods": []string{"GET"},
				"endpoint": obj{"name": "private", "recording": obj{"redaction": obj{"path_params": []string{"id"}, "query": []string{"token"}, "request_headers": []string{"user-agent"}}}},
			}}}}},
		})
		cmd := exec.Command(os.Args[0], "-test.run=^TestHTTPRedactedTarget$")
		cmd.Env = append(os.Environ(), "HTTP_REDACTION_CHILD=1", "ENCORE_RUNTIME_CONFIG="+config)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("child: %v\n%s", err, out)
		}
		return
	}
	for _, tc := range []struct{ name, target, route, wantRoute, wantPath string }{
		{"resolved", "/private/synthetic-secret?token=secret", "/wrong/{id}", "/private/{id}", "/private/REDACTED"},
		{"fallback", "/unknown/synthetic-secret?token=secret", "/unknown/{id}", "/unknown/{id}", ""},
		{"empty", "/unknown/synthetic-secret?token=secret", "", "", ""},
		{"unsafe template", "/unknown/synthetic-secret?token=secret", "/unknown?token=secret", "", ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rec := tracingtest.Install(t)
			r := httptest.NewRequest("GET", tc.target, nil)
			r.Header.Set("User-Agent", "synthetic-agent")
			// A route the handler names, as for a router other than a
			// ServeMux; deployed policy's wins.
			h := tracing.Middleware(http.HandlerFunc(func(_ http.ResponseWriter, got *http.Request) {
				if got.URL.RequestURI() != tc.target || got.UserAgent() != "synthetic-agent" {
					t.Error("handler request changed")
				}
				tracing.SetRoute(got.Context(), tc.route)
			}))
			h.ServeHTTP(httptest.NewRecorder(), r)
			spans := rec.Spans()
			if len(spans) != 1 {
				t.Fatalf("spans: %v", spans)
			}
			s := spans[0]
			wantName := "GET"
			if tc.wantRoute != "" {
				wantName += " " + tc.wantRoute
			}
			if s.Name != wantName {
				t.Errorf("name = %q, want %q", s.Name, wantName)
			}
			for key, want := range map[string]string{"http.route": tc.wantRoute, "url.path": tc.wantPath} {
				got, ok := s.Attr(attribute.Key(key))
				if ok != (want != "") || got.AsString() != want {
					t.Errorf("%s = %v (present %v), want %q", key, got, ok, want)
				}
			}
			if tc.wantPath != "" {
				for key, want := range map[string]string{"user_agent.original": "[REDACTED]", "url.query": "token=REDACTED"} {
					if got, ok := s.Attr(attribute.Key(key)); !ok || got.AsString() != want {
						t.Errorf("%s = %v, want %q", key, got, want)
					}
				}
			}
			keys := []string{"url.full"}
			if tc.wantPath == "" {
				keys = append(keys, "user_agent.original", "url.query")
			}
			for _, key := range keys {
				if _, ok := s.Attr(attribute.Key(key)); ok {
					t.Errorf("unsafe attribute %s", key)
				}
			}
			if r.URL.RequestURI() != tc.target || r.UserAgent() != "synthetic-agent" {
				t.Error("original request changed")
			}
		})
	}
}
