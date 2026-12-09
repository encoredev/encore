package env

import (
	"encoding/json/v2"
	"fmt"
	"net/url"
	"strings"
	"sync"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/appconf"
	"sdk.encore.dev/v2/internal/svclookup"
)

// ServiceMeta describes a service of the application, as [Service] looks it
// up.
type ServiceMeta struct {
	// Name is the service's name.
	Name string

	// URL is the base URL the calling process reaches the service at, without
	// a trailing slash.
	URL *url.URL
}

// GatewayMeta contains metadata about an API gateway serving the application,
// as [Gateway] looks it up.
type GatewayMeta struct {
	// Name is the gateway name as declared by the application.
	Name string

	// URL is the primary URL where this gateway is reachable (the first entry
	// in Origins), without a trailing slash.
	URL *url.URL

	// Origins lists all origins where the gateway is reachable in this
	// environment ("scheme://host[:port]"), with the primary URL first.
	// Subsequent entries may be wildcard patterns (such as
	// "https://*.example.com") or "*", which designates this gateway as the
	// catch-all for requests matching no other origin.
	Origins []string
}

// FrontendMeta contains metadata about an application frontend and where it
// is reachable, as [Frontend] looks it up.
type FrontendMeta struct {
	// Name is the frontend name. For a frontend hosted by a service, this is
	// the service's name.
	Name string

	// URL is the primary URL where the frontend is reachable (the first entry
	// in Origins), without a trailing slash.
	URL *url.URL

	// Origins lists all origins where the frontend is reachable in this
	// environment, with the primary URL first. Subsequent entries may be
	// wildcard patterns such as "https://*.example.com".
	Origins []string
}

// Service returns the named service, with the base URL the calling process
// reaches it at:
//
//	users := env.Service("users").URL
//	resp, err := http.Get(users.JoinPath("users", "42").String())
//
// Requests to the URL carry the caller's trace and Request Context when sent
// through sdk.encore.dev/v2/clients' Transport. For a client that sends them
// already, use sdk.encore.dev/v2/clients' NewServiceClient.
//
// Calling Service declares a dependency from the calling service to the named
// service. Because Encore discovers these links via static analysis, name must
// be a string literal, Service must be called directly rather than passed as a
// function value, and the call must live inside a service. The returned value
// can be used freely.
//
// Service panics if the runtime has no address for the service (for example,
// if no such service exists or the binary was started outside Encore).
func Service(name string) *ServiceMeta {
	base, err := svclookup.BaseURL(name)
	if err != nil {
		panic(err.Error())
	}
	return &ServiceMeta{Name: name, URL: parseURL(base)}
}

// Gateway returns the named gateway and where it is reachable in the current
// environment. Use it, for example, to construct a webhook callback address
// for an external client:
//
//	callback := env.Gateway("api").URL.JoinPath("webhooks", "stripe")
//
// For service-to-service calls within the application, use [Service] or
// sdk.encore.dev/v2/clients instead of routing through a gateway.
//
// Name must match the gateway's declared name exactly (from its
// encore.gateway.json or hosting service); for example, "public_api" does not
// match "public-api". Calling Gateway declares a dependency from the calling
// service to that gateway, so, as with [Service], name must be a string
// literal and Gateway must be called directly inside a service.
//
// Encore configures every gateway a service looks up, so Gateway panics if
// the gateway is missing or has no origins in the current environment (such as
// when running outside Encore).
func Gateway(name string) *GatewayMeta {
	gw, ok := components().gateways[name]
	if !ok {
		panic(fmt.Sprintf("encore: no URL is known for gateway %q: the app has no gateway "+
			"of that name", name))
	}
	if gw.URL == nil {
		panic(fmt.Sprintf("encore: no URL is known for gateway %q: the environment gives it "+
			"no origins", name))
	}
	return gw
}

// Frontend returns the named frontend and where it is reachable in the
// current environment. Use it, for example, to build a redirect or email
// link:
//
//	reset := env.Frontend("web").URL.JoinPath("reset")
//
// Name must match the frontend's declared name exactly (from its
// encore.frontend.json or hosting service); for example, "web_app" does not
// match "web-app". Calling Frontend declares a dependency from the calling
// service to that frontend, so, as with [Service], name must be a string
// literal and Frontend must be called directly inside a service.
//
// Encore configures every frontend a service looks up, so Frontend panics if
// the frontend is missing or has no origins in the current environment (such
// as when running outside Encore).
func Frontend(name string) *FrontendMeta {
	if fe, ok := components().frontends[name]; ok && fe.URL != nil {
		return fe
	}
	panic(fmt.Sprintf("encore: no URL is known for frontend %q: the app has no frontend of "+
		"that name, or the environment gives it no origins", name))
}

// componentSet holds the gateways and frontends this service is given, by
// name.
type componentSet struct {
	gateways  map[string]*GatewayMeta
	frontends map[string]*FrontendMeta
}

// components reads the gateways and frontends from the SDK core on first use,
// lazily for the reasons meta is; overridden in tests. Callers must not modify
// the values it holds.
var components = sync.OnceValue(loadComponents)

// wireComponents mirrors the JSON encoding of the core's Components
// (crates/encore_sdk_core/src/meta/mod.rs).
type wireComponents struct {
	Gateways  map[string]wireComponent `json:"gateways"`
	Frontends map[string]wireComponent `json:"frontends"`
}

// wireComponent represents a gateway or frontend in the core's Components.
type wireComponent struct {
	Name    string   `json:"name"`
	URL     string   `json:"url"`
	Origins []string `json:"origins"`
}

// parseURL parses raw, without its trailing slashes, returning nil if raw is
// empty or invalid.
func parseURL(raw string) *url.URL {
	raw = strings.TrimRight(raw, "/")
	if raw == "" {
		return nil
	}
	if u, err := url.Parse(raw); err == nil {
		return u
	}
	return nil
}

func loadComponents() componentSet {
	set := componentSet{
		gateways:  map[string]*GatewayMeta{},
		frontends: map[string]*FrontendMeta{},
	}
	if !appconf.UnderEncore() {
		// Not running under Encore: no component is configured, and booting
		// the core would be fatal.
		return set
	}
	data, err := sdkcore.ComponentsJSON()
	if err != nil {
		panic("encore: unable to read the application's gateways and frontends: " + err.Error())
	}
	var w wireComponents
	if err := json.Unmarshal(data, &w); err != nil {
		panic("encore: malformed gateways and frontends from the SDK core: " + err.Error())
	}
	for name, gw := range w.Gateways {
		set.gateways[name] = &GatewayMeta{Name: gw.Name, URL: parseURL(gw.URL), Origins: gw.Origins}
	}
	for name, fe := range w.Frontends {
		set.frontends[name] = &FrontendMeta{Name: fe.Name, URL: parseURL(fe.URL), Origins: fe.Origins}
	}
	return set
}
