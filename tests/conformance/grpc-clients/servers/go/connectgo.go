package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/types/known/emptypb"

	v1 "encore.dev/tests/conformance/grpcclients/servers/gen/conformance/v1"
	"encore.dev/tests/conformance/grpcclients/servers/gen/conformance/v1/conformancev1connect"
)

// newConnectHandler is the service served by connect-go. connect-go
// compresses answers with gzip by itself when a call accepts it.
func newConnectHandler() http.Handler {
	mux := http.NewServeMux()
	mux.Handle(conformancev1connect.NewConformanceHandler(connectService{}))
	// Echo and Newer answer bytes; an exact path takes precedence over
	// the service's prefix.
	raw := func(procedure string, answer func([]byte) []byte) {
		mux.Handle(procedure, connect.NewUnaryHandler(procedure,
			func(_ context.Context, req *connect.Request[rawFrame]) (*connect.Response[rawFrame], error) {
				return connect.NewResponse(&rawFrame{answer(req.Msg.b)}), nil
			},
			connect.WithCodec(connectCodec{}),
		))
	}
	raw(conformancev1connect.ConformanceEchoProcedure, func(req []byte) []byte { return req })
	raw(conformancev1connect.ConformanceNewerProcedure, func([]byte) []byte { return newer })
	return mux
}

// connectCodec is a proto codec of rawFrames only.
type connectCodec struct{}

func (connectCodec) Name() string { return "proto" }

func (connectCodec) Marshal(v any) ([]byte, error) {
	f, ok := v.(*rawFrame)
	if !ok {
		return nil, fmt.Errorf("cannot marshal %T", v)
	}
	return f.b, nil
}

func (connectCodec) Unmarshal(b []byte, v any) error {
	f, ok := v.(*rawFrame)
	if !ok {
		return fmt.Errorf("cannot unmarshal into %T", v)
	}
	// connect-go reuses the buffer it reads into.
	f.b = bytes.Clone(b)
	return nil
}

// connectService is the rest of the service, for connect-go.
type connectService struct {
	conformancev1connect.UnimplementedConformanceHandler
}

func (connectService) Inspect(_ context.Context, req *connect.Request[emptypb.Empty]) (*connect.Response[v1.Seen], error) {
	return connect.NewResponse(inspect(req.Header())), nil
}

func (connectService) Fail(_ context.Context, req *connect.Request[v1.FailRequest]) (*connect.Response[emptypb.Empty], error) {
	if req.Msg.Code == 0 {
		return connect.NewResponse(&emptypb.Empty{}), nil
	}
	err := connect.NewError(connect.Code(req.Msg.Code), errors.New(req.Msg.Message))
	if req.Msg.Reason != "" {
		detail, derr := connect.NewErrorDetail(&v1.Detail{Reason: req.Msg.Reason})
		if derr != nil {
			return nil, derr
		}
		err.AddDetail(detail)
	}
	return nil, err
}

func (connectService) Stall(ctx context.Context, req *connect.Request[v1.StallRequest]) (*connect.Response[emptypb.Empty], error) {
	if err := stall(ctx, req.Msg.StallMs); err != nil {
		return nil, err
	}
	return connect.NewResponse(&emptypb.Empty{}), nil
}

func (connectService) Count(ctx context.Context, req *connect.Request[v1.CountRequest], stream *connect.ServerStream[v1.Item]) error {
	if err := count(ctx, req.Msg, stream.Send); err != nil {
		return err
	}
	if req.Msg.FailCode != 0 {
		return connect.NewError(connect.Code(req.Msg.FailCode), errors.New("count failed"))
	}
	return nil
}

func (connectService) Sum(_ context.Context, stream *connect.ClientStream[v1.Item]) (*connect.Response[v1.Item], error) {
	var sum int64
	for stream.Receive() {
		sum += stream.Msg().N
	}
	if err := stream.Err(); err != nil {
		return nil, err
	}
	return connect.NewResponse(&v1.Item{N: sum}), nil
}

func (connectService) Chat(_ context.Context, stream *connect.BidiStream[v1.Item, v1.Item]) error {
	for {
		item, err := stream.Receive()
		if errors.Is(err, io.EOF) {
			return nil
		} else if err != nil {
			return err
		}
		if err := stream.Send(&v1.Item{N: item.N * 2}); err != nil {
			return err
		}
	}
}
