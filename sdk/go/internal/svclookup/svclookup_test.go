package svclookup

import (
	"net/url"
	"testing"
)

func TestOrigins(t *testing.T) {
	for _, tc := range []struct{ a, b string }{
		{"http://LocalHost/x", "http://localhost:80/y"},
		{"https://egress", "HTTPS://egress:443"},
		{"http://[::1]:9000/a", "http://[::1]:9000"},
	} {
		a, _ := url.Parse(tc.a)
		b, _ := url.Parse(tc.b)
		if OriginOf(a) != OriginOf(b) {
			t.Errorf("%s and %s are of different origins: %s, %s", tc.a, tc.b, OriginOf(a), OriginOf(b))
		}
	}
	a, _ := url.Parse("http://localhost:4000")
	b, _ := url.Parse("http://localhost:4001")
	if OriginOf(a) == OriginOf(b) {
		t.Error("different ports are the same origin")
	}
}

func TestBaseURLRecordsOrigin(t *testing.T) {
	prev := Resolve
	Resolve = func(name string) (string, bool, error) { return "http://svc.test:4000/" + name + "/", true, nil }
	t.Cleanup(func() { Resolve = prev })

	got, err := BaseURL("billing")
	if err != nil || got != "http://svc.test:4000/billing" {
		t.Fatalf(`BaseURL("billing") = %q, %v`, got, err)
	}
	u, _ := url.Parse("http://SVC.test:4000/other")
	if !IsService(u) {
		t.Error("the origin of a resolved service is not a service's")
	}
	u, _ = url.Parse("http://svc.test:4001")
	if IsService(u) {
		t.Error("another port is a service's")
	}
}
