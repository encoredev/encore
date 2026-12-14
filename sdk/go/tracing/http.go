package tracing

import (
	"context"
	"fmt"
	"net/http"
	"strconv"
	"strings"
	"unicode"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/serverspan"
	"sdk.encore.dev/v2/redaction"
)

// Middleware wraps next to trace incoming HTTP requests as server spans,
// extracting W3C Trace Context and Encore Request Context. encore.Run applies
// it automatically; otherwise, wrap your router once:
//
//	handler := tracing.Middleware(mux)
//
// When the request finishes, the span is named using the HTTP method and the
// matched route: either the route set with [SetRoute] (which takes precedence)
// or the [http.ServeMux] pattern without its method or host prefix (for
// example, "GET /orders/{id}" becomes "/orders/{id}"). Requests that match no
// route are named by HTTP method only. When a deployed redaction policy
// resolves a canonical route, that route is used. Unrecognized HTTP methods
// are recorded as "_OTHER" with the original method in a separate attribute.
//
// The request's URL path, query, and User-Agent are recorded as redacted by
// the deployed policy once the request completes; handlers may omit them (as
// the API framework does for sensitive endpoints). Responses with status >= 500
// and write errors mark the span as an error. Panics are recorded as span
// exceptions and re-panicked unchanged without writing a response. Requests
// already traced by Middleware are not traced again.
//
// For optional ResponseWriter capabilities (Flush, Hijack, deadlines, etc.),
// use [http.ResponseController], which follows the underlying Unwrap chain and
// returns [http.ErrNotSupported] when unavailable. Do not type-assert the
// wrapped ResponseWriter directly—it statically implements Flush, FlushError,
// Hijack, Push, ReadFrom, and WriteString regardless of underlying support
// (Flush ignores errors, and CloseNotifier is not exposed; use Request.Context
// for cancellation). Uncommitted ReadFrom sources are wrapped so non-empty
// reads count as write attempts (including rejected writes), which may disable
// zero-copy fast paths.
//
// Middleware does not install OpenTelemetry globals. Do not wrap a handler in
// both Middleware and another server tracing middleware such as otelhttp.
func Middleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if serverspan.From(r.Context()) != nil {
			next.ServeHTTP(w, r)
			return
		}
		ctx, req := serverspan.New(r.Context())
		serve(w, r.WithContext(ctx), req, next)
	})
}

// SetRoute names the span of the request ctx belongs to after route, a
// fixed route template such as "/orders/{id}", never a request path: for a
// router other than net/http.ServeMux, whose pattern [Middleware] cannot
// read. Call it from the router's middleware, once it has matched the
// route. It does nothing for a request [Middleware] does not trace.
func SetRoute(ctx context.Context, route string) {
	if req := serverspan.From(ctx); req != nil {
		req.SetRoute(route)
	}
}

// serve traces next serving r, naming the span after the route its handlers
// name, or the pattern it matched, as it ends.
func serve(w http.ResponseWriter, r *http.Request, req *serverspan.Request, next http.Handler) {
	method := boundedMethod(r.Method)
	name, attrs := method, []attribute.KeyValue{attribute.String("http.request.method", method)}
	if method == "_OTHER" {
		attrs = append(attrs, attribute.String("http.request.method_original", r.Method))
	}
	ctx := Propagator().Extract(r.Context(), propagation.HeaderCarrier(r.Header))
	ctx, raw := TracerProvider().Tracer(sdkcore.SDKScope).Start(ctx, name,
		trace.WithSpanKind(trace.SpanKindServer), trace.WithAttributes(attrs...))
	span := &Span{span: raw}
	writer := &trackingResponseWriter{ResponseWriter: w, span: span}
	// A net/http.ServeMux sets the pattern it matched on the request it is
	// given: this one.
	r = r.WithContext(ctx)
	if !raw.IsRecording() {
		// Keep the span context and writer semantics, but skip redacting
		// request data for a span the runtime will discard.
		defer span.End()
		next.ServeHTTP(writer, r)
		return
	}
	defer func() {
		p := recover()
		route := req.Route()
		if route == "" {
			route = patternRoute(r.Pattern)
		}
		name, attrs := requestAttrs(r, route, name, attrs, req.Sensitive())
		raw.SetName(name)
		raw.SetAttributes(attrs...)
		if p != nil {
			err, ok := p.(error)
			if !ok {
				err = fmt.Errorf("%v", p)
			}
			span.RecordError(err)
		} else if writer.status == 0 && !writer.hijacked {
			writer.status = http.StatusOK
		}
		if writer.status != 0 {
			raw.SetAttributes(attribute.Int("http.response.status_code", writer.status))
			// A handler's own error status, as the API Framework's with its
			// error's message, says more than the status code.
			if writer.status >= 500 && !hasErrorStatus(raw) {
				raw.SetStatus(codes.Error, strconv.Itoa(writer.status))
			}
		}
		span.End()
		if p != nil {
			panic(p)
		}
	}()
	next.ServeHTTP(writer, r)
}

// requestAttrs adds r's route, URL and User-Agent to its span's name and
// attrs, as deployed policy redacts them; sensitive, only its route.
func requestAttrs(r *http.Request, route, name string, attrs []attribute.KeyValue, sensitive bool) (string, []attribute.KeyValue) {
	safeRoute := route
	httpRedactor := redaction.New().HTTP(r.Method, r.URL.RequestURI())
	target, err := httpRedactor.RequestURL()
	if err == nil {
		if target.Route != nil {
			safeRoute = *target.Route
		}
		if !sensitive {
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
	}
	if safeHTTPRoute(safeRoute) {
		name += " " + safeRoute
		attrs = append(attrs, attribute.String("http.route", safeRoute))
	}
	return name, attrs
}

// patternRoute is the route of a net/http.ServeMux pattern,
// "[METHOD ][HOST]/PATH": its path.
func patternRoute(pattern string) string {
	if i := strings.IndexByte(pattern, '/'); i >= 0 {
		return pattern[i:]
	}
	return ""
}

func boundedMethod(method string) string {
	switch method {
	case http.MethodGet, http.MethodHead, http.MethodPost, http.MethodPut,
		http.MethodDelete, http.MethodConnect, http.MethodOptions, http.MethodTrace, http.MethodPatch, "QUERY":
		return method
	default:
		return "_OTHER"
	}
}

// safeHTTPRoute rejects non-path templates and embedded request metadata.
func safeHTTPRoute(route string) bool {
	return strings.HasPrefix(route, "/") && !strings.HasPrefix(route, "//") &&
		!strings.ContainsAny(route, "?#") && strings.IndexFunc(route, func(r rune) bool {
		return unicode.IsSpace(r) || unicode.IsControl(r)
	}) < 0
}
