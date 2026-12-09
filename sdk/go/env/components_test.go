package env

import (
	"strings"
	"testing"

	"sdk.encore.dev/v2/internal/svclookup"
)

func recovered(f func()) (msg string) {
	defer func() {
		if r := recover(); r != nil {
			msg, _ = r.(string)
		}
	}()
	f()
	return ""
}

func TestService(t *testing.T) {
	prev := svclookup.Resolve
	svclookup.Resolve = func(name string) (string, bool, error) {
		u, ok := map[string]string{
			"a": "http://localhost:4000",
			"b": "http://localhost:4000/b/",
		}[name]
		return u, ok, nil
	}
	t.Cleanup(func() { svclookup.Resolve = prev })

	for name, want := range map[string]string{
		"a": "http://localhost:4000",
		"b": "http://localhost:4000/b",
	} {
		svc := Service(name)
		if got := svc.URL.String(); svc.Name != name || got != want {
			t.Errorf("Service(%q) = %q at %q, want %q", name, svc.Name, got, want)
		}
	}
	if msg := recovered(func() { Service("c") }); !strings.Contains(msg, `unknown service "c"`) {
		t.Errorf(`Service("c") panicked with %q, want an unknown service`, msg)
	}
}

// A gateway the environment gives no origins is configured wrong: Gateway
// panics rather than hand back an empty URL.
func TestGatewayWithoutOrigins(t *testing.T) {
	prev := components
	components = func() componentSet {
		return componentSet{gateways: map[string]*GatewayMeta{"public": {Name: "public"}}}
	}
	t.Cleanup(func() { components = prev })

	if msg := recovered(func() { Gateway("public") }); !strings.Contains(msg, "no origins") {
		t.Errorf(`Gateway("public") panicked with %q, want no origins`, msg)
	}
}

func TestParseURLStripsTrailingSlashes(t *testing.T) {
	u := parseURL("https://api.example.com/")
	if got := u.String(); got != "https://api.example.com" {
		t.Errorf("parseURL = %q", got)
	}
}
