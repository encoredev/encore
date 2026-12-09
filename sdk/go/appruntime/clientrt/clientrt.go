// Package clientrt sends the calls of the service clients Encore generates,
// which fail with a [*clients.CallError] and take [clients.CallOption]
// values and [clients.ClientSettings]: see sdk.encore.dev/v2/clients.
//
// It is for the generated code alone: its API may change with the
// generator's.
package clientrt

import (
	"context"
	"errors"
	"strings"

	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/internal/clientcall"
)

// codes are Encore's error codes, but OK.
var codes = map[clients.ErrCode]bool{
	clients.Canceled:           true,
	clients.Unknown:            true,
	clients.InvalidArgument:    true,
	clients.DeadlineExceeded:   true,
	clients.NotFound:           true,
	clients.AlreadyExists:      true,
	clients.PermissionDenied:   true,
	clients.ResourceExhausted:  true,
	clients.FailedPrecondition: true,
	clients.Aborted:            true,
	clients.OutOfRange:         true,
	clients.Unimplemented:      true,
	clients.Internal:           true,
	clients.Unavailable:        true,
	clients.DataLoss:           true,
	clients.Unauthenticated:    true,
}

// ParseCode is the code s spells, in either case, and false when it is
// none of Encore's, or OK.
func ParseCode(s string) (clients.ErrCode, bool) {
	c := clients.ErrCode(strings.ToLower(s))
	return c, codes[c]
}

// WrapError is the error of a call that failed with cause, before or
// without an answer: with code and message, and no Status.
func WrapError(code clients.ErrCode, message string, cause error) *clients.CallError {
	return &clients.CallError{Code: code, Message: message, Err: cause}
}

// AnswerError is the service's answer with code and message, which cause
// carries, as a gRPC status it sent.
func AnswerError(code clients.ErrCode, message string, cause error) *clients.CallError {
	err := clients.NewCallError(code, message)
	err.Err = cause
	return err
}

// ContextError is the error of a call whose ctx ended with err, as
// [context.Context.Err] returns it.
func ContextError(err error) *clients.CallError {
	if errors.Is(err, context.DeadlineExceeded) {
		return WrapError(clients.DeadlineExceeded, "the call ran past its deadline", err)
	}
	return WrapError(clients.Canceled, "the call was canceled", err)
}

// Required is the error of a call whose input lacks a required field.
// Any ResponseInfo carried by opts is reset so a reused holder does not
// retain metadata from an earlier call.
func Required(op, field string, opts ...clients.CallOption) *clients.CallError {
	if applied := clientcall.Apply(opts); applied.ResetResponse != nil {
		applied.ResetResponse()
	}
	return WrapError(clients.InvalidArgument, op+": "+field+" is required", nil)
}

// Service is the named service, looked up on the first call that needs it.
func Service(name string) *clientcall.Service {
	return clientcall.NewService(name)
}

// Prepare is a call to s with settings and opts, made in ctx, as
// clientcall.Prepare makes it, failing with a *clients.CallError.
func Prepare(ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption) (*clientcall.Prepared, error) {
	var cs clientcall.Settings
	if settings != nil {
		cs = clientcall.Settings(*settings)
	}
	p, err := clientcall.Prepare(ctx, s, cs, clientcall.Apply(opts))
	if err != nil {
		if ctxErr := ctx.Err(); ctxErr != nil {
			return nil, ContextError(ctxErr)
		}
		return nil, prepareError(err)
	}
	return p, nil
}

// prepareError is the error of a call clientcall.Prepare failed with err:
// InvalidArgument for a header no request can carry, as the caller's, else
// the lookup's, Unavailable.
func prepareError(err error) *clients.CallError {
	var headerErr *clientcall.HeaderError
	if errors.As(err, &headerErr) {
		return WrapError(clients.InvalidArgument, err.Error(), err)
	}
	return WrapError(clients.Unavailable, err.Error(), err)
}
