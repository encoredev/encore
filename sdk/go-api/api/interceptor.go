package api

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"slices"
	"sync/atomic"
)

// Request is a decoded, validated request passed to an [Interceptor].
type Request[T any] struct {
	// Payload is the same pointer passed to the handler. Interceptors may
	// mutate it or replace it with a value of the same type. Changes are
	// not validated again.
	Payload T
	// HTTP is the incoming request after HTTP middleware. Treat it as
	// read-only. Its body may already have been consumed.
	HTTP *http.Request
}

// Context returns the context passed to the handler.
func (r Request[T]) Context() context.Context { return r.HTTP.Context() }

// WithContext returns a shallow copy with ctx as the HTTP request's context.
func (r Request[T]) WithContext(ctx context.Context) Request[T] {
	r.HTTP = r.HTTP.WithContext(ctx)
	return r
}

// Endpoint returns the matched endpoint's metadata.
func (r Request[T]) Endpoint() EndpointInfo {
	info, _ := EndpointFromContext(r.Context())
	return info
}

// Response is an endpoint's result before it is written to the client.
type Response[T any] struct {
	// Payload is the endpoint's response. Interceptors may modify or replace
	// it, preserving the endpoint's response type.
	Payload T
	// Err takes precedence over Payload and is encoded like a handler error.
	Err error
	// HTTPStatus, when nonzero, overrides the status from Payload or Err.
	HTTPStatus int
	header     http.Header
}

// Header returns additional HTTP headers to send on success or error.
// The map is initialized on first use and shared by copies of the response.
// Names beginning with X-Encore- are reserved. The framework sets Content-Type
// when encoding JSON.
func (r *Response[T]) Header() http.Header {
	if r.header == nil {
		r.header = make(http.Header)
	}
	return r.header
}

// NoPayload is the type used by typed interceptors for a missing request
// ([NoReq]), response ([NoResp]), or both ([Void]).
type NoPayload struct{}

// Next invokes the next interceptor or the endpoint handler. Call it at
// most once, before the interceptor returns.
type Next[Req, Resp any] func(Request[Req]) Response[Resp]

// Interceptor wraps a unary endpoint after decoding and validation, before
// encoding. Return a response without calling next to skip the handler.
type Interceptor[Req, Resp any] func(Request[Req], Next[Req, Resp]) Response[Resp]

// AnyRequest is a shared interceptor's request. Payload is nil for endpoints
// without a request.
type AnyRequest = Request[any]

// AnyResponse is a shared interceptor's response. Payload is nil for endpoints
// without a response, nil response pointers, and errors.
type AnyResponse = Response[any]

// AnyNext invokes the next interceptor or handler from an [AnyInterceptor].
type AnyNext = Next[any, any]

// AnyInterceptor can wrap endpoints of different signatures. Payloads must
// match the endpoint's declared pointer types.
type AnyInterceptor = Interceptor[any, any]

// chain builds the chain once per endpoint. The single-use guard belongs to
// each invocation, so concurrent requests never share it.
func chain[In, Out any](next Next[In, Out], interceptors []Interceptor[In, Out]) Next[In, Out] {
	for _, intercept := range slices.Backward(interceptors) {
		if intercept == nil {
			continue
		}
		inner := next
		next = func(req Request[In]) Response[Out] {
			var called atomic.Bool
			return intercept(req, func(r Request[In]) Response[Out] {
				if called.Swap(true) {
					return Response[Out]{Err: errors.New("api: interceptor called next more than once")}
				}
				return inner(r)
			})
		}
	}
	return next
}

// wrapShared crosses the type boundary only around the shared chain. Check
// replacements before passing them to a typed interceptor, handler or codec.
func wrapShared[In any, Out comparable](next Next[In, Out], shared []AnyInterceptor, hasReq, hasResp bool) Next[In, Out] {
	invoke := chain(func(r AnyRequest) AnyResponse {
		var in In
		if hasReq {
			var ok bool
			if in, ok = r.Payload.(In); !ok {
				return AnyResponse{Err: fmt.Errorf("api: interceptor passed request %T, want %T", r.Payload, in)}
			}
		} else if r.Payload != nil {
			return AnyResponse{Err: errors.New("api: interceptor passed a payload to an endpoint without a request")}
		}
		resp := next(Request[In]{HTTP: r.HTTP, Payload: in})
		out := AnyResponse{Err: resp.Err, HTTPStatus: resp.HTTPStatus, header: resp.header}
		var zero Out
		if hasResp && resp.Err == nil && resp.Payload != zero {
			out.Payload = resp.Payload
		}
		return out
	}, shared)
	return func(req Request[In]) Response[Out] {
		r := AnyRequest{HTTP: req.HTTP}
		if hasReq {
			r.Payload = req.Payload
		}
		resp := invoke(r)
		out := Response[Out]{Err: resp.Err, HTTPStatus: resp.HTTPStatus, header: resp.header}
		if resp.Err == nil && resp.Payload != nil {
			if payload, ok := resp.Payload.(Out); ok && hasResp {
				out.Payload = payload
			} else {
				return Response[Out]{Err: fmt.Errorf("api: interceptor returned response %T, want %T", resp.Payload, out.Payload)}
			}
		}
		return out
	}
}
