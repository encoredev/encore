package errs

import (
	"bytes"
	"encoding/gob"
	"encoding/json/jsontext"
	json "encoding/json/v2"
	"errors"
	"fmt"
	"log"
	"net/http"

	"sdk.encore.dev/v2/appruntime/exported/stack"
)

var statusToCode = map[int]ErrCode{
	200: OK,
	499: Canceled,
	500: Internal,
	400: InvalidArgument,
	401: Unauthenticated,
	403: PermissionDenied,
	404: NotFound,
	409: AlreadyExists,
	429: ResourceExhausted,
	501: Unimplemented,
	503: Unavailable,
	504: DeadlineExceeded,
}

func HTTPStatusToCode(status int) ErrCode {
	if c, ok := statusToCode[status]; ok {
		return c
	}
	return Unknown
}

func Stack(err error) stack.Stack {
	if e, ok := err.(*Error); ok {
		return e.stack
	}
	return stack.Stack{}
}

// PublicMessage returns err's message as its client is told it: an *Error's,
// without the text of any other error it wraps. For Encore's internal use.
func PublicMessage(err error) string {
	if e, ok := Convert(err).(*Error); ok && e != nil {
		return e.publicMessage()
	}
	return ""
}

func DropStackFrame(err error) error {
	if e, ok := err.(*Error); ok && len(e.stack.Frames) > 0 {
		e.stack.Frames = e.stack.Frames[1:]
	}
	return err
}

// Stack sets the stack trace of the error being built.
func (b *Builder) Stack(s stack.Stack) *Builder {
	b.stack = s
	b.stackSet = true
	return b
}

// RoundTrip copies an error, returning an equivalent error suitable for
// replicating across RPC boundaries.
func RoundTrip(err error) error {
	if err == nil {
		return nil
	} else if e, ok := err.(*Error); ok {
		e2 := &Error{
			Code:    e.Code,
			Message: e.Message,
			stack:   stack.Build(3), // skip caller of RoundTrip as well
		}

		// Register the stack type, even though we don't use it here as
		// we pass "panic_stack" via the meta data and gob will error
		// if the type hasn't been registered.
		gob.Register(e2.stack)

		if e.underlying != nil {
			e2.underlying = errors.New(func() (rtn string) {
				defer func() {
					if r := recover(); r != nil {
						rtn = fmt.Sprintf("panic in calling underlying.Error(): %+v", r)
					}
				}()
				return e.underlying.Error()
			}())
		}

		// Copy details
		if e.Details != nil {
			var buf bytes.Buffer
			gob.Register(e.Details)
			enc := gob.NewEncoder(&buf)
			if err := enc.Encode(struct{ Details ErrDetails }{Details: e.Details}); err != nil {
				log.Printf("failed to encode error details: %v", err)
			} else {
				dec := gob.NewDecoder(&buf)
				var dst struct{ Details ErrDetails }
				if err := dec.Decode(&dst); err != nil {
					log.Printf("failed to decode error details: %v", err)
				} else {
					e2.Details = dst.Details
				}
			}
		}

		// Copy meta
		if e.Meta != nil {
			var buf bytes.Buffer
			enc := gob.NewEncoder(&buf)
			if err := enc.Encode(e.Meta); err != nil {
				log.Printf("failed to encode error metadata: %v", err)
			} else {
				dec := gob.NewDecoder(&buf)
				if err := dec.Decode(&e2.Meta); err != nil {
					log.Printf("failed to decode error metadata: %v", err)
				}
			}
		}

		return e2
	} else {
		return &Error{
			Code:    Unknown,
			Message: err.Error(),
			stack:   stack.Build(3), // skip caller of RoundTrip as well
		}
	}
}

// HTTPStatus returns the HTTP status code for err based on its error code
// (see [ErrCode.HTTPStatus]), or 200 if err is nil.
func HTTPStatus(err error) int {
	return Code(err).HTTPStatus()
}

// HTTPErrorWithCode writes structured error information to w as JSON.
// If code is non-zero, it is used as the HTTP status code; otherwise the
// status code is computed with [HTTPStatus].
//
// The message sent is made of the messages of the *Error values in err's
// chain only. An error with no *Error in it and no known code (see [Code]) is
// sent as code internal with no message.
//
// If err is nil, it writes:
//
//	{"code": "ok", "message": "", "details": null}
func HTTPErrorWithCode(w http.ResponseWriter, err error, code int) {
	if code == 0 {
		code = HTTPStatus(err)
	}

	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("X-Content-Type-Options", "nosniff")

	if err == nil {
		w.WriteHeader(code)
		_, _ = w.Write([]byte(`{
  "code": "ok",
  "message": "",
  "details": null
}
`))
		return
	}

	var e *Error
	if errors.As(err, &e) || Code(err) != Unknown {
		e = Convert(err).(*Error)
	} else {
		// Nothing in it is meant for the client, not even a code.
		e = &Error{Code: Internal}
	}
	data, err2 := json.Marshal(e, jsontext.WithIndent("  "))
	if err2 != nil {
		// Must be the details; drop them
		e2 := &Error{Code: e.Code, Message: e.publicMessage()}
		data, _ = json.Marshal(e2, jsontext.WithIndent("  "))
	}
	w.WriteHeader(code)
	// nosemgrep
	_, _ = w.Write(data)
}
