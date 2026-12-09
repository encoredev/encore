package api

import (
	"context"
	"net/http"
	"slices"

	"framework.encore.dev/v2/errs"
)

// EndpointInfo describes the matched endpoint for a request, accessible from
// middleware and handlers via [EndpointFromContext].
//
// Callers must not modify the returned slices or Tags map.
type EndpointInfo struct {
	// Service is the Encore service name (populated under Encore).
	Service string
	// Name is the endpoint name (explicit Route.Name, or the Go method/function name).
	Name string
	// Path is the route path template in matchit syntax (for example "/users/{id}").
	Path string
	// Methods are the allowed uppercase HTTP methods, or nil for all methods.
	Methods []string
	// Tags holds the endpoint's effective key-value tags (Domain -> Service -> Group -> Route).
	Tags Tags
	// Gateways lists the gateway names exposing this endpoint (including
	// encore.service.json / encore.gateway.json expose rules under Encore).
	Gateways []string
	// Exposed reports whether the endpoint is exposed on at least one gateway.
	Exposed bool
	// Raw reports whether this is a raw HTTP endpoint.
	Raw bool
	// Stream reports whether this is a streaming endpoint.
	Stream bool
	// Sensitive reports whether the endpoint is marked sensitive.
	Sensitive bool
}

func (e EndpointInfo) label() string {
	if e.Service != "" && e.Name != "" {
		return e.Service + "." + e.Name
	}
	if e.Name != "" {
		return e.Name
	}
	return e.Path
}

type endpointInfoKey struct{}

// EndpointFromContext returns metadata about the matched endpoint for the
// current request. It returns (_, false) when no endpoint matched (for example,
// inside global middleware registered with [Server.Use] handling a 404 or 405).
func EndpointFromContext(ctx context.Context) (EndpointInfo, bool) {
	info, ok := ctx.Value(endpointInfoKey{}).(EndpointInfo)
	return info, ok
}

// Predicate selects which endpoints a middleware registered with [Server.UseFor]
// applies to. Predicates are evaluated once per route when the server builds.
type Predicate func(EndpointInfo) bool

// Exposed matches endpoints exposed on at least one gateway.
func Exposed() Predicate {
	return func(ep EndpointInfo) bool { return ep.Exposed }
}

// Gateway matches endpoints exposed on the named gateway.
func Gateway(name string) Predicate {
	return func(ep EndpointInfo) bool { return slices.Contains(ep.Gateways, name) }
}

// HasTag matches endpoints that carry a tag with the given key (any value).
func HasTag(key string) Predicate {
	return func(ep EndpointInfo) bool {
		_, ok := ep.Tags[key]
		return ok
	}
}

// Tag matches endpoints whose tag for key equals value.
func Tag(key, value string) Predicate {
	return func(ep EndpointInfo) bool {
		v, ok := ep.Tags[key]
		return ok && v == value
	}
}

// IsRaw matches raw HTTP endpoints.
func IsRaw() Predicate {
	return func(ep EndpointInfo) bool { return ep.Raw }
}

// IsStream matches streaming endpoints.
func IsStream() Predicate {
	return func(ep EndpointInfo) bool { return ep.Stream }
}

// And matches endpoints for which every predicate returns true.
func And(preds ...Predicate) Predicate {
	return func(ep EndpointInfo) bool {
		for _, p := range preds {
			if p != nil && !p(ep) {
				return false
			}
		}
		return true
	}
}

// Or matches endpoints for which at least one predicate returns true.
func Or(preds ...Predicate) Predicate {
	return func(ep EndpointInfo) bool {
		for _, p := range preds {
			if p != nil && p(ep) {
				return true
			}
		}
		return false
	}
}

// Not negates a predicate.
func Not(p Predicate) Predicate {
	return func(ep EndpointInfo) bool {
		if p == nil {
			return true
		}
		return !p(ep)
	}
}

// MiddlewareFunc adapts an error-returning middleware function into a standard
// [Middleware]. If fn returns a non-nil error, it is encoded with [errs.HTTPError]
// using the same error-mapping rules as typed endpoints.
func MiddlewareFunc(fn func(w http.ResponseWriter, r *http.Request, next http.Handler) error) Middleware {
	return func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if err := fn(w, r, next); err != nil {
				label := ""
				if info, ok := EndpointFromContext(r.Context()); ok {
					label = info.label()
				}
				errs.HTTPError(w, answerError(r, label, err))
			}
		})
	}
}
