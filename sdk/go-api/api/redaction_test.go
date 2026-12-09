package api

import (
	"net/http"
	"net/http/httptest"
	"testing"

	"go.opentelemetry.io/otel/attribute"
)

func TestRequestAttrsRedactWithoutChangingTraffic(t *testing.T) {
	r := httptest.NewRequest("GET", "/private/synthetic-secret?token=secret", nil)
	r.Header.Set("User-Agent", "synthetic-agent")
	attrs := requestAttrs(r, &EndpointInfo{Path: "/private/{id}"})
	values := make(map[attribute.Key]string)
	for _, a := range attrs {
		values[a.Key] = a.Value.AsString()
	}
	if values["url.path"] != "/private/REDACTED" {
		t.Errorf("path = %q", values["url.path"])
	}
	if values["user_agent.original"] != "[REDACTED]" {
		t.Errorf("user-agent = %q", values["user_agent.original"])
	}
	if r.URL.RequestURI() != "/private/synthetic-secret?token=secret" || r.UserAgent() != "synthetic-agent" {
		t.Fatal("request changed")
	}
}

func TestRequestAttrsFailClosed(t *testing.T) {
	for _, test := range []struct{ name, method, header string }{
		{"target error", "invalid method", "synthetic-agent"},
		{"header error", http.MethodGet, "synthetic-agent\ninvalid"},
	} {
		t.Run(test.name, func(t *testing.T) {
			r := httptest.NewRequest("GET", "/private/synthetic-secret", nil)
			r.Method = test.method
			r.Header.Set("User-Agent", test.header)
			for _, a := range requestAttrs(r, &EndpointInfo{Path: "/private/{id}"}) {
				if (test.name == "target error" && a.Key == "url.path") || a.Key == "user_agent.original" {
					t.Errorf("unsafe attribute: %v", a)
				}
			}
			if r.UserAgent() != test.header || r.URL.Path != "/private/synthetic-secret" {
				t.Fatal("request changed")
			}
		})
	}
}

func TestRedactedSpanPreservesEndpointTraffic(t *testing.T) {
	rec := installTracing(t)
	apiDef := Service[*testService]{
		Routes: Routes[*testService]{
			"GET /private/{id}": {Handle: Handler((*testService).Get)},
		},
	}
	s := apiDef.Bind(&testService{})
	s.Use(func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.RequestURI() != "/private/42?fields=secret" || r.UserAgent() != "synthetic-agent" {
				t.Error("middleware received redacted traffic")
			}
			next.ServeHTTP(w, r)
		})
	})
	r := httptest.NewRequest("GET", "/private/42?fields=secret", nil)
	r.Header.Set("User-Agent", "synthetic-agent")
	result := decodeJSON[UserResponse](t, do(t, s, r))
	if result.ID != 42 || result.Name != "secret|||||" {
		t.Fatalf("endpoint result: %+v", result)
	}
	span := rec.Find(t, "GET /private/{id}")
	if agent, ok := span.Attr("user_agent.original"); !ok || agent.AsString() != "[REDACTED]" {
		t.Errorf("User-Agent = %v", agent)
	}
	for key, want := range map[attribute.Key]string{"url.path": "/private/REDACTED", "url.query": "fields=REDACTED"} {
		got, ok := span.Attr(key)
		if !ok || got.AsString() != want {
			t.Errorf("%s = %v, want %s", key, got, want)
		}
	}
}

func TestUnmatchedRequestOmitsPathAndUserAgent(t *testing.T) {
	r := httptest.NewRequest("GET", "/unmatched/synthetic-secret", nil)
	r.Header.Set("User-Agent", "synthetic-agent")
	for _, a := range requestAttrs(r, nil) {
		if a.Key == "url.path" || a.Key == "user_agent.original" {
			t.Errorf("unsafe attribute: %v", a)
		}
	}
}
