package gateway

import (
	"context"
	"encoding/json/v2"
	"fmt"
	"time"
)

// Middleware defines custom logic that the gateway runs on public requests
// before forwarding them, while returning responses, and after requests finish.
//
// Only the non-nil hook functions are invoked; unset hooks incur no overhead.
// Hooks only run for requests matching [Middleware.Match] and may inspect any
// request header, query parameter, or cookie.
//
// For a single request, a middleware's hooks run sequentially in lifecycle
// order: OnRequest, OnRequestBody, OnResponse, OnResponseBody, OnComplete.
// Hooks for different requests run concurrently.
//
// Each hook's ctx carries the request's trace context (so child spans attach
// to the request trace) and its Request Context (so [sdk.encore.dev/v2/reqctx]
// fields can be read and are forwarded on calls made via
// [sdk.encore.dev/v2/clients.Transport]).
type Middleware struct {
	// Name identifies the middleware in logs, traces, and [Completed.RejectedBy].
	// It must be kebab-case and unique within the gateway.
	Name string

	// Match selects which requests invoke this middleware. The zero [Matcher]
	// matches all requests.
	Match Matcher

	// Timeout bounds how long OnRequest and OnResponse may run before their
	// context is canceled and the hook fails. Defaults to 5 seconds when zero.
	Timeout time.Duration

	// OnError controls what happens if OnRequest fails (returns a
	// non-[*Rejection] error, panics, or times out). Defaults to [FailClosed].
	OnError ErrorPolicy

	// OnRequest runs before a request is forwarded to the target service. It
	// can modify headers ([Request.SetHeader]), set Request Context fields
	// ([Set]), attach trace attributes ([Request.SetAttributes]), and skip
	// later hooks for this request ([Request.Skip]).
	//
	// Return nil to forward the request, or return a [*Rejection] (or an error
	// wrapping one) to answer the request immediately without invoking later
	// middleware or the target service. Any other error fails the hook and is
	// handled according to OnError.
	//
	// Middleware OnRequest hooks run in the order passed to [Serve]; each sees
	// headers and Request Context fields set by earlier middleware.
	OnRequest func(ctx context.Context, req *Request) error

	// OnRequestBody observes each chunk of the request body as it is
	// forwarded, with end set to true on the final chunk. It is read-only and
	// does not block forwarding. Under heavy load, chunks that the middleware
	// cannot keep up with are dropped and logged.
	OnRequestBody func(ctx context.Context, req *Request, chunk []byte, end bool)

	// OnResponse runs with the response status and headers before they are
	// written to the client, allowing header edits ([Response.SetHeader]).
	// OnResponse hooks run in reverse order of OnRequest and only for
	// middleware that allowed the request through.
	OnResponse func(ctx context.Context, req *Request, resp *Response)

	// OnResponseBody observes each chunk of the response body as it is
	// returned, behaving like OnRequestBody.
	OnResponseBody func(ctx context.Context, req *Request, chunk []byte, end bool)

	// OnComplete runs asynchronously after the request finishes (once the
	// response has been sent or the request has aborted). It runs for every
	// matching request, including requests rejected by another middleware,
	// making it the right place for logging, metrics, and billing. Under heavy
	// load, completions that the middleware cannot keep up with are dropped
	// and logged.
	OnComplete func(ctx context.Context, done *Completed)
}

// ErrorPolicy determines how the gateway handles an OnRequest hook failure.
type ErrorPolicy int

const (
	// FailClosed rejects the request when OnRequest fails, returning 503
	// Service Unavailable on timeout or overload (signaling clients can retry)
	// and 500 Internal Server Error otherwise. Use FailClosed for security
	// middleware such as authentication so failures never allow unauthorized
	// traffic through.
	FailClosed ErrorPolicy = iota
	// FailOpen forwards the request unchanged when OnRequest fails. Use
	// FailOpen for non-critical middleware, such as a rate limiter backed by
	// an unavailable store.
	FailOpen
)

// Hooks is a bitmask of middleware hooks that can be skipped via
// [Request.Skip].
type Hooks uint8

const (
	// RequestBodyHook identifies the OnRequestBody hook.
	RequestBodyHook Hooks = 1 << 1
	// ResponseHook identifies the OnResponse hook.
	ResponseHook Hooks = 1 << 2
	// ResponseBodyHook identifies the OnResponseBody hook.
	ResponseBodyHook Hooks = 1 << 3
	// CompleteHook identifies the OnComplete hook.
	CompleteHook Hooks = 1 << 4

	// requestHook identifies OnRequest, which cannot be skipped because it is
	// the hook that calls Skip.
	requestHook Hooks = 1
)

// hookNames maps hook flags to their names in the core's Interest JSON.
var hookNames = []struct {
	hook Hooks
	name string
}{
	{requestHook, "request"},
	{RequestBodyHook, "requestBody"},
	{ResponseHook, "response"},
	{ResponseBodyHook, "responseBody"},
	{CompleteHook, "complete"},
}

// hooks returns the bitmask of hooks defined on mw.
func (mw *Middleware) hooks() Hooks {
	var h Hooks
	if mw.OnRequest != nil {
		h |= requestHook
	}
	if mw.OnRequestBody != nil {
		h |= RequestBodyHook
	}
	if mw.OnResponse != nil {
		h |= ResponseHook
	}
	if mw.OnResponseBody != nil {
		h |= ResponseBodyHook
	}
	if mw.OnComplete != nil {
		h |= CompleteHook
	}
	return h
}

// defaultTimeout is the default Timeout when Middleware.Timeout is zero.
const defaultTimeout = 5 * time.Second

func (mw *Middleware) timeout() time.Duration {
	if mw.Timeout > 0 {
		return mw.Timeout
	}
	return defaultTimeout
}

// reads declares the request and response fields forwarded from the core.
// Cookies are parsed lazily from the Cookie header in Go rather than in the core.
var reads = map[string][]string{
	"headers":         {"*"},
	"query":           {"*"},
	"cookies":         {},
	"responseHeaders": {"*"},
}

// spec encodes mw into the registration JSON expected by the gateway core.
func (mw *Middleware) spec() (string, error) {
	var hooks []string
	h := mw.hooks()
	for _, hn := range hookNames {
		if h&hn.hook != 0 {
			hooks = append(hooks, hn.name)
		}
	}
	interest := map[string]any{
		"hooks": hooks,
		"reads": reads,
	}
	if !mw.Match.matchesAll() {
		interest["match"] = mw.Match
	}
	spec := map[string]any{
		"name":      mw.Name,
		"interest":  interest,
		"timeoutMs": mw.timeout().Milliseconds(),
	}
	switch mw.OnError {
	case FailClosed:
		spec["onError"] = "failClosed"
	case FailOpen:
		spec["onError"] = "failOpen"
	default:
		return "", fmt.Errorf("gateway: middleware %q has an unknown OnError %d", mw.Name, mw.OnError)
	}
	b, err := json.Marshal(spec, json.Deterministic(true))
	if err != nil {
		return "", fmt.Errorf("gateway: middleware %q: %w", mw.Name, err)
	}
	return string(b), nil
}
