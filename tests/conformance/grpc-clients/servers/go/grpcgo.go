package main

import (
	"context"
	"crypto/tls"
	"errors"
	"io"
	"slices"

	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials"
	"google.golang.org/grpc/encoding"
	_ "google.golang.org/grpc/encoding/gzip" // Registers gzip, to answer with.
	"google.golang.org/grpc/mem"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/types/known/emptypb"

	v1 "encore.dev/tests/conformance/grpcclients/servers/gen/conformance/v1"
)

// newGRPCServer is the service served by grpc-go, over TLS if tlsConfig is
// set, else h2c.
func newGRPCServer(tlsConfig *tls.Config) *grpc.Server {
	opts := []grpc.ServerOption{
		grpc.ForceServerCodecV2(grpcCodec{encoding.GetCodecV2("proto")}),
		grpc.UnaryInterceptor(func(ctx context.Context, req any, _ *grpc.UnaryServerInfo, handler grpc.UnaryHandler) (any, error) {
			gzipIfAccepted(ctx)
			return handler(ctx, req)
		}),
		grpc.StreamInterceptor(func(srv any, ss grpc.ServerStream, _ *grpc.StreamServerInfo, handler grpc.StreamHandler) error {
			gzipIfAccepted(ss.Context())
			return handler(srv, ss)
		}),
	}
	if tlsConfig != nil {
		opts = append(opts, grpc.Creds(credentials.NewTLS(tlsConfig)))
	}
	s := grpc.NewServer(opts...)

	// The generated service, but for Echo and Newer, which answer bytes.
	desc := v1.Conformance_ServiceDesc
	desc.Methods = slices.Clone(desc.Methods)
	for i, m := range desc.Methods {
		switch m.MethodName {
		case "Echo":
			desc.Methods[i].Handler = rawGRPCHandler(v1.Conformance_Echo_FullMethodName, func(req []byte) []byte { return req })
		case "Newer":
			desc.Methods[i].Handler = rawGRPCHandler(v1.Conformance_Newer_FullMethodName, func([]byte) []byte { return newer })
		}
	}
	s.RegisterService(&desc, grpcService{})
	return s
}

// gzipIfAccepted has the call's answer compressed with gzip if the call
// says it accepts gzip. grpc-go does so by itself only when the request was.
func gzipIfAccepted(ctx context.Context) {
	if accepted, err := grpc.ClientSupportedCompressors(ctx); err == nil && slices.Contains(accepted, "gzip") {
		_ = grpc.SetSendCompressor(ctx, "gzip")
	}
}

// grpcCodec is grpc-go's proto codec, which passes a rawFrame through.
type grpcCodec struct{ proto encoding.CodecV2 }

func (c grpcCodec) Marshal(v any) (mem.BufferSlice, error) {
	if f, ok := v.(*rawFrame); ok {
		return mem.BufferSlice{mem.SliceBuffer(f.b)}, nil
	}
	return c.proto.Marshal(v)
}

func (c grpcCodec) Unmarshal(data mem.BufferSlice, v any) error {
	if f, ok := v.(*rawFrame); ok {
		f.b = data.Materialize()
		return nil
	}
	return c.proto.Unmarshal(data, v)
}

func (grpcCodec) Name() string { return "proto" }

// rawGRPCHandler is a unary method answering the bytes answer gives for
// the request's.
func rawGRPCHandler(method string, answer func([]byte) []byte) grpc.MethodHandler {
	return func(srv any, ctx context.Context, dec func(any) error, interceptor grpc.UnaryServerInterceptor) (any, error) {
		in := new(rawFrame)
		if err := dec(in); err != nil {
			return nil, err
		}
		handler := func(_ context.Context, req any) (any, error) {
			return &rawFrame{answer(req.(*rawFrame).b)}, nil
		}
		if interceptor == nil {
			return handler(ctx, in)
		}
		return interceptor(ctx, in, &grpc.UnaryServerInfo{Server: srv, FullMethod: method}, handler)
	}
}

// grpcService is the rest of the service, for grpc-go.
type grpcService struct {
	v1.UnimplementedConformanceServer
}

// grpcHeaders reads incoming metadata as headers.
type grpcHeaders metadata.MD

func (h grpcHeaders) Get(name string) string {
	if v := metadata.MD(h).Get(name); len(v) > 0 {
		return v[0]
	}
	return ""
}

func (grpcService) Inspect(ctx context.Context, _ *emptypb.Empty) (*v1.Seen, error) {
	md, _ := metadata.FromIncomingContext(ctx)
	return inspect(grpcHeaders(md)), nil
}

func (grpcService) Fail(_ context.Context, req *v1.FailRequest) (*emptypb.Empty, error) {
	if req.Code == 0 {
		return &emptypb.Empty{}, nil
	}
	st := status.New(codes.Code(req.Code), req.Message)
	if req.Reason != "" {
		var err error
		if st, err = st.WithDetails(&v1.Detail{Reason: req.Reason}); err != nil {
			return nil, err
		}
	}
	return nil, st.Err()
}

func (grpcService) Stall(ctx context.Context, req *v1.StallRequest) (*emptypb.Empty, error) {
	if err := stall(ctx, req.StallMs); err != nil {
		return nil, status.FromContextError(err).Err()
	}
	return &emptypb.Empty{}, nil
}

func (grpcService) Count(req *v1.CountRequest, stream grpc.ServerStreamingServer[v1.Item]) error {
	if err := count(stream.Context(), req, stream.Send); err != nil {
		return status.FromContextError(err).Err()
	}
	if req.FailCode != 0 {
		return status.Error(codes.Code(req.FailCode), "count failed")
	}
	return nil
}

func (grpcService) Sum(stream grpc.ClientStreamingServer[v1.Item, v1.Item]) error {
	var sum int64
	for {
		item, err := stream.Recv()
		if errors.Is(err, io.EOF) {
			return stream.SendAndClose(&v1.Item{N: sum})
		} else if err != nil {
			return err
		}
		sum += item.N
	}
}

func (grpcService) Chat(stream grpc.BidiStreamingServer[v1.Item, v1.Item]) error {
	for {
		item, err := stream.Recv()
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
