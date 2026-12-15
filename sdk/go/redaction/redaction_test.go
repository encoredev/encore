package redaction

import (
	"net/http"
	"os"
	"os/exec"
	"reflect"
	"testing"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testruntime"
)

func TestMain(m *testing.M) {
	if os.Getenv("REDACTION_NO_RUNTIME") == "1" {
		os.Setenv("ENCORE_RUNTIME_CONFIG", "invalid-config")
		os.Exit(m.Run())
	}
	type obj = testruntime.Object
	testruntime.Set(obj{
		"environment": obj{"app_id": "app", "env_name": "test", "env_type": "development", "cloud": "local"},
		"deployment": obj{"hosted_services": []obj{{"name": "app", "routes": []obj{{
			"path": "/private/{id}", "methods": []string{"GET"},
			"endpoint": obj{"name": "private", "recording": obj{"redaction": obj{
				"path_params": []string{"id"}, "request_headers": []string{"user-agent"},
			}}},
		}, {
			"path": "/sensitive/{id}", "methods": []string{"GET"},
			"endpoint": obj{"name": "sensitive", "recording": obj{"sensitive": obj{}}},
		}, {
			"path": "/probe.Check/Run", "methods": []string{"POST"},
			"endpoint": obj{"name": "run", "recording": obj{"redaction": obj{
				"request":  []obj{{"rules": obj{"protobuf": obj{"paths": []obj{{"elements": []obj{{"field_number": 1, "field_type": "string"}}}}}}}},
				"response": []obj{{"rules": obj{"protobuf": obj{"paths": []obj{{"elements": []obj{{"field_number": 1, "field_type": "string"}}}}}}}},
			}}},
		}}}}},
	})
	os.Exit(m.Run())
}

func TestDeployedRedaction(t *testing.T) {
	sdk := New()
	request := sdk.HTTP("GET", "/private/synthetic-secret")
	target, err := request.RequestURL()
	if err != nil || target.Path == nil || *target.Path != "/private/REDACTED" {
		t.Fatalf("unexpected redacted URL: %v (%v)", target, err)
	}
	original := http.Header{"User-Agent": {"synthetic-agent"}, "X-Other": {"ok", "two"}}
	safe, err := request.Request(HTTPInput{Headers: original})
	if err != nil || safe.Headers.Get("User-Agent") != "[REDACTED]" || len(safe.Headers.Values("X-Other")) != 2 {
		t.Fatalf("unexpected redacted headers: %v (%v)", safe, err)
	}
	if safe.Body != nil {
		t.Fatal("absent body captured")
	}
	if target.Route == nil || *target.Route != "/private/{id}" {
		t.Fatalf("route = %v", target.Route)
	}
	if original.Get("User-Agent") != "synthetic-agent" {
		t.Fatal("original headers changed")
	}
	for _, redact := range []func([]byte) (Payload, error){
		sdk.Topic("unknown").Publish,
		func(original []byte) (Payload, error) {
			return sdk.Topic("unknown").Delivery("worker", original)
		},
	} {
		result, err := redact([]byte("synthetic"))
		if err != nil || result.Kind != Omit || result.Body != nil {
			t.Fatalf("unexpected undeclared topic result: %v (%v)", result, err)
		}
	}
}

func TestUnavailableRuntimeReturnsError(t *testing.T) {
	if os.Getenv("REDACTION_NO_RUNTIME") != "1" {
		cmd := exec.Command(os.Args[0], "-test.run=^TestUnavailableRuntimeReturnsError$")
		cmd.Env = append(os.Environ(), "REDACTION_NO_RUNTIME=1")
		if output, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("subprocess: %v\n%s", err, output)
		}
		return
	}
	if got := sdkcore.RedactHTTPSpan("GET", "/private/secret", "private"); got != (sdkcore.HTTPSpanAttrs{}) {
		t.Errorf("unexpected span attributes without runtime: %+v", got)
	}
	target, err := New().HTTP("GET", "/private/secret").RequestURL()
	if err == nil || target.Path != nil || target.Route != nil || target.Query != nil {
		t.Fatalf("URL = %v, error = %v", target, err)
	}
}

func TestHTTPOptionalBody(t *testing.T) {
	h := New().HTTP("GET", "/private/secret")
	for _, body := range [][]byte{nil, {}} {
		for _, exchange := range []func(HTTPInput) (HTTPResult, error){h.Request, h.Response} {
			out, err := exchange(HTTPInput{Body: body})
			if err != nil {
				t.Fatal(err)
			}
			if (out.Body == nil) != (body == nil) {
				t.Fatalf("body %v: payload = %+v", body, out.Body)
			}
		}
	}
}

func TestInvalidUTF8HeaderFailsClosed(t *testing.T) {
	out, err := New().HTTP("GET", "/private/secret").Request(HTTPInput{
		Headers: http.Header{"X-Invalid": {"\xff"}},
	})
	if err == nil || out.Headers != nil || out.Body != nil {
		t.Fatalf("invalid header: result = %+v, err = %v", out, err)
	}
}

func TestHeaderWireEncoding(t *testing.T) {
	original := http.Header{"X-Text": {"café"}, "X-Multi": {"one", "two"}}
	safe := decodeHeaders(encodeHeaders(original))
	if !reflect.DeepEqual(safe, original) {
		t.Fatalf("round trip = %v", safe)
	}
	safe.Set("X-Multi", "changed")
	if original.Get("X-Multi") != "one" {
		t.Fatal("original changed")
	}
	if got := encodeHeaders(nil); got == nil || len(got) != 0 {
		t.Fatalf("empty headers = %v", got)
	}
}

// Compare the server span adapter with the two public redaction operations
// it replaces. Invalid agents must not suppress a valid redacted URL.
func TestHTTPSpanRedaction(t *testing.T) {
	for _, tc := range []struct{ method, target, agent string }{
		{"GET", "/private/42?token=secret&sort=asc", "secret"},
		{"GET", "/private/42", ""},
		{"GET", "/private/42", "bad\r\nvalue"},
		{"GET", "/private/42", "invalid\xff"},
		{"POST", "/probe.Check/Run?label=%26", "café"},
		{"GET", "/sensitive/secret?token=secret", "secret"},
		{"GET", "/unknown", "agent"},
		{"GET", "/private/42#invalid", "agent"},
		{"GET", "https://example.com", "agent"},
		{"BAD METHOD", "/private/42", "agent"},
	} {
		h := New().HTTP(tc.method, tc.target)
		var want sdkcore.HTTPSpanAttrs
		if url, err := h.RequestURL(); err == nil {
			if url.Route != nil {
				want.Matched = true
				want.Route = *url.Route
			}
			if url.Path != nil {
				want.Path = *url.Path
			}
			if url.Query != nil {
				want.Query = *url.Query
			}
			if tc.agent != "" {
				safe, err := h.Request(HTTPInput{Headers: http.Header{"User-Agent": {tc.agent}}})
				if err == nil {
					want.UserAgent = safe.Headers.Get("User-Agent")
				}
			}
		}
		if got := sdkcore.RedactHTTPSpan(tc.method, tc.target, tc.agent); got != want {
			t.Errorf("%s %q agent %q: got %+v, want %+v", tc.method, tc.target, tc.agent, got, want)
		}
	}
}
