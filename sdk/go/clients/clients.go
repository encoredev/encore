// Package clients enables service-to-service calls within an Encore
// application, handling service discovery and propagating trace and Request
// Context headers automatically.
//
// Create a [ServiceClient] to call a service directly:
//
//	var billing = clients.NewServiceClient("billing")
//
//	func invoices(ctx context.Context) (*http.Response, error) {
//		return billing.Get(ctx, "/invoices")
//	}
//
// Calling [NewServiceClient] (or [sdk.encore.dev/v2/env.Service]) declares a
// dependency from the calling service to the target service. Because Encore
// reads these dependencies statically, pass a string literal service name and
// call [NewServiceClient] directly inside a service package.
//
// # Generated clients
//
// Listing another service in encore.service.json under "clients" generates a
// typed Go client package for each of that service's APIs under
// encore_gen/clients/<service><api> (using the API's "name", or defaulting to
// "openapi", "graphql", or "grpc", and "api" for the endpoints of Encore's API
// framework). Each operation is exposed as a
// package-level function taking ctx, input, and optional [CallOption] values:
//
//	import "example.com/orders/encore_gen/clients/catalogopenapi"
//
//	product, err := catalogopenapi.GetProduct(ctx, &catalogopenapi.GetProductInput{ID: "xyz"})
//	users, err := catalogopenapi.ListUsers(ctx, nil) // nil when no parameters are required
//
// Failed calls return a [*CallError] across all API types; use [Code] to
// inspect its error code. A [*CallError] represents the upstream service's
// error, not an error to forward blindly to external callers: if returned
// directly from an Encore API handler (framework.encore.dev/v2), it maps to
// Internal unless the request context was canceled or timed out. Translate
// upstream codes explicitly when appropriate:
//
//	product, err := catalogopenapi.GetProduct(ctx, &catalogopenapi.GetProductInput{ID: "xyz"})
//	switch {
//	case clients.Code(err) == clients.NotFound:
//		return nil, &errs.Error{Code: errs.NotFound, Message: "no such product"}
//	case err != nil:
//		return nil, err // internal
//	}
//
// Use [UnlessNotFound] to treat a [NotFound] response as a zero value and nil
// error when absence is expected:
//
//	product, err := clients.UnlessNotFound(catalogopenapi.GetProduct(ctx, in)) // nil when not found
//
// Calls honor ctx deadlines and accept per-call options ([WithHeader],
// [WithTimeout], [WithResponseInfo]). For reusable settings across calls, construct the generated
// package's Client struct (which embeds [ClientSettings]):
//
//	product, err := catalogopenapi.GetProduct(ctx, in, clients.WithHeader("x-tenant", "a"))
//	product, err = catalogopenapi.GetProduct(ctx, in, clients.WithTimeout(500*time.Millisecond))
//	slow := &catalogopenapi.Client{Timeout: 2 * time.Second}
//	product, err = slow.GetProduct(ctx, in)
//
// Generated clients use [Transport] to propagate trace and Request Context and
// share connections across all [ServiceClient] instances (gRPC clients share a
// dedicated HTTP/2 connection pool). Base URLs are resolved lazily on first
// call, so importing a generated client package does not require the Encore
// runtime; setting a custom BaseURL bypasses discovery completely (useful for
// mocks in plain `go test`). For gRPC APIs, generated clients use
// sdk.encore.dev/v2/clients/grpcclient and protobuf-go types generated under
// encore_gen/protos (one package per proto package, e.g.,
// encore_gen/protos/shop/v1 imported as shopv1).
//
// A stream endpoint of Encore's API framework is a function that returns once
// connected, with a stream of package
// [sdk.encore.dev/v2/clients/streamclient]. ctx ends the stream, and
// [WithTimeout] limits connecting alone:
//
//	chat, err := roomsapi.Chat(ctx, &roomsapi.ChatInput{ID: "lobby"})
//	if err != nil {
//		return err
//	}
//	defer chat.Close()
//
// # Tests
//
// Under unit tests (`encore test` in a service package), other services do not
// run. Base URLs still resolve so clients can be constructed, but calls return
// 501 Not Implemented with the target service and path—mock calls instead.
//
// In system tests (see sdk.encore.dev/v2/encoretest), calls reach live
// services in the test session and automatically propagate the test's ID and
// trace context.
//
// # Custom HTTP clients
//
// Wrap any custom http.RoundTripper with [Transport] to propagate trace and
// Request Context headers to Encore services while stripping Request Context
// headers from requests to external hosts. Look up a service's base URL with
// [sdk.encore.dev/v2/env.Service]:
//
//	var client = &http.Client{Transport: clients.Transport(nil)}
//
//	func user(ctx context.Context, id string) (*http.Response, error) {
//		req, err := http.NewRequestWithContext(ctx, "GET", env.Service("users").URL.JoinPath("users", id).String(), nil)
//		if err != nil {
//			return nil, err
//		}
//		return client.Do(req)
//	}
package clients

import (
	"context"
	"io"
	"net/http"
	"net/url"
	"reflect"
	"strings"
	"sync"

	"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/internal/clientspan"
	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/internal/svclookup"
	"sdk.encore.dev/v2/internal/testscope"
)

func init() {
	svclookup.Transport = transportOfClients
	svclookup.Wrap = Transport
}

// Transport wraps base (defaulting to [http.DefaultTransport] if nil) to
// propagate Encore Request Context (see sdk.encore.dev/v2/reqctx) and W3C
// trace context on requests to Encore services.
//
// For requests targeting an Encore service origin (any origin returned by
// [sdk.encore.dev/v2/env.Service] or [NewServiceClient] in this process),
// Transport sets Request Context headers from the request's context and, if no
// nonempty traceparent header is set, injects trace context. With a sampled
// parent, it creates an Encore CLIENT span for an HTTP call, ending it at
// response headers or on transport failure. The span records HTTP attributes,
// not the destination service name.
// For requests to other hosts, Transport strips Request Context headers and
// does not inject trace context, including across redirects. Explicit trace
// headers are left alone by Transport.
//
// When base is returned directly by [otelhttp.NewTransport], it owns client
// tracing; Transport still handles Encore Request Context and trace propagation.
// Other custom transports should not add tracing if Encore owns the client span.
func Transport(base http.RoundTripper) http.RoundTripper {
	if base == nil {
		base = http.DefaultTransport
	}
	return &transport{base: base, tracedByBase: reflect.TypeOf(base) == otelHTTPTransportType}
}

// Derive the concrete type because otelhttp does not always export it.
var otelHTTPTransportType = reflect.TypeOf(otelhttp.NewTransport(nil))

type transport struct {
	base         http.RoundTripper
	tracedByBase bool
}

func (t *transport) RoundTrip(req *http.Request) (resp *http.Response, err error) {
	ctx := req.Context()
	rpc := clientspan.RPC(ctx)
	if rpc.TransportFail != nil {
		defer func() {
			if resp == nil && err != nil {
				rpc.TransportFail(err)
			}
		}()
	}
	if !svclookup.IsService(req.URL) {
		if !reqfields.HasHeaders(req.Header) {
			return t.base.RoundTrip(req)
		}
		// Clone before mutating headers to obey the http.RoundTripper contract.
		out := req.Clone(ctx)
		reqfields.Strip(out.Header)
		return t.base.RoundTrip(out)
	}
	// In system tests, ensure the outgoing context carries the test ID and span
	// (or panics if multiple tests are running with an ambiguous context).
	ctx = testscope.Outgoing(ctx)
	parent := trace.SpanContextFromContext(ctx)
	traced := parent.IsValid() && !hasTraceparent(req.Header)
	if !traced && reqfields.From(ctx).Len() == 0 && !reqfields.HasHeaders(req.Header) {
		return t.base.RoundTrip(req)
	}
	var span trace.Span
	var child trace.SpanContext
	if traced && parent.IsSampled() && !t.tracedByBase {
		switch {
		case req.Response != nil:
			// Redirect hops share the first hop's span, if it had one.
			if prev := req.Response.Request; prev != nil {
				child, _ = prev.Context().Value(redirectSpanKey{}).(trace.SpanContext)
				if child.IsValid() {
					ctx = trace.ContextWithSpanContext(ctx, child)
				}
			}
		case rpc.Start != nil:
			ctx = rpc.Start(ctx)
		case !strings.EqualFold(req.Header.Get("Upgrade"), "websocket"):
			method := clientMethod(req.Method)
			ctx, span = clientspan.Start(ctx, method, attribute.String("http.request.method", method))
		}
		if sc := trace.SpanContextFromContext(ctx); sc.SpanID() != parent.SpanID() {
			child = sc
		}
	}
	out := req.Clone(ctx)
	if out.Header == nil {
		out.Header = make(http.Header)
	}
	reqfields.Inject(ctx, out.Header)
	if traced {
		// Remove empty traceparent and stale tracestate, including noncanonical keys.
		for k := range out.Header {
			if strings.EqualFold(k, "traceparent") || strings.EqualFold(k, "tracestate") {
				delete(out.Header, k)
			}
		}
		traceContext.Inject(ctx, propagation.HeaderCarrier(out.Header))
	}
	if span != nil {
		defer span.End()
	}
	resp, err = t.base.RoundTrip(out)
	if span != nil {
		if resp != nil && resp.StatusCode >= 100 && resp.StatusCode <= 599 {
			span.SetAttributes(attribute.Int("http.response.status_code", resp.StatusCode))
		}
		if err != nil || resp != nil && resp.StatusCode >= 400 && resp.StatusCode <= 599 {
			span.SetStatus(codes.Error, "")
		}
	}
	if child.IsValid() && resp != nil && resp.StatusCode >= 300 && resp.StatusCode <= 399 && resp.Header.Get("Location") != "" {
		// net/http copies the original request headers on redirect, not out's.
		prev := resp.Request
		if prev == nil {
			prev = out
		}
		resp.Request = prev.WithContext(context.WithValue(prev.Context(), redirectSpanKey{}, child))
	}
	return resp, err
}

type redirectSpanKey struct{}

var traceContext propagation.TraceContext

func hasTraceparent(h http.Header) bool {
	for k, values := range h {
		if strings.EqualFold(k, "traceparent") && len(values) > 0 && values[0] != "" {
			return true
		}
	}
	return false
}

func clientMethod(method string) string {
	switch method {
	case "":
		return http.MethodGet
	case http.MethodGet, http.MethodHead, http.MethodPost, http.MethodPut,
		http.MethodDelete, http.MethodConnect, http.MethodOptions, http.MethodTrace, http.MethodPatch, "QUERY":
		return method
	default:
		return "_OTHER"
	}
}

// CloseIdleConnections forwards to the underlying transport if supported.
func (t *transport) CloseIdleConnections() {
	if c, ok := t.base.(interface{ CloseIdleConnections() }); ok {
		c.CloseIdleConnections()
	}
}

// ServiceClient is an HTTP client for calling a single Encore service.
// Requests are sent through [Transport] to propagate trace and Request Context
// headers. ServiceClient is safe for concurrent use, and all ServiceClients
// share a single connection pool. With Go's default HTTP transport settings,
// this pool is separate from [http.DefaultTransport] and can keep up to
// 100 idle connections in total, even if they all target one service.
type ServiceClient struct {
	base string
	http *http.Client
}

// transportOfClients is the shared RoundTripper used by all ServiceClients.
var transportOfClients = Transport(servicePool(http.DefaultTransport))

// NewServiceClient creates a [ServiceClient] for calling the named service.
// Like [sdk.encore.dev/v2/env.Service], calling NewServiceClient declares a
// static dependency on the target service, so name must be a string literal
// and NewServiceClient must be called directly inside a service package. It
// panics if no address is configured for the service.
//
//	var billing = clients.NewServiceClient("billing")
func NewServiceClient(name string) *ServiceClient {
	base := env.Service(name).URL
	return &ServiceClient{
		base: base.String(),
		http: &http.Client{Transport: transportOfClients},
	}
}

// BaseURL returns the target service's base URL without a trailing slash.
func (c *ServiceClient) BaseURL() string {
	return c.base
}

// HTTPClient returns a new [*http.Client] configured with the shared Encore
// [Transport] and no timeout, suitable for passing to third-party generated
// clients. (Encore's own generated clients already use this transport.)
//
//	var typed = billingclient.New(billing.BaseURL(), billingclient.WithHTTPClient(billing.HTTPClient()))
func (c *ServiceClient) HTTPClient() *http.Client {
	return &http.Client{Transport: transportOfClients}
}

// NewRequest creates an [*http.Request] for path relative to the service's
// base URL, ready to send with [ServiceClient.Do]. Leading slashes are normalized so
// "/invoices" and "invoices" produce the same URL; absolute URLs are used as
// given.
func (c *ServiceClient) NewRequest(ctx context.Context, method, path string, body io.Reader) (*http.Request, error) {
	if u, err := url.Parse(path); err != nil || !u.IsAbs() {
		path = c.base + "/" + strings.TrimLeft(path, "/")
	}
	return http.NewRequestWithContext(ctx, method, path, body)
}

// Do sends req using the client's underlying [http.Client].
func (c *ServiceClient) Do(req *http.Request) (*http.Response, error) {
	return c.http.Do(req)
}

// Get sends a GET request to path on the target service.
func (c *ServiceClient) Get(ctx context.Context, path string) (*http.Response, error) {
	return c.send(ctx, http.MethodGet, path, "", nil)
}

// Head sends a HEAD request to path on the target service.
func (c *ServiceClient) Head(ctx context.Context, path string) (*http.Response, error) {
	return c.send(ctx, http.MethodHead, path, "", nil)
}

// Delete sends a DELETE request to path on the target service.
func (c *ServiceClient) Delete(ctx context.Context, path string) (*http.Response, error) {
	return c.send(ctx, http.MethodDelete, path, "", nil)
}

// Post sends a POST request with the given contentType and body to path on the
// target service.
//
//	resp, err := billing.Post(ctx, "/invoices", "application/json", bytes.NewReader(data))
func (c *ServiceClient) Post(ctx context.Context, path, contentType string, body io.Reader) (*http.Response, error) {
	return c.send(ctx, http.MethodPost, path, contentType, body)
}

// Put sends a PUT request with the given contentType and body to path on the
// target service.
func (c *ServiceClient) Put(ctx context.Context, path, contentType string, body io.Reader) (*http.Response, error) {
	return c.send(ctx, http.MethodPut, path, contentType, body)
}

// Patch sends a PATCH request with the given contentType and body to path on
// the target service.
func (c *ServiceClient) Patch(ctx context.Context, path, contentType string, body io.Reader) (*http.Response, error) {
	return c.send(ctx, http.MethodPatch, path, contentType, body)
}

func (c *ServiceClient) send(ctx context.Context, method, path, contentType string, body io.Reader) (*http.Response, error) {
	req, err := c.NewRequest(ctx, method, path, body)
	if err != nil {
		return nil, err
	}
	if contentType != "" {
		req.Header.Set("Content-Type", contentType)
	}
	return c.Do(req)
}

// servicePool lets concurrent HTTP/1.1 calls reuse their connections between
// bursts. Go otherwise keeps only two idle connections per host. Clone on
// first use so application startup can still configure the default transport.
func servicePool(base http.RoundTripper) http.RoundTripper {
	t, ok := base.(*http.Transport)
	if !ok {
		return base
	}
	return lazyPool(sync.OnceValue(func() *http.Transport {
		// Respect explicit per-host limits and require a bounded idle pool.
		if t.MaxIdleConnsPerHost != 0 || t.MaxConnsPerHost != 0 || t.MaxIdleConns <= http.DefaultMaxIdleConnsPerHost {
			return t
		}
		pool := t.Clone()
		pool.MaxIdleConnsPerHost = pool.MaxIdleConns
		return pool
	}))
}

type lazyPool func() *http.Transport

func (p lazyPool) RoundTrip(req *http.Request) (*http.Response, error) {
	return p().RoundTrip(req)
}

func (p lazyPool) CloseIdleConnections() { p().CloseIdleConnections() }
