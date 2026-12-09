// Package errs provides structured errors for Encore's API framework. When an
// endpoint returns an *Error, the server responds with the HTTP status for its
// error code and serializes the error as JSON:
//
//	return nil, &errs.Error{Code: errs.NotFound, Message: "no such user"}
//
// [Code] and [Convert] also map well-known non-*Error errors to Encore error
// codes: context errors (DeadlineExceeded, Canceled), sql.ErrNoRows
// (NotFound), and database errors identified by SQLSTATE (such as
// AlreadyExists for unique constraint violations, including *postgres.Error
// from the Infra SDK).
//
// See https://encore.dev/docs/develop/errors for more information about how
// errors work in Encore applications.
package errs

import (
	"errors"
	"fmt"
	"net/http"
	"strings"

	"encoding/json/jsontext"
	json "encoding/json/v2"

	"sdk.encore.dev/v2/appruntime/exported/stack"
)

// Error is a structured error carrying an error code, a message, optional
// structured details, and arbitrary key-value metadata.
//
// Details is returned to external clients. Meta is only exposed to internal
// service-to-service calls within Encore.
//
// Internally, Error captures an underlying error (for printing and use with
// errors.Is/errors.As) along with stack trace information. To preserve
// accurate stack traces, convert non-*Error values into *Error as close to
// the root cause as possible using [Wrap] or [WrapCode].
type Error struct {
	// Code is the error code to return.
	Code ErrCode `json:"code"`
	// Message is a human-readable description of the error.
	Message string `json:"message"`
	// Details holds optional user-defined details returned to external clients.
	Details ErrDetails `json:"details"`
	// Meta holds arbitrary key-value pairs for internal use within the Encore
	// application. It is not exposed to external clients.
	Meta Metadata `json:"-"`

	// underlying is the wrapped error for errors.Is and errors.As.
	// It is not propagated across RPC boundaries.
	underlying error

	stack stack.Stack
}

// Metadata holds structured key-value pairs attached to an error. Metadata is
// propagated between internal services but is not exposed to external clients.
type Metadata map[string]interface{}

// Wrap wraps err with a message and optional metadata key-value pairs.
// If err is nil, Wrap returns nil.
//
// If err is or wraps an *Error, its code, details, and stack trace are
// preserved. Otherwise, the code is inferred using [Code] (for example, from
// a database error's SQLSTATE).
func Wrap(err error, msg string, metaPairs ...interface{}) error {
	if err == nil {
		return nil
	}

	code, _ := knownCode(err)
	e := &Error{Code: code, Message: msg, underlying: err}
	var ee *Error
	if errors.As(err, &ee) {
		e.Details = ee.Details
		e.Code = ee.Code
		e.Meta = mergeMeta(ee.Meta, metaPairs)
		e.stack = ee.stack
	} else {
		e.Meta = mergeMeta(nil, metaPairs)
		e.stack = stack.Build(2)
	}
	return e
}

// WrapCode is like [Wrap], but sets the error code explicitly.
// If err is nil or code is OK, WrapCode returns nil.
func WrapCode(err error, code ErrCode, msg string, metaPairs ...interface{}) error {
	if err == nil || code == OK {
		return nil
	}

	e := &Error{Code: code, Message: msg, underlying: err}
	var ee *Error
	if errors.As(err, &ee) {
		e.Details = ee.Details
		e.Meta = mergeMeta(ee.Meta, metaPairs)
		e.stack = ee.stack
	} else {
		e.Meta = mergeMeta(nil, metaPairs)
		e.stack = stack.Build(2)
	}
	return e
}

// Convert converts err to an *Error. If err is already an *Error, Convert
// returns it unchanged. If err is nil, Convert returns nil. If err wraps an
// *Error, the result takes its code, details, and metadata, and the message
// sent to clients is the wrapped *Error's; err's own text is kept for
// Error() and logging but not sent. For any other error, the error code is
// inferred using [Code] and clients get no message.
func Convert(err error) error {
	if err == nil {
		return nil
	}

	if e, ok := err.(*Error); ok {
		return e
	}

	var e *Error
	if errors.As(err, &e) {
		// Message stays empty: err's text is internal, and the client-facing
		// message is taken from the *Error values found under err.
		return &Error{
			Code:       e.Code,
			Details:    e.Details,
			Meta:       e.Meta,
			underlying: err,
			stack:      e.stack,
		}
	}

	code, _ := knownCode(err)
	return &Error{
		Code:       code,
		underlying: err,
		stack:      stack.Build(2),
	}
}

// Code returns the error code for err.
// If err is nil, it returns OK. If err is not an *Error, it maps well-known
// errors (such as context errors, sql.ErrNoRows, and database SQLSTATE errors;
// see the package documentation) and returns Unknown otherwise.
func Code(err error) ErrCode {
	if err == nil {
		return OK
	}

	var e *Error
	if errors.As(err, &e) {
		return e.Code
	}
	code, _ := knownCode(err)
	return code
}

// Meta returns the metadata attached to err, or nil if err is nil or has no
// metadata.
func Meta(err error) Metadata {
	var e *Error
	if errors.As(err, &e) {
		return e.Meta
	}
	return nil
}

// Details returns the structured details attached to err, or nil if err is nil
// or has no details.
func Details(err error) ErrDetails {
	var e *Error
	if errors.As(err, &e) {
		return e.Details
	}
	return nil
}

// Error returns the error code and message.
func (e *Error) Error() string {
	if e.Code == Unknown {
		return "unknown code: " + e.ErrorMessage()
	}
	return e.Code.String() + ": " + e.ErrorMessage()
}

// ErrorMessage returns the error message, joining this error's message with
// messages from any underlying errors.
func (e *Error) ErrorMessage() string {
	if e.underlying == nil {
		return e.Message
	}

	var b strings.Builder
	b.WriteString(e.Message)

	next := e.underlying
	for next != nil {
		var msg string
		if e, ok := next.(*Error); ok {
			msg = e.Message
			next = e.underlying
		} else {
			msg = next.Error()
			next = nil
		}
		if b.Len() > 0 && msg != "" {
			b.WriteString(": ")
		}
		b.WriteString(msg)
	}
	return b.String()
}

// publicMessage returns the client-safe error message: this error's message
// joined with the messages of the *Error values it wraps, omitting non-*Error
// text that could leak internal details (such as database diagnostics,
// queries, or secrets), including text wrapped around an inner *Error.
// ErrorMessage includes all messages for logging.
func (e *Error) publicMessage() string {
	var b strings.Builder
	for next := e; next != nil; {
		if next.Message != "" {
			if b.Len() > 0 {
				b.WriteString(": ")
			}
			b.WriteString(next.Message)
		}
		var inner *Error
		if !errors.As(next.underlying, &inner) {
			break
		}
		next = inner
	}
	return b.String()
}

// Unwrap returns the underlying error, if any.
func (e *Error) Unwrap() error {
	return e.underlying
}

// HTTPError writes structured error information to w as JSON.
// The HTTP status code is computed with [HTTPStatus].
//
// If err is nil, it writes:
//
//	{"code": "ok", "message": "", "details": null}
func HTTPError(w http.ResponseWriter, err error) {
	HTTPErrorWithCode(w, err, 0)
}

func mergeMeta(md Metadata, pairs []interface{}) Metadata {
	n := len(pairs)
	if n%2 != 0 {
		panic(fmt.Sprintf("got uneven number (%d) of metadata key-values", n))
	}
	if md == nil && n > 0 {
		md = make(Metadata, n/2)
	}
	for i := 0; i < n; i += 2 {
		key, ok := pairs[i].(string)
		if !ok {
			panic(fmt.Sprintf("metadata key-value pair #%d key is not a string (is %T)", i/2, pairs[i]))
		}
		md[key] = pairs[i+1]
	}
	return md
}

// MarshalJSONTo encodes the external JSON representation of e: its code name,
// client-safe message (from e and any wrapped *Error values, excluding
// non-*Error text), and user-defined details. Meta is omitted because it is
// intended only for internal service-to-service calls.
func (e *Error) MarshalJSONTo(enc *jsontext.Encoder) error {
	if err := enc.WriteToken(jsontext.BeginObject); err != nil {
		return err
	}
	if err := enc.WriteToken(jsontext.String("code")); err != nil {
		return err
	}
	if err := enc.WriteToken(jsontext.String(e.Code.String())); err != nil {
		return err
	}
	if err := enc.WriteToken(jsontext.String("message")); err != nil {
		return err
	}
	if err := enc.WriteToken(jsontext.String(e.publicMessage())); err != nil {
		return err
	}
	if err := enc.WriteToken(jsontext.String("details")); err != nil {
		return err
	}
	if err := json.MarshalEncode(enc, e.Details); err != nil {
		return err
	}
	return enc.WriteToken(jsontext.EndObject)
}
