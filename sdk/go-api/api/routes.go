package api

import (
	"encoding/json/v2"
	"errors"
	"fmt"
	"slices"
	"strings"
	"sync"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/appconf"
)

// route is a route of a service the process serves, as the runtime config
// gives it (crates/encore_sdk_core/src/ffi/api.rs).
type route struct {
	Service string `json:"service"`
	// Path is in matchit syntax: /users/{id}, /files/{*rest}.
	Path string `json:"path"`
	// Methods are uppercase; none is every method.
	Methods  []string `json:"methods"`
	Endpoint string   `json:"endpoint"`
	// Handler is the method or function serving an API Framework endpoint,
	// empty for any other endpoint.
	Handler   string `json:"handler"`
	Sensitive bool   `json:"sensitive"`
	// BodyLimit is the most bytes a request's body may hold; nil for no
	// limit.
	BodyLimit *uint64 `json:"body_limit"`
	// Tags holds the endpoint's effective key-value tags (Domain -> Service -> Endpoint).
	Tags map[string]string `json:"tags"`
	// ExposedOn lists the gateway names exposing this route.
	ExposedOn []string `json:"exposed_on"`
	Raw       bool     `json:"raw"`
	Stream    bool     `json:"stream"`
}

// errOutsideEncore is returned by loadRoutes when running outside Encore.
var errOutsideEncore = errors.New("outside Encore")

// loadRoutes returns the routes of the services the process serves.
// Replaced by tests.
var loadRoutes = func() ([]route, error) {
	if !appconf.UnderEncore() {
		return nil, errOutsideEncore
	}
	b, err := sdkcore.APIRoutesJSON()
	if err != nil {
		return nil, fmt.Errorf("the runtime has no routes: %w", err)
	}
	var routes []route
	if err := json.Unmarshal(b, &routes); err != nil {
		return nil, fmt.Errorf("the runtime's routes cannot be decoded: %w", err)
	}
	return routes, nil
}

var runtimeRoutes = sync.OnceValues(func() ([]route, error) { return loadRoutes() })

// routeMatches reports whether an Encore runtime route matches an endpoint
// bound on a Server (by canonical path and method set).
func routeMatches(r *route, ep *endpoint) bool {
	if muxPath(r.Path) != muxPath(ep.info.Path) {
		return false
	}
	return sameMethodSet(r.Methods, ep.info.Methods)
}

var (
	allStandardMethods = []string{"DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE"}
	allWithConnect     = []string{"CONNECT", "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE"}
)

// isAllMethods reports whether ms represents every HTTP method: either empty
// (the ServeMux / Go runtime wildcard) or the full standard HTTP method list
// emitted by Encore's parser and runtime config.
func isAllMethods(ms []string) bool {
	if len(ms) == 0 {
		return true
	}
	if len(ms) != len(allStandardMethods) && len(ms) != len(allWithConnect) {
		return false
	}
	s := slices.Clone(ms)
	slices.Sort(s)
	s = slices.Compact(s)
	return slices.Equal(s, allStandardMethods) || slices.Equal(s, allWithConnect)
}

func sameMethodSet(a, b []string) bool {
	if isAllMethods(a) && isAllMethods(b) {
		return true
	}
	if len(a) == 0 || len(b) == 0 {
		return false
	}
	as := slices.Clone(a)
	bs := slices.Clone(b)
	slices.Sort(as)
	slices.Sort(bs)
	as = slices.Compact(as)
	bs = slices.Compact(bs)
	return slices.Equal(as, bs)
}

// muxPath is a route's path as a net/http.ServeMux pattern's: {name} and
// :name are a segment, {*name} and *name the rest of the path, and a path
// ending in a slash matches only itself.
func muxPath(path string) string {
	segs := strings.Split(path, "/")
	for i, s := range segs {
		switch {
		case strings.HasPrefix(s, "{*") && strings.HasSuffix(s, "}"):
			segs[i] = "{" + s[2:len(s)-1] + "...}"
		case strings.HasPrefix(s, "*") && len(s) > 1:
			segs[i] = "{" + s[1:] + "...}"
		case strings.HasPrefix(s, ":") && len(s) > 1:
			segs[i] = "{" + s[1:] + "}"
		}
	}
	p := strings.Join(segs, "/")
	if strings.HasSuffix(p, "/") {
		p += "{$}"
	}
	return p
}

// pathParams are the names of the parameters of a route's path.
func pathParams(path string) map[string]bool {
	out := map[string]bool{}
	for _, s := range strings.Split(path, "/") {
		switch {
		case strings.HasPrefix(s, "{*") && strings.HasSuffix(s, "}"):
			out[s[2:len(s)-1]] = true
		case strings.HasPrefix(s, "{") && strings.HasSuffix(s, "}"):
			out[s[1:len(s)-1]] = true
		case (strings.HasPrefix(s, ":") || strings.HasPrefix(s, "*")) && len(s) > 1:
			out[s[1:]] = true
		}
	}
	return out
}
