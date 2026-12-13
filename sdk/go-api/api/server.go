package api

import (
	"context"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"runtime/debug"
	"slices"
	"strconv"
	"sync"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"

	"framework.encore.dev/v2/errs"
	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/appconf"
	"sdk.encore.dev/v2/appruntime/shared/serverspan"
	"sdk.encore.dev/v2/redaction"
	"sdk.encore.dev/v2/shutdown"
	"sdk.encore.dev/v2/tracing"
)

// Server serves the HTTP endpoints bound from an [api.Service] or
// [api.Stateless] tree. It implements [http.Handler], so you can pass it
// directly to [sdk.encore.dev/v2.Run], mount it inside an [http.ServeMux], or
// test it standalone with [net/http/httptest.NewServer].
//
// Create a server with [Service.Bind] or [Stateless.Bind], and register
// optional global or predicate-targeted middleware with [Server.Use] and
// [Server.UseFor], or endpoint interceptors with [Server.Intercept] and
// [Server.InterceptFor], before serving the first request.
type Server struct {
	mu                   sync.Mutex
	endpoints            []*endpoint
	middleware           []Middleware
	targeted             []targetedMiddleware
	interceptors         []AnyInterceptor
	targetedInterceptors []targetedInterceptor
	built                bool
	streams              streams

	// routesLoader overrides runtimeRoutes in tests when non-nil.
	routesLoader func() ([]route, error)

	once      sync.Once
	mux       *http.ServeMux
	handler   http.Handler
	byPattern map[string]*endpoint
}

type targetedMiddleware struct {
	pred Predicate
	mw   []Middleware
}

func newServer() *Server {
	return &Server{}
}

// Use registers standard net/http middleware around all requests handled by s
// (including unmatched 404/405 responses), with the first middleware running
// outermost. Inside middleware, [EndpointFromContext] returns the matched
// endpoint (if any) and r.Pattern holds the matched ServeMux pattern.
//
// Use panics if called after the server has begun serving.
func (s *Server) Use(mw ...Middleware) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.built {
		panic("api: Use: the server has begun serving: add its middleware before")
	}
	s.middleware = append(s.middleware, mw...)
}

// UseFor registers middleware applied only to endpoints matching pred.
// Predicates are evaluated once per endpoint when the server builds, against
// the endpoint's effective metadata (including domain/service tags and gateway
// expose rules when running under Encore).
//
// Targeted middleware runs after global [Server.Use] middleware and before
// tree middleware declared on [Service.Use], [Group.Use], and [Route.Use].
//
// UseFor panics if pred is nil or if called after the server has begun serving.
func (s *Server) UseFor(pred Predicate, mw ...Middleware) {
	if pred == nil {
		panic("api: UseFor: predicate is nil")
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.built {
		panic("api: UseFor: the server has begun serving: add its middleware before")
	}
	if len(mw) == 0 {
		return
	}
	s.targeted = append(s.targeted, targetedMiddleware{
		pred: pred,
		mw:   slices.Clone(mw),
	})
}

type targetedInterceptor struct {
	pred         Predicate
	interceptors []AnyInterceptor
}

// Intercept registers interceptors for all unary endpoints. They run after
// HTTP middleware and validation, before [Server.InterceptFor] and tree
// interceptors. Register them before serving the first request.
func (s *Server) Intercept(interceptors ...AnyInterceptor) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.built {
		panic("api: Intercept: the server has begun serving: add its interceptors before")
	}
	s.interceptors = append(s.interceptors, interceptors...)
}

// InterceptFor registers interceptors for unary endpoints matching pred.
// As with [Server.UseFor], pred runs once per endpoint at server build time,
// against its effective metadata. Register before serving the first request.
func (s *Server) InterceptFor(pred Predicate, interceptors ...AnyInterceptor) {
	if pred == nil {
		panic("api: InterceptFor: predicate is nil")
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.built {
		panic("api: InterceptFor: the server has begun serving: add its interceptors before")
	}
	if len(interceptors) > 0 {
		s.targetedInterceptors = append(s.targetedInterceptors, targetedInterceptor{pred, slices.Clone(interceptors)})
	}
}

// EncorePrepare builds the server eagerly before listening, overlaying Encore
// runtime metadata and logging any startup warnings. Called automatically by
// [sdk.encore.dev/v2.Run].
func (s *Server) EncorePrepare() {
	s.once.Do(s.build)
}

// ServeHTTP handles r by dispatching to the bound endpoint for its route.
func (s *Server) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	s.once.Do(s.build)
	s.handler.ServeHTTP(w, r)
}

// build overlays Encore runtime metadata (when running under Encore), resolves
// targeted middleware predicates, constructs the HTTP mux, and emits warnings
// for any framework endpoints declared in Encore metadata that were not mounted.
func (s *Server) build() {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.built = true
	s.mux = http.NewServeMux()
	s.byPattern = map[string]*endpoint{}

	for _, ep := range s.endpoints {
		if ep.stream != nil {
			onShutdown(s.streams.drain)
			break
		}
	}

	var unbound []*route
	loader := runtimeRoutes
	if s.routesLoader != nil {
		loader = s.routesLoader
	}
	if rtRoutes, err := loader(); err == nil && len(rtRoutes) > 0 {
		unbound = s.applyRuntimeRoutes(rtRoutes)
	}

	for _, ep := range s.endpoints {
		if ep.buildInterceptors != nil {
			shared := slices.Clone(s.interceptors)
			for _, ti := range s.targetedInterceptors {
				if ti.pred(ep.info) {
					shared = append(shared, ti.interceptors...)
				}
			}
			ep.buildInterceptors(append(shared, ep.intercept...))
		}
		var h http.Handler = ep
		// Tree middleware (Service.Use -> Group.Use -> Route.Use), first outermost.
		for _, mw := range slices.Backward(ep.use) {
			if mw != nil {
				h = mw(h)
			}
		}
		// Targeted middleware (UseFor), first outermost.
		for _, tm := range slices.Backward(s.targeted) {
			if !tm.pred(ep.info) {
				continue
			}
			for _, mw := range slices.Backward(tm.mw) {
				if mw != nil {
					h = mw(h)
				}
			}
		}
		s.register(ep, h)
	}

	if len(unbound) > 0 {
		names := make([]string, 0, len(unbound))
		for _, r := range unbound {
			names = append(names, r.Service+"."+r.Endpoint)
			ep := &endpoint{
				info: EndpointInfo{
					Service:   r.Service,
					Name:      r.Endpoint,
					Path:      r.Path,
					Methods:   slices.Clone(r.Methods),
					Tags:      cloneTags(r.Tags),
					Gateways:  slices.Clone(r.ExposedOn),
					Exposed:   len(r.ExposedOn) > 0,
					Raw:       r.Raw,
					Stream:    r.Stream,
					Sensitive: r.Sensitive,
				},
			}
			s.register(ep, unimplemented(r))
		}
		warn("endpoints declared in Encore metadata were not mounted on this api.Server", map[string]any{
			"endpoints": names,
		})
	}

	var h http.Handler = s.mux
	for _, mw := range slices.Backward(s.middleware) {
		if mw != nil {
			h = mw(h)
		}
	}
	s.handler = s.serve(h)
}

// applyRuntimeRoutes overlays effective Service, Name, ExposedOn, Tags, and
// Sensitive from Encore's runtime routes onto matching mounted endpoints, and
// returns any framework routes belonging to served services that were not mounted.
func (s *Server) applyRuntimeRoutes(rtRoutes []route) []*route {
	matched := make([]bool, len(rtRoutes))
	epMatched := make([]bool, len(s.endpoints))
	servedServices := map[string]bool{}

	overlay := func(ep *endpoint, r *route) {
		ep.info.Service = r.Service
		if r.Endpoint != "" {
			ep.info.Name = r.Endpoint
		}
		ep.info.Gateways = slices.Clone(r.ExposedOn)
		ep.info.Exposed = len(r.ExposedOn) > 0
		if len(r.Tags) > 0 {
			ep.info.Tags = mergeTags(ep.info.Tags, r.Tags)
		}
		ep.info.Sensitive = ep.info.Sensitive || r.Sensitive
	}

	// Pass 1: match endpoints with an unambiguous (handler, path, methods) match.
	// In whole-app processes (encore exec, unscoped encore test), rtRoutes contains
	// routes from multiple services; handler identity distinguishes same-path routes
	// across services and identifies which service(s) this Server actually serves.
	for j, ep := range s.endpoints {
		if ep.handlerID == "" {
			continue
		}
		matchIdx := -1
		ambiguous := false
		for i := range rtRoutes {
			r := &rtRoutes[i]
			if matched[i] || r.Handler == "" || r.Handler != ep.handlerID || !routeMatches(r, ep) {
				continue
			}
			if matchIdx >= 0 {
				ambiguous = true
				break
			}
			matchIdx = i
		}
		if matchIdx >= 0 && !ambiguous {
			r := &rtRoutes[matchIdx]
			matched[matchIdx] = true
			epMatched[j] = true
			servedServices[r.Service] = true
			overlay(ep, r)
		}
	}

	// Count distinct framework services present in rtRoutes. When a process serves
	// a single service (encore run, encore build, service-scoped encore test),
	// all routes belong to that service even if an endpoint used a closure or a
	// `go test` package-main symbol name differs from "main.<...>".
	var allServices []string
	for _, r := range rtRoutes {
		if r.Handler != "" && !slices.Contains(allServices, r.Service) {
			allServices = append(allServices, r.Service)
		}
	}
	if len(servedServices) == 0 && len(allServices) == 1 {
		servedServices[allServices[0]] = true
	}

	// Pass 2: if no service has been identified yet (for example, all handlers
	// are closures or `go test` on `package main` uses full import paths instead
	// of "main"), match endpoints whose (path, methods) is unique across all
	// runtime routes. Ambiguous same-path routes across services are skipped.
	if len(servedServices) == 0 {
		for j, ep := range s.endpoints {
			if epMatched[j] {
				continue
			}
			matchIdx := -1
			ambiguous := false
			for i := range rtRoutes {
				r := &rtRoutes[i]
				if matched[i] || r.Handler == "" || !routeMatches(r, ep) {
					continue
				}
				if matchIdx >= 0 {
					ambiguous = true
					break
				}
				matchIdx = i
			}
			if matchIdx >= 0 && !ambiguous {
				r := &rtRoutes[matchIdx]
				matched[matchIdx] = true
				epMatched[j] = true
				servedServices[r.Service] = true
				overlay(ep, r)
			}
		}
	}

	// Pass 3: resolve remaining handler-matched endpoints restricted to servedServices
	// (e.g. two `package main` services sharing `main.Service.Health`, once another
	// route on this server established which service it belongs to).
	if len(servedServices) > 0 {
		for j, ep := range s.endpoints {
			if epMatched[j] || ep.handlerID == "" {
				continue
			}
			matchIdx := -1
			ambiguous := false
			for i := range rtRoutes {
				r := &rtRoutes[i]
				if matched[i] || r.Handler == "" || !servedServices[r.Service] {
					continue
				}
				if r.Handler != ep.handlerID || !routeMatches(r, ep) {
					continue
				}
				if matchIdx >= 0 {
					ambiguous = true
					break
				}
				matchIdx = i
			}
			if matchIdx >= 0 && !ambiguous {
				r := &rtRoutes[matchIdx]
				matched[matchIdx] = true
				epMatched[j] = true
				overlay(ep, r)
			}
		}
	}

	// Pass 4: route-only fallback within servedServices (handles closures,
	// wrappers, and `go test` on `package main` where runtime.FuncForPC uses
	// the full import path instead of "main"). Never crosses into another
	// service when rtRoutes spans multiple services.
	if len(servedServices) > 0 {
		for j, ep := range s.endpoints {
			if epMatched[j] {
				continue
			}
			matchIdx := -1
			ambiguous := false
			for i := range rtRoutes {
				r := &rtRoutes[i]
				if matched[i] || r.Handler == "" || !servedServices[r.Service] || !routeMatches(r, ep) {
					continue
				}
				if matchIdx >= 0 {
					ambiguous = true
					break
				}
				matchIdx = i
			}
			if matchIdx >= 0 && !ambiguous {
				r := &rtRoutes[matchIdx]
				matched[matchIdx] = true
				epMatched[j] = true
				overlay(ep, r)
			}
		}
	}

	var unbound []*route
	for i := range rtRoutes {
		r := &rtRoutes[i]
		if matched[i] || r.Handler == "" || !servedServices[r.Service] {
			continue
		}
		unbound = append(unbound, r)
	}
	return unbound
}

// register routes ep's methods to h on s.mux.
func (s *Server) register(ep *endpoint, h http.Handler) {
	path := muxPath(ep.info.Path)
	patterns := []string{path}
	if len(ep.info.Methods) > 0 {
		patterns = patterns[:0]
		for _, m := range ep.info.Methods {
			patterns = append(patterns, m+" "+path)
		}
	}
	for _, p := range patterns {
		func() {
			defer func() {
				if v := recover(); v != nil {
					panic(fmt.Sprintf("api: the route %s of the endpoint %s cannot be served: %v", ep.info.Path, ep.info.label(), v))
				}
			}()
			s.mux.Handle(p, h)
		}()
		s.byPattern[p] = ep
	}
}

// unimplemented answers requests for r when no handler was mounted for it.
func unimplemented(r *route) http.Handler {
	err := &errs.Error{
		Code:    errs.Unimplemented,
		Message: fmt.Sprintf("the endpoint %s.%s is not mounted on this api.Server", r.Service, r.Endpoint),
	}
	return http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		errs.HTTPError(w, err)
	})
}

// onShutdown registers a drain. Replaced in tests.
var onShutdown = shutdown.OnShutdown

// warn logs a warning from the API Framework. Replaced in tests.
var warn = func(msg string, fields map[string]any) {
	if appconf.UnderEncore() {
		sdkcore.Log(sdkcore.LogWarn, "framework.encore.dev/v2/api", msg, fields)
		return
	}
	attrs := make([]any, 0, 2*len(fields))
	for k, v := range fields {
		attrs = append(attrs, k, v)
	}
	slog.Warn("api: "+msg, attrs...)
}

var sdkLogger = sdkcore.SDKLogger("framework.encore.dev/v2/api")

func diagnosticLogger() *slog.Logger {
	if appconf.UnderEncore() {
		return sdkLogger
	}
	return slog.Default()
}

// tracerProvider returns Encore's TracerProvider under Encore, or nil outside
// it. Replaced in tests.
var tracerProvider = func() trace.TracerProvider {
	if !appconf.UnderEncore() {
		return nil
	}
	return tracing.TracerProvider()
}

// state holds per-request state recorded while an endpoint executes.
type state struct {
	err error
	// streamFailed is whether a stream ended by an error that would have been
	// answered with a 5xx, had its connection not been a WebSocket by then.
	streamFailed bool
}

type stateKey struct{}

// serve wraps next to attach EndpointInfo, extract Request Context and trace
// propagation, record a SERVER span for each request, and recover panics. When
// the request already has an active server span (for example, from encore.Run),
// serve reuses it and enriches it with the matched route and request attributes.
func (s *Server) serve(next http.Handler) http.Handler {
	propagator := tracing.Propagator()
	tp := tracerProvider()
	var tracer trace.Tracer
	if tp != nil {
		tracer = tp.Tracer(sdkcore.SDKScope)
	}
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// Match the route early so the span and all middleware (including
		// global Server.Use middleware) see EndpointFromContext and r.Pattern.
		var matched *endpoint
		_, pattern := s.mux.Handler(r)
		if pattern != "" {
			matched = s.byPattern[pattern]
		}
		var info *EndpointInfo
		ctx := r.Context()
		if matched != nil {
			info = &matched.info
			ctx = context.WithValue(ctx, endpointInfoKey{}, matched.info)
		}

		// Without a tracer, use a no-op span.
		span := trace.SpanFromContext(context.Background())
		// owned is whether the server started the span, and ends it.
		owned := false
		if req := serverspan.From(ctx); req != nil {
			if info != nil {
				req.SetRoute(info.Path)
				if info.Sensitive {
					req.MarkSensitive()
				}
			}
			span = trace.SpanFromContext(ctx)
			span.SetAttributes(requestAttrs(r, info)...)
		} else {
			ctx = propagator.Extract(ctx, propagation.HeaderCarrier(r.Header))
			if tracer != nil {
				name := spanMethod(r.Method)
				if info != nil {
					name += " " + info.Path
				}
				ctx, span = tracer.Start(ctx, name, trace.WithSpanKind(trace.SpanKindServer), trace.WithAttributes(requestAttrs(r, info)...))
				owned = true
			}
		}
		st := &state{}
		ctx = context.WithValue(ctx, stateKey{}, st)
		rec := &recorder{ResponseWriter: w}
		defer func() {
			v := recover()
			if v == http.ErrAbortHandler {
				if owned {
					span.End()
				}
				panic(v)
			}
			status := rec.status
			if v != nil {
				stack := string(debug.Stack())
				diagnosticLogger().ErrorContext(ctx, "api: the endpoint panicked", "panic", v, "stack", stack)
				span.AddEvent("exception", trace.WithAttributes(
					attribute.String("exception.type", fmt.Sprintf("%T", v)),
					attribute.String("exception.message", fmt.Sprint(v)),
					attribute.String("exception.stacktrace", stack),
				))
				span.SetAttributes(attribute.String("error.type", fmt.Sprintf("%T", v)))
				span.SetStatus(codes.Error, fmt.Sprint(v))
				if status == 0 {
					errs.HTTPError(rec, &errs.Error{Code: errs.Internal, Message: "an internal error occurred"})
				}
				status = http.StatusInternalServerError
			}
			if status == 0 {
				status = http.StatusOK
			}
			span.SetAttributes(attribute.Int("http.response.status_code", status))
			if v == nil && st.streamFailed {
				span.SetAttributes(attribute.String("error.type", errs.Code(st.err).String()))
			} else if v == nil && status >= 500 {
				span.SetAttributes(attribute.String("error.type", strconv.Itoa(status)))
			}
			if v == nil && (status >= 500 || st.streamFailed) {
				msg := ""
				if st.err != nil {
					msg = st.err.Error()
				}
				span.SetStatus(codes.Error, msg)
			}
			if owned {
				span.End()
			}
		}()
		r = r.WithContext(ctx)
		r.Pattern = pattern
		if matched != nil && matched.bodyLimit != nil {
			// Limited before any middleware runs, so none reads more of the
			// body than the endpoint takes.
			r.Body = http.MaxBytesReader(w, r.Body, int64(*matched.bodyLimit))
		}
		next.ServeHTTP(rec, r)
	})
}

var knownMethods = []string{"CONNECT", "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE", "QUERY"}

// spanMethod returns m if it is a standard HTTP method, or "HTTP" otherwise.
func spanMethod(m string) string {
	if slices.Contains(knownMethods, m) {
		return m
	}
	return "HTTP"
}

// requestAttrs returns OpenTelemetry HTTP semantic convention attributes for
// r's span. Sensitive endpoints only record method, route, and status.
func requestAttrs(r *http.Request, info *EndpointInfo) []attribute.KeyValue {
	attrs := make([]attribute.KeyValue, 0, 10)
	if slices.Contains(knownMethods, r.Method) {
		attrs = append(attrs, attribute.String("http.request.method", r.Method))
	} else {
		attrs = append(attrs, attribute.String("http.request.method", "_OTHER"),
			attribute.String("http.request.method_original", r.Method))
	}
	if info != nil {
		attrs = append(attrs, attribute.String("http.route", info.Path))
		if info.Sensitive {
			return attrs
		}
	}
	scheme := "http"
	if r.TLS != nil {
		scheme = "https"
	}
	httpRedactor := redaction.New().HTTP(r.Method, r.URL.RequestURI())
	if target, err := httpRedactor.RequestURL(); err == nil {
		if target.Path != nil {
			attrs = append(attrs, attribute.String("url.path", *target.Path))
		}
		if target.Query != nil && *target.Query != "" {
			attrs = append(attrs, attribute.String("url.query", *target.Query))
		}
		if agent := r.UserAgent(); agent != "" {
			if safe, err := httpRedactor.Request(redaction.HTTPInput{Headers: http.Header{"User-Agent": {agent}}}); err == nil {
				if value := safe.Headers.Get("User-Agent"); value != "" {
					attrs = append(attrs, attribute.String("user_agent.original", value))
				}
			}
		}
	}
	attrs = append(attrs,
		attribute.String("url.scheme", scheme),
		attribute.String("network.protocol.version", protocolVersion(r)),
	)
	if r.Host != "" {
		host, port, err := net.SplitHostPort(r.Host)
		if err != nil {
			host, port = r.Host, ""
		}
		attrs = append(attrs, attribute.String("server.address", host))
		if n, err := strconv.Atoi(port); err == nil {
			attrs = append(attrs, attribute.Int("server.port", n))
		}
	}
	if host, _, err := net.SplitHostPort(r.RemoteAddr); err == nil {
		attrs = append(attrs, attribute.String("client.address", host))
	}
	return attrs
}

func protocolVersion(r *http.Request) string {
	switch r.ProtoMajor {
	case 2, 3:
		return strconv.Itoa(r.ProtoMajor)
	}
	return fmt.Sprintf("%d.%d", r.ProtoMajor, r.ProtoMinor)
}

// recorder wraps an http.ResponseWriter to capture the written HTTP status code.
type recorder struct {
	http.ResponseWriter
	status int
}

func (w *recorder) WriteHeader(code int) {
	if w.status == 0 && (code >= 200 || code == http.StatusSwitchingProtocols) {
		w.status = code
	}
	w.ResponseWriter.WriteHeader(code)
}

func (w *recorder) Write(b []byte) (int, error) {
	if w.status == 0 {
		w.status = http.StatusOK
	}
	return w.ResponseWriter.Write(b)
}

// Flush flushes buffered response data, implementing http.Flusher.
func (w *recorder) Flush() {
	if w.status == 0 {
		w.status = http.StatusOK
	}
	_ = http.NewResponseController(w.ResponseWriter).Flush()
}

// Unwrap returns the underlying ResponseWriter for http.ResponseController.
func (w *recorder) Unwrap() http.ResponseWriter { return w.ResponseWriter }
