// Package gateway lets you run custom Go middleware inside an application's
// API gateway to authenticate, authorize, rate-limit, log, or meter public
// requests before they reach a service and after responses return.
//
// To host a gateway with custom middleware, add a "gateway" section to a
// service's encore.service.json (accepting the same options as
// encore.gateway.json except "name", which is taken from the service name):
//
//	{
//		"name": "edge",
//		"lang": "go",
//		"gateway": {}
//	}
//
// In that service's main function, pass your middleware to [Serve]:
//
//	func main() {
//		if err := gateway.Serve(authenticate, limit); err != nil {
//			log.Fatal(err)
//		}
//	}
//
// Like any other service, a gateway service can declare its own secrets,
// caches, databases, topics, and configs, and can call other services.
//
// # Hooks
//
// Each [Middleware] is only invoked for the hooks it defines:
//
//   - OnRequest runs before the request is forwarded. It can modify headers,
//     set Request Context fields, allow the request through, or reject it.
//   - OnRequestBody and OnResponseBody observe chunks of the request and
//     response bodies as they stream.
//   - OnResponse runs before response headers are written to the client,
//     allowing header modifications.
//   - OnComplete runs asynchronously after the request finishes, making it
//     ideal for logging, metrics, and billing.
//
// A middleware only runs for requests matching its [Middleware.Match] rule
// ([Matcher]). Encore evaluates matchers before dispatching to Go, so
// non-matching requests incur no Go overhead, and requests that only match an
// OnComplete hook incur no latency on the request path. Hooks can inspect any
// request header, query parameter, or cookie.
//
// Middleware only sees public requests routed by the gateway. Internal
// service-to-service calls, Pub/Sub deliveries, and unmatched paths are
// handled internally by Encore. CORS preflight requests are also handled by
// the gateway unless CORS is disabled (`"cors": false`), in which case they
// are routed like regular requests.
//
// # Answering a request
//
// Return nil from OnRequest to forward the request to the target service, or
// return a [*Rejection] to answer immediately. Use [Reject] for a standard
// Encore error response, or [Respond] for a custom HTTP response:
//
//	OnRequest: func(ctx context.Context, req *gateway.Request) error {
//		if req.Header("Authorization") == "" {
//			return gateway.Reject(gateway.Unauthenticated, "missing token")
//		}
//		return nil
//	},
//
// Any other error, panic, or timeout is treated as a hook failure and handled
// according to [Middleware.OnError]: [FailClosed] rejects the request, while
// [FailOpen] forwards it unchanged.
//
// # Request Context
//
// OnRequest can attach [sdk.encore.dev/v2/reqctx] fields to forwarded requests
// using [Set] (for example, the authenticated user, tenant, or plan). Every
// downstream service that handles the request—or is called with its
// context—can read those fields. Encore strips incoming Request Context
// headers from external clients and signs them between containers, so clients
// cannot spoof them:
//
//	if err := gateway.Set(req, auth.CurrentUser, user); err != nil {
//		return err
//	}
//
// Use [Get] to read fields set by earlier middleware. Hook contexts also carry
// these fields, so [reqctx.Field.Get] works inside hooks as well.
//
// # State
//
// Use [Request.SetState] to pass per-request data between hooks of the same
// middleware (for example, saving the authenticated user in OnRequest for
// billing in OnComplete). Encore discards the state once the request finishes.
//
// # Concurrency
//
// For a given request, a middleware's hooks execute sequentially in lifecycle
// order; hooks for different requests execute concurrently.
// [Middleware.Timeout] bounds how long OnRequest and OnResponse may block a
// request. To limit concurrency against an external dependency, use a
// semaphore (such as a buffered channel) inside your hook.
//
// If the Go process falls far behind incoming traffic, the gateway rejects
// hooks that cannot be queued and applies the middleware's [ErrorPolicy]
// rather than queueing requests indefinitely.
package gateway
