package clients

import (
	"errors"
	"net/http"
	"time"

	"sdk.encore.dev/v2/internal/clientcall"
)

// ErrCode represents an Encore/gRPC error code returned by a failed service
// call (matching framework.encore.dev/v2/errs).
type ErrCode string

const (
	// OK indicates no error (returned by [Code] for a nil error).
	OK                 ErrCode = "ok"                  // 200
	Canceled           ErrCode = "canceled"            // 499
	Unknown            ErrCode = "unknown"             // 500
	InvalidArgument    ErrCode = "invalid_argument"    // 400
	DeadlineExceeded   ErrCode = "deadline_exceeded"   // 504
	NotFound           ErrCode = "not_found"           // 404
	AlreadyExists      ErrCode = "already_exists"      // 409
	PermissionDenied   ErrCode = "permission_denied"   // 403
	ResourceExhausted  ErrCode = "resource_exhausted"  // 429
	FailedPrecondition ErrCode = "failed_precondition" // 400
	Aborted            ErrCode = "aborted"             // 409
	OutOfRange         ErrCode = "out_of_range"        // 400
	Unimplemented      ErrCode = "unimplemented"       // 501
	Internal           ErrCode = "internal"            // 500
	Unavailable        ErrCode = "unavailable"         // 503
	DataLoss           ErrCode = "data_loss"           // 500
	Unauthenticated    ErrCode = "unauthenticated"     // 401
)

var codeStatus = map[ErrCode]int{
	OK:                 200,
	Canceled:           499,
	Unknown:            500,
	InvalidArgument:    400,
	DeadlineExceeded:   504,
	NotFound:           404,
	AlreadyExists:      409,
	PermissionDenied:   403,
	ResourceExhausted:  429,
	FailedPrecondition: 400,
	Aborted:            409,
	OutOfRange:         400,
	Unimplemented:      501,
	Internal:           500,
	Unavailable:        503,
	DataLoss:           500,
	Unauthenticated:    401,
}

// HTTPStatus returns the HTTP status code corresponding to c, or 500 for
// unrecognized codes.
func (c ErrCode) HTTPStatus() int {
	if status, ok := codeStatus[c]; ok {
		return status
	}
	return 500
}

// String returns the snake_case code string (for example, "not_found").
func (c ErrCode) String() string { return string(c) }

// CallError represents a failed call to another service, whether due to an
// error response or a transport/client failure.
type CallError struct {
	// Code is the error code: from the service's Encore error body or gRPC
	// status; Unavailable if no response was received; DeadlineExceeded if the
	// context deadline or client timeout elapsed; InvalidArgument if a
	// required input field was missing; otherwise derived from the HTTP status
	// code (for example, NotFound for 404).
	Code ErrCode
	// Message describes what went wrong, as reported by the service or client.
	Message string
	// Status is the HTTP status code of the response, or the canonical status
	// for Code on gRPC/GraphQL errors. Zero if no response was received or the
	// call failed before being sent.
	Status int
	// GraphQLErrors holds the errors returned by a GraphQL response, or nil
	// for non-GraphQL calls. Code is taken from the first error's
	// extensions.code when valid, or Unknown otherwise.
	GraphQLErrors []GraphQLError
	// Details holds decoded gRPC error details (each a proto.Message resolved
	// via protobuf-go's global registry, or an *anypb.Any for unknown types),
	// or nil for non-gRPC calls.
	Details []any
	// Err holds the underlying client, transport, context, or decoding error,
	// if any (or the connect-go error for gRPC responses).
	Err error
}

// NewCallError creates a [*CallError] with the given code, message, and the
// corresponding HTTP status—useful when mocking service calls in tests.
func NewCallError(code ErrCode, message string) *CallError {
	return &CallError{Code: code, Message: message, Status: code.HTTPStatus()}
}

// Error formats the error as "<code>: <message>" (for example, "not_found: no such product").
func (e *CallError) Error() string {
	return string(e.Code) + ": " + e.Message
}

// Unwrap returns [CallError.Err].
func (e *CallError) Unwrap() error { return e.Err }

// GraphQLError represents a single error entry in a GraphQL response.
type GraphQLError struct {
	Message    string            `json:"message"`
	Path       []any             `json:"path,omitempty"`
	Locations  []GraphQLLocation `json:"locations,omitempty"`
	Extensions map[string]any    `json:"extensions,omitempty"`
}

// GraphQLLocation identifies a line and column in a GraphQL document.
type GraphQLLocation struct {
	Line   int `json:"line"`
	Column int `json:"column"`
}

// Code extracts the [ErrCode] from err: [OK] for nil, the error's code if err
// unwraps to a [*CallError], and [Unknown] for any other error.
func Code(err error) ErrCode {
	if err == nil {
		return OK
	}
	var callErr *CallError
	if errors.As(err, &callErr) {
		return callErr.Code
	}
	return Unknown
}

// UnlessNotFound converts a [NotFound] [*CallError] into the zero value of T
// and a nil error, returning all other results and errors unchanged.
//
//	product, err := clients.UnlessNotFound(catalogopenapi.GetProduct(ctx, in))
//	if err != nil {
//		return nil, err
//	}
//	if product == nil {
//		// Product does not exist.
//	}
func UnlessNotFound[T any](v T, err error) (T, error) {
	if Code(err) == NotFound {
		var zero T
		return zero, nil
	}
	return v, err
}

// CallOption configures a single call made through a generated service client
// (see [WithHeader], [WithTimeout], and [WithResponseInfo]).
type CallOption func(*clientcall.Options)

// ResponseInfo holds response metadata captured from a service call when passed
// to [WithResponseInfo].
//
// For unary HTTP, GraphQL, and gRPC calls, Status, Header, and Trailer are
// populated before the call returns (including on error responses). For
// streaming calls, Status and Header are populated once the server sends
// response headers, and Trailer is populated once the stream ends. Status is 0
// when no response was received.
type ResponseInfo struct {
	// Status is the HTTP status code of the response, or 0 if no response was
	// received.
	Status int
	// Header holds the response headers (initial metadata for gRPC calls, or
	// error metadata on a gRPC error response).
	Header http.Header
	// Trailer holds the response trailers (trailing metadata for gRPC calls).
	Trailer http.Header
}

// Cookies parses and returns the cookies set in the Set-Cookie headers of
// [ResponseInfo.Header].
func (r *ResponseInfo) Cookies() []*http.Cookie {
	if r == nil || len(r.Header) == 0 {
		return nil
	}
	return (&http.Response{Header: r.Header}).Cookies()
}

// WithResponseInfo populates info with the response's HTTP status code,
// headers, and trailers (for gRPC/HTTP trailers).
//
// If info is nil, this option has no effect. Reusing the same ResponseInfo
// across sequential calls resets its fields at the start of each call; do not
// share a single ResponseInfo across concurrent calls.
func WithResponseInfo(info *ResponseInfo) CallOption {
	if info == nil {
		return func(*clientcall.Options) {}
	}
	return func(o *clientcall.Options) {
		o.ResetResponse = func() {
			info.Status = 0
			info.Header = nil
			info.Trailer = nil
		}
		o.SetResponseHeader = func(status int, header http.Header) {
			info.Status = status
			if header != nil {
				info.Header = header.Clone()
			} else {
				info.Header = make(http.Header)
			}
		}
		o.SetResponseTrailer = func(trailer http.Header) {
			if len(trailer) > 0 {
				info.Trailer = trailer.Clone()
			}
		}
	}
}

// WithHeader sets an HTTP header for a single call, overriding any header of
// the same name configured on the client.
func WithHeader(name, value string) CallOption {
	return func(o *clientcall.Options) {
		if o.Header == nil {
			o.Header = make(http.Header)
		}
		o.Header.Set(name, value)
	}
}

// WithTimeout sets a timeout for a single call, overriding the client's
// Timeout (while still respecting any earlier deadline on ctx). A duration of
// zero or less disables the client's Timeout so only ctx's deadline applies.
// For gRPC streaming calls, the timeout covers the entire stream lifetime; for
// the streams of Encore's API framework, it limits connecting alone.
func WithTimeout(d time.Duration) CallOption {
	return func(o *clientcall.Options) {
		o.Timeout = d
		o.TimeoutSet = true
	}
}

// ClientSettings holds configuration for a generated service client. Each
// generated client's Client type aliases or embeds ClientSettings, so the zero
// value uses sensible defaults and copying is cheap.
type ClientSettings struct {
	// BaseURL overrides the service URL resolved by Encore (for example, to
	// point at a test server). Setting BaseURL skips service discovery;
	// Request Context headers are still only sent to registered Encore service
	// origins, not to external or mock servers.
	BaseURL string
	// Timeout limits the duration of each call, in addition to ctx's deadline.
	Timeout time.Duration
	// Header specifies default HTTP headers sent on every call (overridable
	// per call with [WithHeader]).
	Header http.Header
	// Transport specifies the underlying RoundTripper, wrapped automatically
	// with [Transport] for trace and Request Context propagation. If nil, uses
	// the shared default transport (HTTP/2 for gRPC clients). Custom
	// transports for gRPC clients must support HTTP/2; see
	// sdk.encore.dev/v2/clients/grpcclient.
	Transport http.RoundTripper
}
