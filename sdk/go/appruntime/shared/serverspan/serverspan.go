// Package serverspan is how the handlers a request reaches tell the server
// span Encore started for it, as encore.Run does for every request, what
// they know of it: the route it matched, and whether it is sensitive. With
// it, sdk.encore.dev/v2/tracing.SetRoute and the API Framework's server
// name that span rather than start one of their own.
package serverspan

import (
	"context"
	"sync"
)

// Request is what the handlers have told of a request's server span.
type Request struct {
	mu        sync.Mutex
	route     string
	sensitive bool
}

type key struct{}

// New returns ctx with a Request for its server span.
func New(ctx context.Context) (context.Context, *Request) {
	req := &Request{}
	return context.WithValue(ctx, key{}, req), req
}

// From is the Request of ctx's server span, or nil if Encore started none
// that handlers name, as when each route is traced on its own.
func From(ctx context.Context) *Request {
	req, _ := ctx.Value(key{}).(*Request)
	return req
}

// SetRoute names the span after route, a fixed route template. The
// innermost handler's route wins: it is told last.
func (r *Request) SetRoute(route string) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.route = route
}

// MarkSensitive leaves the request's URL and headers out of the span: it
// records only the method, the route and the status.
func (r *Request) MarkSensitive() {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.sensitive = true
}

// Route is the route the handlers named, empty for none.
func (r *Request) Route() string {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.route
}

// Sensitive reports whether a handler marked the request sensitive.
func (r *Request) Sensitive() bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.sensitive
}
