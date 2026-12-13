package api

import (
	"fmt"
	"maps"
	"net/http"
	"reflect"
	"slices"
	"strings"
)

// Byte-size constants for [Route.BodyLimit], [Group.BodyLimit], and [Service.BodyLimit].
const (
	B   int64 = 1
	KB  int64 = 1000
	KiB int64 = 1 << 10
	MB  int64 = 1000 * 1000
	MiB int64 = 1 << 20
	GB  int64 = 1000 * 1000 * 1000
	GiB int64 = 1 << 30

	// DefaultBodyLimit is the default maximum request body size (2 MiB).
	DefaultBodyLimit int64 = 2 * MiB
	// NoBodyLimit disables the request body size limit.
	NoBodyLimit int64 = -1
)

// Tags are key-value metadata attached to a service, group, or route.
// Child tags override parent tags of the same key.
type Tags map[string]string

// Middleware wraps an [http.Handler].
type Middleware = func(http.Handler) http.Handler

// NoService is the receiver type for stateless APIs declared with [Stateless]
// and [Func] adapters.
type NoService struct{}

// Service declares the HTTP API of an Encore service whose handlers receive S
// (typically *Service, Service, or a Handler interface).
//
// Declare one package-level var of type Service[S] (or [Stateless]) anywhere
// in the service's directory subtree, then bind an implementation in main and
// pass the resulting [*Server] to [sdk.encore.dev/v2.Run]:
//
//	var API = api.Service[*Service]{
//		Routes: api.Routes[*Service]{
//			"GET /users/{id}": {Expose: []string{"api"}, Handle: api.Handler((*Service).Get)},
//		},
//	}
//
//	func main() {
//		svc := newService()
//		if err := encore.Run(API.Bind(svc)); err != nil {
//			log.Fatal(err)
//		}
//	}
type Service[S any] struct {
	// Expose lists the gateway names that expose routes in this service by
	// default. Child groups and routes inherit it unless they set a non-nil
	// Expose slice (including []string{} to mark a subtree internal-only).
	Expose []string
	// Tags attaches key-value tags inherited by all routes in this service.
	Tags Tags
	// Sensitive marks all routes in this service as sensitive.
	Sensitive bool
	// BodyLimit sets the default maximum request body size in bytes for routes
	// in this service. Zero uses [DefaultBodyLimit] (2 MiB); [NoBodyLimit] (-1)
	// disables the limit.
	BodyLimit int64
	// Use lists middleware applied outermost-first to every route in this service.
	Use []Middleware
	// Intercept wraps unary handlers after decoding and validation, first outermost.
	Intercept []AnyInterceptor
	// Routes maps route patterns (such as "GET /users/{id}" or "/users.Create")
	// to route definitions.
	Routes Routes[S]
	// Groups maps URL path prefixes (such as "/admin") to nested route groups.
	Groups Groups[S]
}

// Stateless declares an HTTP API served by plain package-level functions
// (using [Func], [FuncNoReq], [FuncNoResp], [FuncVoid], [FuncRaw], and
// [FuncStreamIn]… adapters) without a receiver struct.
type Stateless struct {
	Expose    []string
	Tags      Tags
	Sensitive bool
	BodyLimit int64
	Use       []Middleware
	Intercept []AnyInterceptor
	Routes    Routes[NoService]
	Groups    Groups[NoService]
}

// Group declares a reusable subtree of routes and nested groups sharing a
// receiver type S, path prefix, exposure, tags, sensitivity, body limit, and
// middleware.
type Group[S any] struct {
	Expose    []string
	Tags      Tags
	Sensitive bool
	BodyLimit int64
	Use       []Middleware
	Intercept []AnyInterceptor
	Routes    Routes[S]
	Groups    Groups[S]
}

// StatelessGroup is a [Group] for stateless function handlers.
type StatelessGroup = Group[NoService]

// Routes maps route patterns to route definitions for receiver type S.
type Routes[S any] map[string]Route[S]

// StatelessRoutes is a [Routes] map for stateless function handlers.
type StatelessRoutes = Routes[NoService]

// Groups maps URL path prefixes (starting with "/") to nested route groups.
type Groups[S any] map[string]Group[S]

// StatelessGroups is a [Groups] map for stateless function handlers.
type StatelessGroups = Groups[NoService]

// Route declares one HTTP endpoint.
type Route[S any] struct {
	// Name overrides the endpoint's name (defaults to the Go method or function name).
	Name string
	// Doc overrides the endpoint's documentation comment in Encore metadata.
	Doc string
	// Methods sets the allowed HTTP methods when the route map key omits them.
	// Specifying methods in both the map key and Methods is an error.
	Methods []string
	// Expose overrides inherited gateway exposure when non-nil (an empty
	// non-nil slice []string{} marks the route internal-only).
	Expose []string
	// Tags merges onto inherited tags (route keys override group/service keys).
	Tags Tags
	// Sensitive limits request recording to method, route, status, and timing.
	Sensitive bool
	// BodyLimit overrides the inherited maximum request body size in bytes.
	// Zero inherits; [NoBodyLimit] (-1) disables the limit.
	BodyLimit int64
	// Use lists middleware applied to this route after parent group middleware.
	Use []Middleware
	// Intercept wraps unary handlers after decoding and validation, first outermost.
	Intercept []AnyInterceptor
	// Handle binds the endpoint's typed, raw, or streaming handler function.
	Handle MethodHandler[S]
}

// Sub adapts a child [Group] with receiver C into a parent [Group] with
// receiver P by extracting C from P via get when [Service.Bind] runs.
func Sub[P, C any](get func(P) C, g Group[C]) Group[P] {
	if get == nil {
		panic("api: Sub: getter function is nil")
	}
	out := Group[P]{
		Expose:    slices.Clone(g.Expose),
		Tags:      maps.Clone(g.Tags),
		Sensitive: g.Sensitive,
		BodyLimit: g.BodyLimit,
		Use:       slices.Clone(g.Use),
		Intercept: slices.Clone(g.Intercept),
	}
	if len(g.Routes) > 0 {
		out.Routes = make(Routes[P], len(g.Routes))
		for k, r := range g.Routes {
			var handle MethodHandler[P]
			if r.Handle != nil {
				handle = subHandler[P, C]{get: get, inner: r.Handle}
			}
			out.Routes[k] = Route[P]{
				Name:      r.Name,
				Doc:       r.Doc,
				Methods:   slices.Clone(r.Methods),
				Expose:    slices.Clone(r.Expose),
				Tags:      maps.Clone(r.Tags),
				Sensitive: r.Sensitive,
				BodyLimit: r.BodyLimit,
				Use:       slices.Clone(r.Use),
				Intercept: slices.Clone(r.Intercept),
				Handle:    handle,
			}
		}
	}
	if len(g.Groups) > 0 {
		out.Groups = make(Groups[P], len(g.Groups))
		for prefix, sub := range g.Groups {
			out.Groups[prefix] = Sub(get, sub)
		}
	}
	return out
}

type subHandler[P, C any] struct {
	get   func(P) C
	inner MethodHandler[C]
}

func (h subHandler[P, C]) bind(impl P, cfg routeConfig) (*endpoint, error) {
	child := h.get(impl)
	if err := checkNonNilReceiver(child); err != nil {
		return nil, err
	}
	return h.inner.bind(child, cfg)
}

func (h subHandler[P, C]) meta() handlerMeta {
	return h.inner.meta()
}

// Bind validates every route, compiles request/response codecs, binds impl to
// all handlers in s, and returns a [*Server] ready to pass to [sdk.encore.dev/v2.Run]
// or [net/http/httptest.NewServer].
//
// Bind panics on programming errors: a nil pointer or nil interface receiver,
// a route without Handle, invalid path or method configuration, or invalid
// request/response struct tags.
//
// Unlike legacy Encore, Bind works both under `encore run` and standalone
// outside Encore (such as under plain `go test` or `go run`).
func (s Service[S]) Bind(impl S) *Server {
	if err := checkNonNilReceiver(impl); err != nil {
		panic("api: Bind: " + err.Error())
	}
	srv := newServer()
	root := inheritedProps{
		expose:    normalizeGateways(s.Expose),
		tags:      cloneTags(s.Tags),
		sensitive: s.Sensitive,
		bodyLimit: s.BodyLimit,
		use:       slices.Clone(s.Use),
		intercept: slices.Clone(s.Intercept),
	}
	if err := checkBodyLimitValue(s.BodyLimit); err != nil {
		panic("api: Bind: " + err.Error())
	}
	if err := checkExposeValues(s.Expose); err != nil {
		panic("api: Bind: " + err.Error())
	}
	if err := collectGroup(srv, impl, s.Routes, s.Groups, root); err != nil {
		panic("api: Bind: " + err.Error())
	}
	return srv
}

// Bind compiles and validates all stateless routes in s and returns a [*Server].
func (s Stateless) Bind() *Server {
	return Service[NoService](s).Bind(NoService{})
}

func checkNonNilReceiver[S any](impl S) error {
	v := reflect.ValueOf(&impl).Elem()
	switch v.Kind() {
	case reflect.Pointer, reflect.Interface, reflect.Func, reflect.Map, reflect.Slice:
		if v.IsNil() {
			return fmt.Errorf("receiver %T is nil", impl)
		}
	}
	return nil
}

type inheritedProps struct {
	prefix    string
	expose    []string
	tags      Tags
	sensitive bool
	bodyLimit int64
	use       []Middleware
	intercept []AnyInterceptor
}

func collectGroup[S any](
	srv *Server,
	impl S,
	routes Routes[S],
	groups Groups[S],
	parent inheritedProps,
) error {
	for _, pattern := range slices.Sorted(maps.Keys(routes)) {
		r := routes[pattern]
		if err := addRoute(srv, impl, pattern, r, parent); err != nil {
			return err
		}
	}
	for _, prefix := range slices.Sorted(maps.Keys(groups)) {
		if prefix != "" && !strings.HasPrefix(prefix, "/") {
			return fmt.Errorf("group prefix %q must start with /", prefix)
		}
		g := groups[prefix]
		if err := checkBodyLimitValue(g.BodyLimit); err != nil {
			return fmt.Errorf("group %q: %w", prefix, err)
		}
		if err := checkExposeValues(g.Expose); err != nil {
			return fmt.Errorf("group %q: %w", prefix, err)
		}
		child := inheritedProps{
			prefix:    joinPaths(parent.prefix, prefix),
			expose:    parent.expose,
			tags:      mergeTags(parent.tags, g.Tags),
			sensitive: parent.sensitive || g.Sensitive,
			bodyLimit: parent.bodyLimit,
			use:       append(slices.Clone(parent.use), g.Use...),
			intercept: append(slices.Clone(parent.intercept), g.Intercept...),
		}
		if g.Expose != nil {
			child.expose = normalizeGateways(g.Expose)
		}
		if g.BodyLimit != 0 {
			child.bodyLimit = g.BodyLimit
		}
		if err := collectGroup(srv, impl, g.Routes, g.Groups, child); err != nil {
			return err
		}
	}
	return nil
}

func addRoute[S any](srv *Server, impl S, pattern string, r Route[S], parent inheritedProps) error {
	if r.Handle == nil {
		return fmt.Errorf("route %q has no Handle", pattern)
	}
	if err := checkBodyLimitValue(r.BodyLimit); err != nil {
		return fmt.Errorf("route %q: %w", pattern, err)
	}
	if err := checkExposeValues(r.Expose); err != nil {
		return fmt.Errorf("route %q: %w", pattern, err)
	}
	keyMethods, relPath, err := splitPattern(pattern)
	if err != nil {
		return fmt.Errorf("route %q: %w", pattern, err)
	}
	if len(keyMethods) > 0 && len(r.Methods) > 0 {
		return fmt.Errorf("route %q specifies HTTP methods in both its pattern key and Methods", pattern)
	}
	if !strings.HasPrefix(relPath, "/") {
		return fmt.Errorf("route path %q must start with /", relPath)
	}
	fullPath := canonicalPath(joinPaths(parent.prefix, relPath))

	meta := r.Handle.meta()
	explicitMethods := keyMethods
	if len(explicitMethods) == 0 && len(r.Methods) > 0 {
		explicitMethods = make([]string, len(r.Methods))
		for i, m := range r.Methods {
			m = strings.ToUpper(strings.TrimSpace(m))
			if m == "" {
				return fmt.Errorf("route %q: empty HTTP method", pattern)
			}
			explicitMethods[i] = m
		}
	}

	var methods []string
	switch {
	case meta.stream:
		for _, m := range explicitMethods {
			if m != http.MethodGet {
				return fmt.Errorf("route %q: stream endpoints always use GET and cannot use method %s", pattern, m)
			}
		}
		methods = []string{http.MethodGet}
	case len(explicitMethods) > 0:
		if slices.Contains(explicitMethods, "*") {
			methods = nil // all HTTP methods
		} else {
			methods = explicitMethods
		}
	case meta.raw:
		methods = nil // all HTTP methods
	case meta.hasReq:
		methods = []string{http.MethodPost}
	default:
		methods = []string{http.MethodGet, http.MethodPost}
	}

	effectiveLimit := parent.bodyLimit
	if r.BodyLimit != 0 {
		effectiveLimit = r.BodyLimit
	}
	if meta.stream && r.BodyLimit != 0 {
		return fmt.Errorf("route %q: BodyLimit cannot be set on a stream endpoint", pattern)
	}
	var bodyLimitPtr *uint64
	switch {
	case meta.stream, effectiveLimit == NoBodyLimit:
		bodyLimitPtr = nil
	case effectiveLimit == 0:
		n := uint64(DefaultBodyLimit)
		bodyLimitPtr = &n
	default:
		n := uint64(effectiveLimit)
		bodyLimitPtr = &n
	}

	gateways := parent.expose
	if r.Expose != nil {
		gateways = normalizeGateways(r.Expose)
	}

	name := r.Name
	if name == "" {
		name = meta.defaultName
	}

	tags := mergeTags(parent.tags, r.Tags)
	use := append(slices.Clone(parent.use), r.Use...)

	cfg := routeConfig{
		info: EndpointInfo{
			Name:      name,
			Path:      fullPath,
			Methods:   slices.Clone(methods),
			Tags:      tags,
			Gateways:  slices.Clone(gateways),
			Exposed:   len(gateways) > 0,
			Raw:       meta.raw,
			Stream:    meta.stream,
			Sensitive: parent.sensitive || r.Sensitive,
		},
		handlerID: meta.handlerID,
		use:       use,
		streams:   &srv.streams,
	}

	ep, err := r.Handle.bind(impl, cfg)
	if err != nil {
		return fmt.Errorf("route %q (%s): %w", pattern, name, err)
	}
	ep.bodyLimit = bodyLimitPtr
	ep.intercept = append(slices.Clone(parent.intercept), r.Intercept...)
	srv.endpoints = append(srv.endpoints, ep)
	return nil
}

func splitPattern(pattern string) (methods []string, path string, err error) {
	if i := strings.IndexByte(pattern, ' '); i >= 0 {
		rawMethods := pattern[:i]
		path = strings.TrimSpace(pattern[i+1:])
		for part := range strings.SplitSeq(rawMethods, ",") {
			m := strings.ToUpper(strings.TrimSpace(part))
			if m == "" {
				return nil, "", fmt.Errorf("empty HTTP method in pattern %q", pattern)
			}
			methods = append(methods, m)
		}
		return methods, path, nil
	}
	return nil, pattern, nil
}

func joinPaths(prefix, rel string) string {
	if prefix == "" || prefix == "/" {
		return rel
	}
	if rel == "/" {
		p := strings.TrimRight(prefix, "/")
		if p == "" {
			return "/"
		}
		return p
	}
	return strings.TrimRight(prefix, "/") + "/" + strings.TrimLeft(rel, "/")
}

func canonicalPath(path string) string {
	segs := strings.Split(path, "/")
	for i, s := range segs {
		switch {
		case strings.HasPrefix(s, "*") && len(s) > 1:
			segs[i] = "{*" + s[1:] + "}"
		case strings.HasPrefix(s, ":") && len(s) > 1:
			segs[i] = "{" + s[1:] + "}"
		}
	}
	return strings.Join(segs, "/")
}

func checkBodyLimitValue(n int64) error {
	if n < NoBodyLimit {
		return fmt.Errorf("invalid BodyLimit %d: must be >= 0 or api.NoBodyLimit (-1)", n)
	}
	return nil
}

func checkExposeValues(gws []string) error {
	for _, g := range gws {
		if strings.TrimSpace(g) == "" {
			return fmt.Errorf("empty gateway name in Expose")
		}
	}
	return nil
}

func normalizeGateways(gws []string) []string {
	if len(gws) == 0 {
		return nil
	}
	out := make([]string, 0, len(gws))
	for _, g := range gws {
		if g = strings.TrimSpace(g); g != "" {
			out = append(out, g)
		}
	}
	slices.Sort(out)
	return slices.Compact(out)
}

func cloneTags(t Tags) Tags {
	if len(t) == 0 {
		return Tags{}
	}
	return maps.Clone(t)
}

func mergeTags(parent, child Tags) Tags {
	out := make(Tags, len(parent)+len(child))
	maps.Copy(out, parent)
	maps.Copy(out, child)
	return out
}
