package grpcclient

import (
	"context"
	"errors"
	"strings"
	"sync"

	"connectrpc.com/connect"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/internal/clientspan"
)

// rpcSpan starts at the outgoing request and ends with the logical RPC, not
// with HTTP response headers. Cancellation can race with stream completion.
type rpcSpan struct {
	procedure string
	mu        sync.Mutex
	span      trace.Span
	stop      func() bool
	done      bool
}

func (s *rpcSpan) start(ctx context.Context) context.Context {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.done || s.span != nil {
		return ctx
	}
	service, method, ok := strings.Cut(strings.TrimPrefix(s.procedure, "/"), "/")
	name := "grpc"
	if ok && strings.HasPrefix(s.procedure, "/") && rpcIdentifier(service, true) && rpcIdentifier(method, false) {
		name = service + "/" + method
	}
	ctx, s.span = clientspan.Start(ctx, name)
	if s.span != nil {
		s.stop = context.AfterFunc(ctx, func() { s.finish(ctx.Err()) })
	}
	return ctx
}

// rpcIdentifier accepts bounded protobuf identifiers, optionally qualified.
func rpcIdentifier(s string, qualified bool) bool {
	if len(s) == 0 || len(s) > 128 {
		return false
	}
	first := true
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case c == '.' && qualified && !first:
			first = true
			continue
		case 'a' <= c && c <= 'z', 'A' <= c && c <= 'Z', c == '_', !first && '0' <= c && c <= '9':
			first = false
		default:
			return false
		}
	}
	return !first
}

func (s *rpcSpan) finish(err error) {
	s.mu.Lock()
	if s.done {
		s.mu.Unlock()
		return
	}
	s.done = true
	span, stop := s.span, s.stop
	s.mu.Unlock()
	if span == nil {
		return
	}
	stop()
	const grpcStatusCode = attribute.Key("encore.grpc.status_code")
	if err == nil {
		span.SetAttributes(grpcStatusCode.Int(0))
	} else {
		span.SetStatus(codes.Error, "")
		var wire *connect.Error
		if errors.As(err, &wire) && connect.IsWireError(wire) && wire.Code() >= connect.CodeCanceled && wire.Code() <= connect.CodeUnauthenticated {
			span.SetAttributes(grpcStatusCode.Int(int(wire.Code())))
		}
	}
	span.End()
}
