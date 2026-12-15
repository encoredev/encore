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

// Resolve overrides service discovery in tests. Its results are never cached.
var Resolve func(name string) (string, bool, error)

type address struct {
	base   string
	parsed *url.URL
}

// The SDK core's service addresses are fixed for the life of the process.
// Only publish an address once its origin is known to clients.Transport.
var addresses sync.Map // string -> address

func lookup(name string) (address, error) {
	if Resolve != nil {
		return resolveAddress(name, Resolve)
	}
	if v, ok := addresses.Load(name); ok {
		return v.(address), nil
	}
	addr, err := resolveAddress(name, resolveService)
	if addr.parsed != nil {
		addresses.Store(name, addr)
	}
	return addr, err
}

func resolveAddress(name string, resolve func(string) (string, bool, error)) (address, error) {
	base, ok, err := resolve(name)
	if err != nil {
		return address{}, fmt.Errorf("encore: failed to resolve base URL for service %q: %v", name, err)
	}
	if !ok {
		return address{}, fmt.Errorf("encore: unknown service %q (no base URL configured)", name)
	}
	addr := address{base: strings.TrimRight(base, "/")}
	if u, err := url.Parse(addr.base); err == nil {
		serviceOrigins.Store(OriginOf(u), struct{}{})
		if addr.base != "" {
			addr.parsed = u
		}
	}
	return addr, nil
}

func resolveService(name string) (string, bool, error) {
	if !appconf.UnderEncore() && !(testing.Testing() && sdkcore.Available()) {
		return "", false, nil
	}
	return sdkcore.ServiceURL(name)
}

// BaseURL resolves the named service's base URL, without a trailing slash,
// and records its origin as an internal Encore service origin.
func BaseURL(name string) (string, error) {
	addr, err := lookup(name)
	return addr.base, err
}

// URL is BaseURL as a parsed URL that the caller can modify.
func URL(name string) (*url.URL, error) {
	addr, err := lookup(name)
	if addr.parsed == nil {
		return nil, err
	}
	u := *addr.parsed
	if u.User != nil {
		user := *u.User
		u.User = &user
	}
	return &u, nil
}

// serviceOrigins records the scheme+host+port origins returned by lookup so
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
// via BaseURL or URL in this process.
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
