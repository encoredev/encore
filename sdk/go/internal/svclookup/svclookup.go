// Package svclookup resolves the base URLs of the app's services, for
// sdk.encore.dev/v2/env's Service and the generated service clients alike,
// and records the origins it returns so sdk.encore.dev/v2/clients' Transport
// knows which requests target an Encore service.
//
// Transport and Wrap are set by sdk.encore.dev/v2/clients when it is
// initialized: the generated clients import it, so they are set before any
// client is used.
package svclookup

import (
	"fmt"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"testing"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/appconf"
)

// Resolve resolves the base URL for the named service, returning ok=false
// when unavailable. Outside Encore, service discovery is not active except
// during tests when sdkcore is available. Overridden in tests.
var Resolve = func(name string) (string, bool, error) {
	if !appconf.UnderEncore() && !(testing.Testing() && sdkcore.Available()) {
		return "", false, nil
	}
	return sdkcore.ServiceURL(name)
}

// BaseURL resolves the named service's base URL, without a trailing slash,
// and records its origin as an internal Encore service origin. It returns an
// error where env.Service panics.
func BaseURL(name string) (string, error) {
	base, ok, err := Resolve(name)
	if err != nil {
		return "", fmt.Errorf("encore: failed to resolve base URL for service %q: %v", name, err)
	}
	if !ok {
		return "", fmt.Errorf("encore: unknown service %q (no base URL configured)", name)
	}
	base = strings.TrimRight(base, "/")
	if u, err := url.Parse(base); err == nil {
		serviceOrigins.Store(OriginOf(u), struct{}{})
	}
	return base, nil
}

// serviceOrigins records the scheme+host+port origins returned by BaseURL so
// clients.Transport knows which outgoing requests target internal Encore
// services.
var serviceOrigins sync.Map // string -> struct{}

// OriginOf returns the normalized "scheme://host:port" origin of u, filling in
// default ports for http and https.
func OriginOf(u *url.URL) string {
	scheme := strings.ToLower(u.Scheme)
	port := u.Port()
	if port == "" {
		switch scheme {
		case "http":
			port = "80"
		case "https":
			port = "443"
		}
	}
	return scheme + "://" + strings.ToLower(u.Hostname()) + ":" + port
}

// IsService reports whether u targets a known Encore service origin resolved
// via BaseURL in this process.
func IsService(u *url.URL) bool {
	if u == nil {
		return false
	}
	_, ok := serviceOrigins.Load(OriginOf(u))
	return ok
}

// Transport is the transport every clients.ServiceClient shares, so they
// share its connections.
var Transport http.RoundTripper

// Wrap is clients.Transport: base, sending the trace and Request Context.
var Wrap func(base http.RoundTripper) http.RoundTripper
