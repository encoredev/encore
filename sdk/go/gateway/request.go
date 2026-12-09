package gateway

import (
	"context"
	"fmt"
	"net/netip"
	"strings"
	"sync/atomic"
	"time"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/internal/reqfields"
)

// Request represents a public HTTP request routed by the gateway, including
// its target service, route, headers, query parameters, and cookies as left by
// any preceding middleware. Internal Encore headers (x-encore-*) are never
// exposed.
//
// The same Request instance is passed to every hook of a middleware for a
// given request, carrying any per-request state set via [Request.SetState].
// Mutations (headers, attributes, Request Context, and hook skipping) are only
// allowed during OnRequest.
type Request struct {
	// ID uniquely identifies the request within this process.
	ID uint64
	// Method is the HTTP request method (for example, "GET").
	Method string
	// Host is the request's Host header value, or empty if absent.
	Host string
	// Path is the raw (non-percent-decoded) request path as sent by the client.
	Path string
	// Service is the name of the service handling the request.
	Service string
	// Route is the matched route template (for example, "/users/{id}").
	Route string

	middleware string
	clientIP   netip.Addr
	params     []pair
	headers    []pair
	query      []pair
	// trace holds the gateway's remote span context and live Request Context fields.
	trace context.Context
	// fields holds the Request Context fields visible to this middleware.
	fields context.Context
	// live backs trace so service calls made during a hook pick up Set calls.
	live *reqfields.Live
	// state stores per-request middleware state shared across hooks.
	state *any

	// deciding is true while OnRequest is executing, gating mutation methods.
	deciding atomic.Bool
	decision decision
}

// pair holds a name-value pair for a header, query parameter, or path parameter.
type pair struct{ name, value string }

// decision collects the mutations made by OnRequest when forwarding a request.
type decision struct {
	edits  []headerEdit
	fields []fieldSet
	attrs  []attribute.KeyValue
	skip   Hooks
}

type headerEdit struct {
	op          editOp
	name, value string
}

type editOp uint8

const (
	editSet editOp = iota
	editAdd
	editDel
)

type fieldSet struct{ name, value string }

// PathParam returns the raw (non-percent-decoded) value of the named route
// path parameter, or "" if the route has no parameter with that name.
func (r *Request) PathParam(name string) string {
	for _, p := range r.params {
		if p.name == name {
			return p.value
		}
	}
	return ""
}

// ClientIP returns the client's IP address as seen by the gateway, or an
// invalid netip.Addr if unknown.
func (r *Request) ClientIP() netip.Addr { return r.clientIP }

// Header returns the first value of the named request header (including edits
// from earlier middleware and this middleware), or "" if absent. Header names
// are case-insensitive.
func (r *Request) Header(name string) string {
	return first(r.HeaderValues(name))
}

// HeaderValues returns all values of the named request header in order. Header
// names are case-insensitive.
func (r *Request) HeaderValues(name string) []string {
	return values(r.headers, strings.ToLower(name))
}

// Query returns the first percent-decoded value of the named query parameter,
// or "" if absent.
func (r *Request) Query(name string) string {
	return first(r.QueryValues(name))
}

// QueryValues returns all percent-decoded values of the named query parameter
// in order.
func (r *Request) QueryValues(name string) []string {
	return values(r.query, name)
}

// Cookie returns the value of the first cookie named name from the request's
// Cookie headers and true, or ("", false) if absent. Surrounding double quotes
// around the cookie value are stripped.
func (r *Request) Cookie(name string) (string, bool) {
	for _, p := range r.headers {
		if p.name != "cookie" {
			continue
		}
		if v, ok := cookie(p.value, name); ok {
			return v, true
		}
	}
	return "", false
}

// cookie extracts name from a Cookie header value using the gateway's parsing
// rules: semicolon-delimited name=value pairs with whitespace trimmed and
// optional surrounding double quotes removed.
func cookie(header, name string) (string, bool) {
	if name == "" {
		return "", false
	}
	for pair := range strings.SplitSeq(header, ";") {
		n, v, ok := strings.Cut(pair, "=")
		if !ok || strings.TrimSpace(n) != name {
			continue
		}
		v = strings.TrimSpace(v)
		if len(v) >= 2 && v[0] == '"' && v[len(v)-1] == '"' {
			v = v[1 : len(v)-1]
		}
		return v, true
	}
	return "", false
}

// SpanContext returns the OpenTelemetry span context for the request at the
// gateway (the parent of spans started inside hooks), or an invalid
// SpanContext if the request is not traced.
func (r *Request) SpanContext() trace.SpanContext {
	return trace.SpanContextFromContext(r.trace)
}

// SetHeader sets request header name to value, replacing any existing values,
// for subsequent middleware and the target service.
//
// SetHeader may only be called during OnRequest. It panics if called on
// protected headers (x-encore-*, trace context, HTTP framing headers such as
// Content-Length, or CORS headers).
func (r *Request) SetHeader(name, value string) {
	r.edit("SetHeader", editSet, name, value)
	r.headers = append(without(r.headers, strings.ToLower(name)), pair{strings.ToLower(name), value})
}

// AddHeader appends value to request header name without removing existing
// values. Like [Request.SetHeader], it may only be called during OnRequest and
// panics on protected headers.
func (r *Request) AddHeader(name, value string) {
	r.edit("AddHeader", editAdd, name, value)
	r.headers = append(r.headers, pair{strings.ToLower(name), value})
}

// DelHeader removes request header name. Like [Request.SetHeader], it may only
// be called during OnRequest and panics on protected headers.
func (r *Request) DelHeader(name string) {
	r.edit("DelHeader", editDel, name, "")
	r.headers = without(r.headers, strings.ToLower(name))
}

// SetAttributes attaches OpenTelemetry attributes to the gateway's request
// span (for example, "user.id" for trace search). Only callable during
// OnRequest. Values other than string, bool, int64, or float64 are recorded as
// strings.
func (r *Request) SetAttributes(attrs ...attribute.KeyValue) {
	r.mustDecide("SetAttributes")
	r.decision.attrs = append(r.decision.attrs, attrs...)
}

// Skip prevents the hooks specified by h from running on this request for the
// current middleware (for example, skipping OnResponse when a request has no
// session). Only callable during OnRequest.
func (r *Request) Skip(h Hooks) {
	r.mustDecide("Skip")
	r.decision.skip |= h &^ requestHook
}

// SetState stores per-request middleware state v for retrieval in later hooks
// via [Request.State]. Encore discards the state once the request completes.
func (r *Request) SetState(v any) {
	*r.state = v
}

// State returns the per-request state previously stored with
// [Request.SetState], or nil if none was set.
func (r *Request) State() any {
	return *r.state
}

func (r *Request) edit(method string, op editOp, name, value string) {
	r.mustDecide(method)
	if lower := strings.ToLower(name); protected(lower) {
		panic(fmt.Sprintf("gateway: middleware %q: %s(%q): the header is Encore's to set", r.middleware, method, name))
	}
	r.decision.edits = append(r.decision.edits, headerEdit{op, name, value})
}

func (r *Request) mustDecide(method string) {
	if !r.deciding.Load() {
		panic(fmt.Sprintf("gateway: middleware %q: Request.%s is only for OnRequest", r.middleware, method))
	}
}

// Response represents the upstream HTTP response passed to OnResponse,
// including its status code and headers. Internal Encore headers (x-encore-*)
// are never exposed.
type Response struct {
	// Status is the HTTP response status code.
	Status int

	middleware string
	headers    []pair
	editing    atomic.Bool
	edits      []headerEdit
}

// Header returns the first value of the named response header (including edits
// from earlier OnResponse hooks and this middleware), or "" if absent. Header
// names are case-insensitive.
func (r *Response) Header(name string) string {
	return first(r.HeaderValues(name))
}

// HeaderValues returns all values of the named response header in order.
// Header names are case-insensitive.
func (r *Response) HeaderValues(name string) []string {
	return values(r.headers, strings.ToLower(name))
}

// SetHeader sets response header name to value, replacing any existing values.
// It may only be called during OnResponse and panics on protected headers
// (Encore internal headers, HTTP framing headers, and CORS headers, which are
// applied by the gateway's CORS policy after middleware runs).
func (r *Response) SetHeader(name, value string) { r.edit("SetHeader", editSet, name, value) }

// AddHeader appends value to response header name. See [Response.SetHeader]
// for restrictions.
func (r *Response) AddHeader(name, value string) { r.edit("AddHeader", editAdd, name, value) }

// DelHeader removes response header name. See [Response.SetHeader] for
// restrictions.
func (r *Response) DelHeader(name string) { r.edit("DelHeader", editDel, name, "") }

func (r *Response) edit(method string, op editOp, name, value string) {
	if !r.editing.Load() {
		panic(fmt.Sprintf("gateway: middleware %q: Response.%s is only for OnResponse", r.middleware, method))
	}
	lower := strings.ToLower(name)
	if protected(lower) {
		panic(fmt.Sprintf("gateway: middleware %q: Response.%s(%q): the header is Encore's to set", r.middleware, method, name))
	}
	r.edits = append(r.edits, headerEdit{op, name, value})
	switch op {
	case editSet:
		r.headers = append(without(r.headers, lower), pair{lower, value})
	case editAdd:
		r.headers = append(r.headers, pair{lower, value})
	case editDel:
		r.headers = without(r.headers, lower)
	}
}

// Completed summarizes a finished request passed to OnComplete.
type Completed struct {
	// Request is the completed request with forwarded headers and any state
	// stored by this middleware.
	Request *Request
	// Status is the HTTP status code sent to the client, or 0 if no response
	// was written (for example, if the client disconnected early).
	Status int
	// RejectedBy is the name of the middleware that rejected the request,
	// "gateway" if the gateway rejected it, or empty if the target service
	// answered it.
	RejectedBy string
	// Err is the transport or upstream error if the request failed (for
	// example, when the target service was unreachable).
	Err error
	// Received is when the gateway received the request.
	Received time.Time
	// Duration is the total elapsed time from receiving the request to
	// completion.
	Duration time.Duration
	// UpstreamDuration is the time spent waiting on the target service, or 0
	// if the request never reached a service.
	UpstreamDuration time.Duration
	// RequestBodySize and ResponseBodySize are the request and response body
	// sizes in bytes.
	RequestBodySize, ResponseBodySize int64
}

// traceContext builds the hook context containing trace propagation and
// Request Context fields.
func traceContext(traceparent, tracestate string, fields map[string]string) context.Context {
	ctx := context.Background()
	if traceparent != "" {
		carrier := propagation.MapCarrier{"traceparent": traceparent}
		if tracestate != "" {
			carrier["tracestate"] = tracestate
		}
		ctx = propagation.TraceContext{}.Extract(ctx, carrier)
	}
	return reqfields.WithValues(ctx, fields)
}

// protected reports whether lowercase header name is reserved by Encore,
// trace propagation, HTTP framing, or CORS.
func protected(name string) bool {
	if strings.HasPrefix(name, "x-encore-") || strings.HasPrefix(name, "access-control-") {
		return true
	}
	switch name {
	case "traceparent", "tracestate", "content-length", "transfer-encoding", "connection",
		"keep-alive", "proxy-connection", "te", "trailer", "upgrade":
		return true
	}
	return false
}

func first(vs []string) string {
	if len(vs) == 0 {
		return ""
	}
	return vs[0]
}

func values(pairs []pair, name string) []string {
	var vs []string
	for _, p := range pairs {
		if p.name == name {
			vs = append(vs, p.value)
		}
	}
	return vs
}

func without(pairs []pair, name string) []pair {
	out := pairs[:0:0]
	for _, p := range pairs {
		if p.name != name {
			out = append(out, p)
		}
	}
	return out
}
