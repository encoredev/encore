package gateway

import "encoding/json/v2"

// Matcher selects which requests a [Middleware] runs on based on target
// service, route, HTTP method, path, headers, query parameters, or cookies.
// Combine matchers with [All], [AnyOf], and [Not]:
//
//	gateway.All(
//		gateway.Service("billing", "invoices"),
//		gateway.Not(gateway.PathPrefix("/billing/webhooks")),
//		gateway.Header("x-tenant-id", gateway.Present()),
//	)
//
// The zero Matcher matches all requests.
//
// Encore compiles matchers against the gateway's route table at startup so
// per-request checks are fast and non-matching requests never invoke Go.
// Matchers evaluate the original incoming request as sent by the client:
// header edits made by earlier middleware do not affect whether later
// middleware match.
type Matcher struct {
	// expr holds the matcher expression serialized as Interest JSON; nil
	// matches everything.
	expr any
}

// MarshalJSON encodes m into the gateway core's Interest JSON format.
func (m Matcher) MarshalJSON() ([]byte, error) {
	if m.expr == nil {
		// Empty conjunction evaluates to true.
		return json.Marshal(map[string]any{"all": []Matcher{}})
	}
	return json.Marshal(m.expr, json.Deterministic(true))
}

// matchesAll reports whether m is the zero Matcher.
func (m Matcher) matchesAll() bool { return m.expr == nil }

// All matches requests that satisfy every matcher in ms. With no arguments,
// All matches every request.
func All(ms ...Matcher) Matcher {
	return Matcher{map[string]any{"all": ms}}
}

// AnyOf matches requests that satisfy at least one matcher in ms. With no
// arguments, AnyOf matches no requests.
func AnyOf(ms ...Matcher) Matcher {
	return Matcher{map[string]any{"anyOf": ms}}
}

// Not matches requests that do not satisfy m.
func Not(m Matcher) Matcher {
	return Matcher{map[string]any{"not": m}}
}

// Service matches requests routed to any of the named services.
func Service(services ...string) Matcher {
	return Matcher{map[string]any{"service": services}}
}

// Route matches requests handled by the gateway route with the given path
// template (for example, "/users/{id}") and HTTP method. Pass an empty method
// to match any HTTP method. Parameter names are ignored during matching, so
// "/users/{userID}" matches the same route as "/users/{id}". A method of "GET"
// matches HEAD requests too, as for [Method].
func Route(method, template string) Matcher {
	route := map[string]any{"template": template}
	if method != "" {
		route["method"] = method
	}
	return Matcher{map[string]any{"route": route}}
}

// Method matches requests using any of the given HTTP methods (for example,
// "POST"). "GET" matches HEAD requests too, since services answer HEAD with
// the GET handler; the middleware still sees HEAD as the request's method.
func Method(methods ...string) Matcher {
	return Matcher{map[string]any{"method": methods}}
}

// Path matches requests whose path equals path. Paths are matched as the
// router matches them, each segment percent-decoded ("/a%3Ab" is "/a:b"),
// so write path decoded too. Trailing slashes are ignored, matching router
// behavior.
func Path(path string) Matcher {
	return Matcher{map[string]any{"path": map[string]string{"exact": path}}}
}

// PathPrefix matches requests whose path begins with prefix on whole-segment
// boundaries. For example, "/admin" matches "/admin" and "/admin/users", but
// not "/administrators". Like [Path], it matches the path with each segment
// percent-decoded, so write prefix decoded too.
func PathPrefix(prefix string) Matcher {
	return Matcher{map[string]any{"path": map[string]string{"prefix": prefix}}}
}

// PathGlob matches requests whose path matches glob, where a "*" segment
// matches any single segment and "**" matches zero or more segments (for
// example, "/users/*/posts/**"). Like [Path], it matches the path with each
// segment percent-decoded, so write glob decoded too.
func PathGlob(glob string) Matcher {
	return Matcher{map[string]any{"path": map[string]string{"glob": glob}}}
}

// Header matches requests whose header name satisfies c. Header names are
// matched case-insensitively; values are compared as sent.
func Header(name string, c Cond) Matcher {
	return field("header", name, c)
}

// Query matches requests whose query parameter name satisfies c. Names are
// case-sensitive; values are percent-decoded before comparison.
func Query(name string, c Cond) Matcher {
	return field("query", name, c)
}

// Cookie matches requests whose cookie name satisfies c. Names are
// case-sensitive; values are compared as sent.
func Cookie(name string, c Cond) Matcher {
	return field("cookie", name, c)
}

func field(kind, name string, c Cond) Matcher {
	return Matcher{map[string]any{kind: map[string]any{"name": name, "cond": c}}}
}

// Cond specifies a condition on a header, query parameter, or cookie value
// for [Header], [Query], and [Cookie]. When a field appears multiple times,
// any condition other than [Absent] matches if at least one value satisfies it.
//
// The zero Cond behaves like [Present].
type Cond struct {
	expr map[string]any
}

// MarshalJSON encodes c into the gateway core's Interest JSON format.
func (c Cond) MarshalJSON() ([]byte, error) {
	if c.expr == nil {
		return Present().MarshalJSON()
	}
	return json.Marshal(c.expr, json.Deterministic(true))
}

// Present matches when the field is present.
func Present() Cond { return Cond{map[string]any{"present": true}} }

// Absent matches when the field is absent.
func Absent() Cond { return Cond{map[string]any{"absent": true}} }

// Equals matches when the field's value equals value.
func Equals(value string) Cond { return Cond{map[string]any{"equals": value}} }

// Prefix matches when the field's value starts with prefix (for example,
// "Bearer ").
func Prefix(prefix string) Cond { return Cond{map[string]any{"prefix": prefix}} }

// OneOf matches when the field's value equals any entry in values.
func OneOf(values ...string) Cond { return Cond{map[string]any{"oneOf": values}} }

// Regexp matches when pattern (RE2 syntax) matches the field's entire value.
// An invalid regular expression causes [Serve] to return an error.
func Regexp(pattern string) Cond { return Cond{map[string]any{"regex": pattern}} }
