package grpcclient

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/types/known/wrapperspb"

	"sdk.encore.dev/v2/appruntime/clientrt"
	"sdk.encore.dev/v2/clients"
)

func newTestH2CServer(t *testing.T, handler http.Handler) *httptest.Server {
	t.Helper()
	srv := httptest.NewUnstartedServer(handler)
	srv.Config.Protocols = new(http.Protocols)
	srv.Config.Protocols.SetUnencryptedHTTP2(true)
	srv.Start()
	t.Cleanup(srv.Close)
	return srv
}

func TestWithResponseInfoGRPC(t *testing.T) {
	mux := http.NewServeMux()
	mux.Handle("/test.Svc/Unary", connect.NewUnaryHandler(
		"/test.Svc/Unary",
		func(_ context.Context, req *connect.Request[wrapperspb.StringValue]) (*connect.Response[wrapperspb.StringValue], error) {
			if req.Msg.GetValue() == "fail" {
				err := connect.NewError(connect.CodePermissionDenied, errors.New("nope"))
				err.Meta().Set("X-Err-Reason", "forbidden")
				return nil, err
			}
			resp := connect.NewResponse(wrapperspb.String("hello:" + req.Msg.GetValue()))
			resp.Header().Set("X-Resp-Hdr", "hdr-1")
			resp.Trailer().Set("X-Resp-Trl", "trl-1")
			return resp, nil
		},
	))
	mux.Handle("/test.Svc/ServerStream", connect.NewServerStreamHandler(
		"/test.Svc/ServerStream",
		func(_ context.Context, req *connect.Request[wrapperspb.StringValue], stream *connect.ServerStream[wrapperspb.StringValue]) error {
			stream.ResponseHeader().Set("X-Stream-Hdr", "shdr")
			stream.ResponseTrailer().Set("X-Stream-Trl", "strl")
			return stream.Send(wrapperspb.String("s:" + req.Msg.GetValue()))
		},
	))
	mux.Handle("/test.Svc/ClientStream", connect.NewClientStreamHandler(
		"/test.Svc/ClientStream",
		func(_ context.Context, stream *connect.ClientStream[wrapperspb.StringValue]) (*connect.Response[wrapperspb.StringValue], error) {
			var last string
			for stream.Receive() {
				last = stream.Msg().GetValue()
			}
			resp := connect.NewResponse(wrapperspb.String("c:" + last))
			resp.Header().Set("X-Cs-Hdr", "chdr")
			resp.Trailer().Set("X-Cs-Trl", "ctrl")
			return resp, nil
		},
	))
	mux.Handle("/test.Svc/Bidi", connect.NewBidiStreamHandler(
		"/test.Svc/Bidi",
		func(_ context.Context, stream *connect.BidiStream[wrapperspb.StringValue, wrapperspb.StringValue]) error {
			stream.ResponseHeader().Set("X-Bidi-Hdr", "bhdr")
			stream.ResponseTrailer().Set("X-Bidi-Trl", "btrl")
			msg, err := stream.Receive()
			if err != nil {
				return err
			}
			return stream.Send(wrapperspb.String("b:" + msg.GetValue()))
		},
	))

	srv := newTestH2CServer(t, mux)
	svc := clientrt.Service("test")
	settings := &clients.ClientSettings{BaseURL: srv.URL}
	ctx := context.Background()

	// Unary success
	var info clients.ResponseInfo
	out, err := Unary[wrapperspb.StringValue, wrapperspb.StringValue](
		ctx,
		Call{Service: svc, Settings: settings, Procedure: "/test.Svc/Unary"},
		wrapperspb.String("world"),
		[]clients.CallOption{clients.WithResponseInfo(&info)},
	)
	if err != nil || out.GetValue() != "hello:world" {
		t.Fatalf("Unary = %v, %v", out, err)
	}
	if info.Status != http.StatusOK || info.Header.Get("X-Resp-Hdr") != "hdr-1" || info.Trailer.Get("X-Resp-Trl") != "trl-1" {
		t.Errorf("Unary info = %+v", info)
	}

	// Unary wire error
	_, err = Unary[wrapperspb.StringValue, wrapperspb.StringValue](
		ctx,
		Call{Service: svc, Settings: settings, Procedure: "/test.Svc/Unary"},
		wrapperspb.String("fail"),
		[]clients.CallOption{clients.WithResponseInfo(&info)},
	)
	if clients.Code(err) != clients.PermissionDenied {
		t.Fatalf("Unary error = %v", err)
	}
	if info.Status != http.StatusOK || info.Trailer.Get("X-Err-Reason") != "forbidden" {
		t.Errorf("Unary error info = %+v", info)
	}

	// Server streaming
	ss, err := ServerStreaming[wrapperspb.StringValue, wrapperspb.StringValue](
		ctx,
		Call{Service: svc, Settings: settings, Procedure: "/test.Svc/ServerStream"},
		wrapperspb.String("one"),
		[]clients.CallOption{clients.WithResponseInfo(&info)},
	)
	if err != nil {
		t.Fatalf("ServerStreaming = %v", err)
	}
	if info.Status != http.StatusOK || info.Header.Get("X-Stream-Hdr") != "shdr" {
		t.Errorf("ServerStreaming initial header info = %+v", info)
	}
	for ss.Receive() {
	}
	if err := ss.Err(); err != nil {
		t.Fatalf("ServerStreaming Err = %v", err)
	}
	if info.Trailer.Get("X-Stream-Trl") != "strl" {
		t.Errorf("ServerStreaming trailer info = %+v", info)
	}

	// Client streaming
	cs, err := ClientStreaming[wrapperspb.StringValue, wrapperspb.StringValue](
		ctx,
		Call{Service: svc, Settings: settings, Procedure: "/test.Svc/ClientStream"},
		[]clients.CallOption{clients.WithResponseInfo(&info)},
	)
	if err != nil {
		t.Fatalf("ClientStreaming = %v", err)
	}
	if err := cs.Send(wrapperspb.String("x")); err != nil {
		t.Fatalf("ClientStreaming Send = %v", err)
	}
	res, err := cs.CloseAndReceive()
	if err != nil || res.GetValue() != "c:x" {
		t.Fatalf("ClientStreaming CloseAndReceive = %v, %v", res, err)
	}
	if info.Status != http.StatusOK || info.Header.Get("X-Cs-Hdr") != "chdr" || info.Trailer.Get("X-Cs-Trl") != "ctrl" {
		t.Errorf("ClientStreaming info = %+v", info)
	}

	// Bidi streaming
	bs, err := BidiStreaming[wrapperspb.StringValue, wrapperspb.StringValue](
		ctx,
		Call{Service: svc, Settings: settings, Procedure: "/test.Svc/Bidi"},
		[]clients.CallOption{clients.WithResponseInfo(&info)},
	)
	if err != nil {
		t.Fatalf("BidiStreaming = %v", err)
	}
	if err := bs.Send(wrapperspb.String("hi")); err != nil {
		t.Fatalf("BidiStreaming Send = %v", err)
	}
	_ = bs.CloseRequest()
	msg, err := bs.Receive()
	if err != nil || msg.GetValue() != "b:hi" {
		t.Fatalf("BidiStreaming Receive 1 = %v, %v", msg, err)
	}
	if info.Status != http.StatusOK || info.Header.Get("X-Bidi-Hdr") != "bhdr" {
		t.Errorf("BidiStreaming header info = %+v", info)
	}
	_, err = bs.Receive()
	if !errors.Is(err, io.EOF) {
		t.Fatalf("BidiStreaming Receive EOF = %v", err)
	}
	if info.Trailer.Get("X-Bidi-Trl") != "btrl" {
		t.Errorf("BidiStreaming trailer info = %+v", info)
	}
}
