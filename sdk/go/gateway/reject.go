package gateway

import (
	"errors"
	"fmt"
	"net/http"
)

// Rejection is an immediate response returned from an OnRequest hook instead
// of forwarding the request to a service. The gateway writes the rejection to
// the client along with its configured CORS headers.
//
// Use [Reject] for a standard Encore JSON error response
// (matching framework.encore.dev/v2/errs), or [Respond] for an arbitrary HTTP
// response such as a redirect.
type Rejection struct {
	status  int
	code    ErrCode
	hasCode bool
	message string
	header  http.Header
	body    []byte
}

// Reject returns a [Rejection] with an Encore error code, message, and the
// corresponding HTTP status code (401 for [Unauthenticated], 403 for
// [PermissionDenied], 429 for [ResourceExhausted], and so on):
//
//	return gateway.Reject(gateway.Unauthenticated, "missing token")
func Reject(code ErrCode, msg string) *Rejection {
	return &Rejection{status: code.HTTPStatus(), code: code, hasCode: true, message: msg}
}

// Respond returns a [Rejection] with a custom HTTP status code, headers, and
// body, such as a login redirect:
//
//	return gateway.Respond(http.StatusFound, http.Header{"Location": {"/login"}}, nil)
func Respond(status int, header http.Header, body []byte) *Rejection {
	return &Rejection{status: status, header: header.Clone(), body: body}
}

// WithHeader adds a header to the rejection response (for example, Retry-After
// on a 429 response) and returns r.
func (r *Rejection) WithHeader(name, value string) *Rejection {
	if r.header == nil {
		r.header = http.Header{}
	}
	r.header.Add(name, value)
	return r
}

// Error returns a human-readable summary of the rejection for error logs.
func (r *Rejection) Error() string {
	if r.hasCode {
		return fmt.Sprintf("rejected with %d %s: %s", r.status, r.code, r.message)
	}
	return fmt.Sprintf("rejected with %d", r.status)
}

// rejection extracts a *Rejection from err if present; otherwise it returns nil
// and the error is treated as a hook failure.
func rejection(err error) *Rejection {
	var rej *Rejection
	if errors.As(err, &rej) {
		return rej
	}
	return nil
}
