// Package api serves declarative, typed HTTP and streaming endpoints for Go
// services in Encore v2.
//
// It is Encore's API framework for Go, published in its own module
// (framework.encore.dev/v2) alongside the errs package and built on the
// Encore Infra SDK (sdk.encore.dev/v2). Services that declare their API in a
// spec or use another HTTP framework do not need this package.
//
//	import "framework.encore.dev/v2/api"
//
// To opt in, set "type": "encore-api" in the service's encore.service.json.
// Encore then derives the service's API specification from the service's
// declarative [Service] (or [Stateless]) tree:
//
//	{"name": "users", "lang": "go", "type": "encore-api"}
//
// Declare exactly one package-level [Service] (or [Stateless]) variable
// anywhere in the service's directory subtree (in package main, the root
// package, or a dedicated subpackage such as users/api):
//
//	type Service struct{ DB postgres.DatabaseRef }
//
//	var API = api.Service[*Service]{
//		Routes: api.Routes[*Service]{
//			"GET /users/{id}": {
//				Expose: []string{"api"},
//				Tags:   api.Tags{"access": "public"},
//				Handle: api.Handler((*Service).Get),
//			},
//			"POST /users": {
//				Expose: []string{"api"},
//				Handle: api.Handler((*Service).Create),
//			},
//		},
//	}
//
//	func (s *Service) Get(ctx context.Context, p *GetParams) (*User, error)       { ... }
//	func (s *Service) Create(ctx context.Context, p *CreateParams) (*User, error) { ... }
//
// The service holds a [sdk.encore.dev/v2/storage/postgres.DatabaseRef], not a
// *postgres.Database: Encore grants the service only the privileges it can
// see used, so a database can't be stored in a struct (ENC0034). Create the
// handle, such as db.Write() or db.Read(), where the service is constructed.
//
// In main, construct the service, bind it to the API tree, and serve it with
// [sdk.encore.dev/v2.Run]:
//
//	var db = postgres.NewDatabase("users", postgres.DatabaseConfig{Migrations: "./migrations"})
//
//	func main() {
//		srv := users.API.Bind(&users.Service{DB: db.Write()})
//		if err := encore.Run(srv); err != nil {
//			log.Fatal(err)
//		}
//	}
//
// [Service.Bind] compiles all request/response codecs and checks route
// configuration eagerly at startup, returning a [*Server] that implements
// [http.Handler]. Unlike legacy Encore, it works standalone outside Encore
// (for example, in unit tests with [net/http/httptest.NewServer] or plain
// "go run").
//
// # Receivers, interfaces, stateless APIs, and subpackages
//
// The receiver type S of [Service] may be a pointer (*Service), a value
// (Service), or an interface (type Handler interface { Get(...); ... } using
// Handler.Get). Declaring the API against an interface lets the API definition
// live in a separate subpackage without circular imports and makes handler
// mocking trivial in tests.
//
// For services whose endpoints are plain package-level functions with no
// receiver struct, declare [Stateless] with [Func], [FuncNoReq], [FuncNoResp],
// [FuncVoid], [FuncRaw], or [FuncStreamIn]… adapters and call API.Bind().
//
// Subpackages can export reusable [Group] values and compose them under a URL
// prefix via [Service.Groups] or [Group.Groups]. When a subpackage has its own
// receiver type C, adapt it with [Sub]:
//
//	Groups: api.Groups[*Service]{
//		"/admin": api.Sub((*Service).Admin, admin.Routes),
//	}
//
// # Route keys, inheritance, and options
//
// Keys in [Routes] take the form "METHOD /path", "M1,M2 /path", or "/path".
// When a key omits the HTTP method (and [Route.Methods] is empty), defaults
// apply: GET for streams, all methods for [Raw], POST when taking a request
// struct, and GET and POST otherwise. Specifying methods in both the key and
// [Route.Methods] is an error.
//
// Groups and routes inherit properties from their parent:
//
//   - Expose: nil inherits the parent's gateways; a non-nil slice overrides
//     it (so []string{} explicitly marks a route internal-only inside an
//     exposed group).
//   - Tags: key-value [Tags] merge by key (Domain -> Service -> Group -> Route,
//     child overrides parent).
//   - Sensitive: inherited (parent || child); limits request recording to
//     method, route, status code, and timing.
//   - BodyLimit: 0 inherits (defaulting to [DefaultBodyLimit], 2 MiB); a
//     positive byte count (using [KB], [KiB], [MB], [MiB], [GB], [GiB]) sets
//     an explicit limit; [NoBodyLimit] (-1) disables the limit. It applies to
//     [Raw] and [FuncRaw] routes too. A request whose Content-Length is over
//     the limit is answered with 413 (code invalid_argument) and the handler
//     is not called. A body sent without a length is limited before any
//     middleware runs: the read that passes the limit fails with a
//     [*net/http.MaxBytesError], which a typed route answers with 413 and a
//     raw route's handler answers as it sees fit. A raw route that takes
//     large uploads sets a higher limit or [NoBodyLimit]. Streams take no
//     body and have no limit.
//   - Use: middleware chains compose outermost-first (Service -> Group -> Route).
//
// Endpoint names default to the Go method or function name (overridable with
// [Route.Name]); documentation comments are read from the handler declaration
// (overridable with [Route.Doc]).
//
// # Handler adapters and signatures
//
// Every route sets [Route.Handle] using a typed adapter that preserves compile-
// time type checking and dispatches directly without reflection call overhead:
//
//   - [Handler]: func(S, context.Context, *Req) (*Resp, error)
//   - [NoReq]:   func(S, context.Context) (*Resp, error)
//   - [NoResp]:  func(S, context.Context, *Req) error
//   - [Void]:    func(S, context.Context) error
//   - [Raw]:     func(S, http.ResponseWriter, *http.Request)
//   - Streams:   [HandleStreamIn], [HandleStreamInReq], [HandleStreamInResp],
//     [HandleStreamInReqResp], [HandleStreamOut], [HandleStreamOutReq],
//     [HandleStreamInOut], [HandleStreamInOutReq]
//   - Stateless: [Func], [FuncNoReq], [FuncNoResp], [FuncVoid], [FuncRaw],
//     and [FuncStreamIn]… equivalents
//
// Req and Resp must be struct types. The context passed to the handler carries
// its trace, Encore Request Context (sdk.encore.dev/v2/reqctx), and matched
// endpoint metadata ([EndpointFromContext]).
//
// # Request and response mapping
//
// On a request struct, field tags control where each field is read from:
// path:"name" binds the route's {name} parameter, while header:"Name",
// query:"name", and cookie:"name" read from an HTTP header, query parameter,
// or cookie. Using "-" as the tag name excludes the field. Untagged fields
// default to query parameters in snake_case (for example, PageSize becomes
// page_size) on GET, HEAD, and DELETE requests, and to JSON body fields (named
// according to encoding/json/v2) on all other methods.
//
// Path, query, header, and cookie fields can be strings, booleans, integers,
// floats, named types with those underlying types, or types implementing
// encoding.TextUnmarshaler (such as time.Time, which parses RFC 3339). Query
// and header fields may also be slices of those types for repeated values. An
// empty value leaves a number or boolean at its zero value; an unparseable
// value returns 400 Bad Request.
//
// Request bodies are decoded using encoding/json/v2 with its default options,
// and an empty body is allowed. Fields bound to a path, query, header, or
// cookie keep the value from that location even if the JSON body contains a
// matching key. Standard encoding/json/v2 rules apply: field names are
// case-sensitive, duplicate object keys and invalid UTF-8 are rejected, nil
// slices and maps marshal as [] and {}, `json:",string"` quotes numbers, an
// embedded map[string]T or jsontext.Value tagged `json:",embed"` captures
// unknown fields, and time.Duration has no default JSON representation.
//
// On a response struct, fields tagged header:"Name" are sent as HTTP response
// headers and omitted from the body (empty strings and empty slices are not
// sent). Fields tagged cookie:"name" set response cookies using an http.Cookie
// (or *http.Cookie) or a plain value; if an http.Cookie has an empty Name, the
// tag name is used, and an empty value sets no cookie. An integer field tagged
// encore:"httpstatus" sets the HTTP status code (defaulting to 200 when zero).
// All other fields are encoded into the JSON response body with
// encoding/json/v2. Returning a nil response pointer writes the JSON body null,
// and an endpoint with no response type returns 200 OK with an empty body.
// Headers prefixed with X-Encore- are reserved by Encore and cannot be set by
// struct fields.
//
// The final segment of a route may be a wildcard, {*name} (or *name),
// capturing the remainder of the path into a string field tagged path:"name".
//
// # Validation
//
// If the request struct (or a pointer to it) has a Validate() error method, it
// is called once the request is decoded and before the endpoint runs. An error
// stops the request: an *errs.Error is answered as it is, and any other error
// with 400 Bad Request, code invalid_argument, and the message
// "validation failed: " followed by the error's text.
//
// A stream's handshake is validated the same way, before the connection is
// accepted. Stream messages are not validated.
//
// # Errors
//
// Returning an *errs.Error (framework.encore.dev/v2/errs) writes the error as
// encoded by the errs package, with the HTTP status derived from its error
// code. Standard errors mapped by errs.Code—such as context errors,
// sql.ErrNoRows (not_found), and database errors identified by SQLSTATE—are
// converted automatically. Any other error is logged and returned as 500
// Internal Server Error with code internal and no internal details exposed to
// the client. Panics in endpoints are recovered, logged, and handled the same
// way.
//
// # Streams
//
// An endpoint whose last parameter is a [*StreamIn], [*StreamOut], or
// [*StreamInOut] exchanges JSON messages with its client over a WebSocket.
// The optional handshake parameter is decoded like a GET request's struct
// before the connection is accepted. A stream's method is always GET (omitting
// the method or writing GET are both accepted; other methods and route-level
// BodyLimit cannot be set). A *Resp returned from a [StreamIn]
// endpoint is sent as the last message.
//
// To test a stream endpoint directly without a server, create an in-memory
// pair with package apitest.
//
// # Middleware and endpoint metadata
//
// Middleware can be attached in three places, running outermost-first in this
// order:
//
//  1. [Server.Use] wraps every request handled by the server (including 404/405).
//  2. [Server.UseFor] applies middleware to endpoints matching a [Predicate]
//     (such as [Exposed], [Gateway], [HasTag], [Tag], [IsRaw], [IsStream],
//     composed with [And], [Or], [Not]). Predicates run once at server build
//     time against effective metadata (including domain/service tags and
//     encore.service.json / gateway expose rules when running under Encore).
//  3. [Service.Use], [Group.Use], and [Route.Use] wrap routes in that subtree.
//
// Inside any middleware or endpoint handler, [EndpointFromContext] returns the
// matched [EndpointInfo]. [MiddlewareFunc] adapts an error-returning middleware
// function so returned errors are encoded with [errs.HTTPError].
//
// # Endpoint interceptors
//
// Interceptors wrap unary handlers inside all HTTP middleware. They see the
// decoded, validated request and the handler's response or error before the
// framework encodes it. Raw and streaming endpoints, unmatched requests, and
// requests that fail decoding or validation skip interceptors.
//
// Use [Server.Intercept] or [Server.InterceptFor] for shared interceptors.
// They run first, followed by the Intercept lists on the service, enclosing
// groups, and route, then the typed interceptors passed to the handler adapter.
// The first in each list runs outermost. Each interceptor may call next once
// or return a [Response] directly to skip the rest of the chain.
//
// For compile-time checking, pass interceptors after the handler, as in
// api.Handler((*Service).Get, localize). The handler signature stays the same.
// See [Interceptor] for an example combining both registration styles.
//
// A missing request or response uses [NoPayload] in typed interceptors and
// nil in shared interceptors. [Request.HTTP] gives read-only access to the
// HTTP request. Pass a derived context with [Request.WithContext]. A non-nil
// [Response.Err] takes precedence over the payload. [Response.HTTPStatus]
// overrides the status from a response field or error code when nonzero.
// Headers added with [Response.Header] are sent with successes and errors.
//
// # Tracing
//
// When running under Encore (or with [sdk.encore.dev/v2.Run]), the server
// records or enriches an OpenTelemetry SERVER span named after the matched
// route (such as "GET /users/{id}") with HTTP semantic convention attributes
// and sensitive-field redaction. Do not wrap the server in otelhttp.
package api
