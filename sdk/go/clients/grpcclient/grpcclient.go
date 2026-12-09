// Package grpcclient provides transport and streaming support for Encore's
// generated gRPC service clients.
//
// Calls use the standard gRPC protocol over HTTP/2 through
// sdk.encore.dev/v2/clients, propagating trace and Request Context headers
// automatically. A sampled parent on a call to a discovered internal origin
// produces an RPC CLIENT span unless a nonempty traceparent is set explicitly.
// The span ends when the RPC completes, the stream closes, the context is
// canceled, or the transport fails without a response. It records
// `encore.grpc.status_code` when the server returns a gRPC status.
// Requests to http:// base URLs use h2c (unencrypted HTTP/2
// with prior knowledge); requests to https:// base URLs use HTTP/2 over TLS.
// Internally, calls use connect-go, which interoperates with any standard gRPC
// server (grpc-go, tonic, grpcio, Connect, etc.).
//
// This package is separate from sdk.encore.dev/v2/clients so services without
// gRPC clients do not pull in connect-go and protobuf dependencies. Failed
// calls and streams return a [*clients.CallError] whose Details field holds
// decoded gRPC error details (each a [proto.Message] from protobuf-go's global
// registry, or an [*anypb.Any] for unregistered types).
//
// # Transports
//
// By default, all gRPC clients share a single transport created by
// [NewTransport]. If ClientSettings.Transport is set, it is still wrapped by
// [clients.Transport] and must support HTTP/2 (including h2c with prior
// knowledge for http:// URLs). An otelhttp transport supplied directly owns
// client tracing; Encore does not create an RPC span.
// Start from [NewTransport] when customizing:
//
//	t := grpcclient.NewTransport()
//	t.TLSClientConfig = &tls.Config{RootCAs: pool}
//	client := &cataloggrpc.Client{Transport: t}
//
// A plain *http.Transport speaks HTTP/1.1 to http:// URLs unless its Protocols
// are configured for unencrypted HTTP/2, which gRPC servers will reject.
//
// # Messages
//
// Request and response types are standard protobuf-go messages generated into
// encore_gen/protos (one Go package per proto package, shared across clients),
// using google.golang.org/protobuf/types/known for well-known types. Encoding
// errors (such as invalid UTF-8 in proto3 strings or missing proto2 required
// fields) fail with [clients.InvalidArgument] before sending; response
// decoding errors fail with [clients.Internal].
//
// Because protobuf-go registers every .proto file globally and panics on
// duplicate registration, a binary using generated encore_gen/protos packages
// cannot also link duplicate Go bindings generated from the same .proto files.
//
// Except for [NewTransport] and the stream types, symbols in this package are
// intended for Encore's generated client code and may change alongside the
// code generator.
package grpcclient

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"sync"
	"time"

	"connectrpc.com/connect"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/anypb"

	"sdk.encore.dev/v2/appruntime/clientrt"
	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/internal/clientcall"
	"sdk.encore.dev/v2/internal/clientspan"
	"sdk.encore.dev/v2/internal/svclookup"
)

// NewTransport returns an [*http.Transport] configured for gRPC: HTTP/2 only,
// supporting both TLS (ALPN h2) for https:// URLs and unencrypted h2c with
// prior knowledge for http:// URLs, with all other settings cloned from
// [http.DefaultTransport].
func NewTransport() *http.Transport {
	t := http.DefaultTransport.(*http.Transport).Clone()
	t.Protocols = new(http.Protocols)
	t.Protocols.SetHTTP2(true)
	t.Protocols.SetUnencryptedHTTP2(true)
	return t
}

// sharedClient is the default HTTP/2 client shared by all gRPC clients without
// a custom Transport.
var sharedClient = sync.OnceValue(func() *http.Client {
	return &http.Client{Transport: svclookup.Wrap(NewTransport())}
})

// codec marshals and unmarshals protobuf messages while distinguishing request
// encoding errors from response decoding errors.
type codec struct{}

func (codec) Name() string { return "proto" }

func (codec) Marshal(v any) ([]byte, error) {
	m, ok := v.(proto.Message)
	if !ok {
		return nil, &encodeError{fmt.Errorf("%T is not a protobuf message", v)}
	}
	data, err := proto.Marshal(m)
	if err != nil {
		return nil, &encodeError{err}
	}
	return data, nil
}

func (codec) Unmarshal(data []byte, v any) error {
	m, ok := v.(proto.Message)
	if !ok {
		return &decodeError{fmt.Errorf("%T is not a protobuf message", v)}
	}
	if err := proto.Unmarshal(data, m); err != nil {
		return &decodeError{err}
	}
	return nil
}

// encodeError wraps a request protobuf marshaling failure.
type encodeError struct{ err error }

func (e *encodeError) Error() string { return "failed to encode request: " + e.err.Error() }
func (e *encodeError) Unwrap() error { return e.err }

// decodeError wraps a response protobuf unmarshaling failure.
type decodeError struct{ err error }

func (e *decodeError) Error() string { return "failed to decode response: " + e.err.Error() }
func (e *decodeError) Unwrap() error { return e.err }

// Call describes a single gRPC procedure invocation. Used by generated clients.
type Call struct {
	// Service identifies the target service.
	Service *clientcall.Service
	// Settings holds optional per-client configuration.
	Settings *clients.ClientSettings
	// Procedure is the full gRPC method path (for example, "/shop.v1.ProductService/GetProduct").
	Procedure string
}

type rpcCall struct {
	*clientcall.Prepared
	span rpcSpan
}

// metaCaptureClient wraps a connect.HTTPClient to capture HTTP status and
// initial response headers for ResponseInfo, including on non-wire proxy errors.
type metaCaptureClient struct {
	base connect.HTTPClient
	p    *clientcall.Prepared
}

func (c metaCaptureClient) Do(req *http.Request) (*http.Response, error) {
	resp, err := c.base.Do(req)
	if resp != nil {
		c.p.RecordHeader(resp.StatusCode, resp.Header)
	}
	return resp, err
}

// open prepares the connect-go client and call options for c.
func open[Req, Resp any](ctx context.Context, c Call, opts []clients.CallOption) (*connect.Client[Req, Resp], *rpcCall, error) {
	p, err := clientrt.Prepare(ctx, c.Service, c.Settings, opts)
	if err != nil {
		return nil, nil, err
	}
	if c.Settings == nil || c.Settings.Transport == nil {
		p.Client = sharedClient()
	}
	var httpClient connect.HTTPClient = p.Client
	if p.HasResponseInfo() {
		httpClient = metaCaptureClient{base: p.Client, p: p}
	}
	client := connect.NewClient[Req, Resp](httpClient, p.BaseURL+c.Procedure,
		connect.WithGRPC(), connect.WithCodec(codec{}))
	rpc := &rpcCall{Prepared: p, span: rpcSpan{procedure: c.Procedure}}
	p.Ctx = clientspan.WithRPC(p.Ctx, clientspan.RPCHooks{
		Start:         rpc.span.start,
		TransportFail: rpc.span.finish,
	})
	return client, rpc, nil
}

// Unary invokes a unary gRPC method, treating a nil req as an empty message.
// Used by generated clients.
func Unary[Req, Resp any](ctx context.Context, c Call, req *Req, opts []clients.CallOption) (*Resp, error) {
	client, p, err := open[Req, Resp](ctx, c, opts)
	if err != nil {
		return nil, err
	}
	defer p.Cancel()
	if req == nil {
		req = new(Req)
	}
	r := connect.NewRequest(req)
	setHeader(r.Header(), p.Header)
	resp, err := client.CallUnary(p.Ctx, r)
	p.span.finish(err)
	if err != nil {
		recordErrorMeta(p, err)
		return nil, callError(p.Ctx, err)
	}
	p.RecordHeader(http.StatusOK, resp.Header())
	p.RecordTrailer(resp.Trailer())
	return resp.Msg, nil
}

// ServerStreaming invokes a server-streaming gRPC method, treating a nil req
// as an empty message. Used by generated clients.
func ServerStreaming[Req, Resp any](ctx context.Context, c Call, req *Req, opts []clients.CallOption) (*ServerStream[Resp], error) {
	client, p, err := open[Req, Resp](ctx, c, opts)
	if err != nil {
		return nil, err
	}
	if req == nil {
		req = new(Req)
	}
	r := connect.NewRequest(req)
	setHeader(r.Header(), p.Header)
	stream, err := client.CallServerStream(p.Ctx, r)
	if err != nil {
		p.span.finish(err)
		recordErrorMeta(p, err)
		err = callError(p.Ctx, err)
		p.Cancel()
		return nil, err
	}
	p.RecordHeader(http.StatusOK, stream.ResponseHeader())
	return &ServerStream[Resp]{stream: stream, p: p}, nil
}

// ClientStreaming opens a client-streaming gRPC stream. Used by generated
// clients.
func ClientStreaming[Req, Resp any](ctx context.Context, c Call, opts []clients.CallOption) (*ClientStream[Req, Resp], error) {
	client, p, err := open[Req, Resp](ctx, c, opts)
	if err != nil {
		return nil, err
	}
	stream := client.CallClientStream(p.Ctx)
	setHeader(stream.RequestHeader(), p.Header)
	return &ClientStream[Req, Resp]{stream: stream, p: p}, nil
}

// BidiStreaming opens a bidirectional-streaming gRPC stream. Used by generated
// clients.
func BidiStreaming[Req, Resp any](ctx context.Context, c Call, opts []clients.CallOption) (*BidiStream[Req, Resp], error) {
	client, p, err := open[Req, Resp](ctx, c, opts)
	if err != nil {
		return nil, err
	}
	stream := client.CallBidiStream(p.Ctx)
	setHeader(stream.RequestHeader(), p.Header)
	return &BidiStream[Req, Resp]{stream: stream, p: p}, nil
}

// setHeader copies prepared headers onto an outgoing request header map.
func setHeader(header, prepared http.Header) {
	for name, values := range prepared {
		header[name] = values
	}
}

// ServerStream reads messages from a server-streaming gRPC call:
//
//	for stream.Receive() {
//		use(stream.Msg())
//	}
//	if err := stream.Err(); err != nil {
//		return err
//	}
type ServerStream[T any] struct {
	stream *connect.ServerStreamForClient[T]
	p      *rpcCall
	done   bool
	err    error
}

// Receive advances the stream to the next message (accessible via
// [ServerStream.Msg]). It returns false when the stream ends or encounters an
// error; check [ServerStream.Err] afterward.
func (s *ServerStream[T]) Receive() bool {
	if s.done {
		return false
	}
	if s.stream.Receive() {
		return true
	}
	// Capture any error before canceling the call context.
	s.done = true
	s.p.RecordTrailer(s.stream.ResponseTrailer())
	err := s.stream.Err()
	s.p.span.finish(err)
	if err != nil {
		s.err = callError(s.p.Ctx, err)
	}
	s.p.Cancel()
	return false
}

// Msg returns the message read by the most recent call to
// [ServerStream.Receive].
func (s *ServerStream[T]) Msg() *T { return s.stream.Msg() }

// Err returns the error that terminated the stream, or nil if the stream
// completed cleanly.
func (s *ServerStream[T]) Err() error {
	if s.done {
		return s.err
	}
	if err := s.stream.Err(); err != nil {
		return callError(s.p.Ctx, err)
	}
	return nil
}

// Close closes the stream early and releases its resources. Streams drained
// until [ServerStream.Receive] returns false do not need to be closed.
func (s *ServerStream[T]) Close() error {
	defer s.p.Cancel()
	defer s.p.span.finish(context.Canceled)
	s.p.RecordTrailer(s.stream.ResponseTrailer())
	if err := s.stream.Close(); err != nil {
		return callError(s.p.Ctx, err)
	}
	return nil
}

// ClientStream sends requests on a client-streaming gRPC call and receives a
// single response upon closing.
type ClientStream[Req, Resp any] struct {
	stream *connect.ClientStreamForClient[Req, Resp]
	p      *rpcCall
}

// Send writes a request message to the stream. If the server closes the stream
// early, Send returns an error matching io.EOF; call
// [ClientStream.CloseAndReceive] to retrieve the server's error.
func (s *ClientStream[Req, Resp]) Send(req *Req) error {
	if req == nil {
		req = new(Req)
	}
	if err := s.stream.Send(req); err != nil {
		if errors.Is(err, io.EOF) {
			return err
		}
		return callError(s.p.Ctx, err)
	}
	return nil
}

// CloseAndReceive closes the request stream and waits for the server's
// response.
func (s *ClientStream[Req, Resp]) CloseAndReceive() (*Resp, error) {
	defer s.p.Cancel()
	resp, err := s.stream.CloseAndReceive()
	s.p.span.finish(err)
	if err != nil {
		recordErrorMeta(s.p, err)
		return nil, callError(s.p.Ctx, err)
	}
	s.p.RecordHeader(http.StatusOK, resp.Header())
	s.p.RecordTrailer(resp.Trailer())
	return resp.Msg, nil
}

// BidiStream sends requests and receives responses independently on a
// bidirectional-streaming gRPC call. Sending and receiving may run
// concurrently in separate goroutines.
type BidiStream[Req, Resp any] struct {
	stream         *connect.BidiStreamForClient[Req, Resp]
	p              *rpcCall
	headerRecorded bool
}

// Send writes a request message to the stream. If the server stops receiving,
// Send returns an error matching io.EOF; call [BidiStream.Receive] to retrieve
// the server's error.
func (s *BidiStream[Req, Resp]) Send(req *Req) error {
	if req == nil {
		req = new(Req)
	}
	if err := s.stream.Send(req); err != nil {
		if errors.Is(err, io.EOF) {
			return err
		}
		return callError(s.p.Ctx, err)
	}
	return nil
}

// CloseRequest closes the send side of the stream.
func (s *BidiStream[Req, Resp]) CloseRequest() error {
	if err := s.stream.CloseRequest(); err != nil {
		return callError(s.p.Ctx, err)
	}
	return nil
}

// Receive reads the next response message from the stream, returning an error
// matching io.EOF when the server closes the stream cleanly.
func (s *BidiStream[Req, Resp]) Receive() (*Resp, error) {
	resp, err := s.stream.Receive()
	if !s.headerRecorded {
		if h := s.stream.ResponseHeader(); len(h) > 0 || err == nil || errors.Is(err, io.EOF) {
			s.p.RecordHeader(http.StatusOK, h)
			s.headerRecorded = true
		} else if err != nil {
			recordErrorMeta(s.p, err)
			s.headerRecorded = true
		}
	}
	if err != nil {
		s.p.RecordTrailer(s.stream.ResponseTrailer())
		if errors.Is(err, io.EOF) {
			s.p.span.finish(nil)
		} else {
			s.p.span.finish(err)
			err = callError(s.p.Ctx, err)
		}
		s.p.Cancel()
		return nil, err
	}
	return resp, nil
}

// CloseResponse closes the receive side of the stream early and releases its
// resources. Streams drained until [BidiStream.Receive] returns io.EOF do not
// need to be closed.
func (s *BidiStream[Req, Resp]) CloseResponse() error {
	defer s.p.Cancel()
	defer s.p.span.finish(context.Canceled)
	s.p.RecordTrailer(s.stream.ResponseTrailer())
	if err := s.stream.CloseResponse(); err != nil {
		return callError(s.p.Ctx, err)
	}
	return nil
}

// recordErrorMeta records trailing response metadata from a connect-go wire error.
func recordErrorMeta(p *rpcCall, err error) {
	var connectErr *connect.Error
	if errors.As(err, &connectErr) && connect.IsWireError(connectErr) {
		p.RecordTrailer(connectErr.Meta())
	}
}

// callError converts a connect-go or transport error into a *clients.CallError.
// Wire errors from the server take precedence even if ctx later expired;
// otherwise context errors, codec errors, and transport failures are mapped
// to their corresponding ErrCode.
func callError(ctx context.Context, err error) error {
	var connectErr *connect.Error
	isConnect := errors.As(err, &connectErr)
	if isConnect && connect.IsWireError(connectErr) {
		callErr := clientrt.AnswerError(clients.ErrCode(connectErr.Code().String()), connectErr.Message(), err)
		callErr.Details = details(connectErr)
		return callErr
	}
	if ctxErr := ctx.Err(); ctxErr != nil {
		callErr := clientrt.ContextError(ctxErr)
		return clientrt.WrapError(callErr.Code, callErr.Message, errors.Join(ctxErr, err))
	}
	var encodeErr *encodeError
	if errors.As(err, &encodeErr) {
		return clientrt.WrapError(clients.InvalidArgument, encodeErr.Error(), err)
	}
	var decodeErr *decodeError
	if errors.As(err, &decodeErr) {
		return clientrt.WrapError(clients.Internal, decodeErr.Error(), err)
	}
	if !isConnect {
		return clientrt.WrapError(clients.Unavailable, err.Error(), err)
	}
	// Synthesized connect-go error (e.g., HTTP error status or broken connection).
	code := clients.ErrCode(connectErr.Code().String())
	switch code {
	case clients.DeadlineExceeded:
		// Distinguish our own context deadline from a network/connection timeout.
		if deadline, ok := ctx.Deadline(); ok && !time.Now().Before(deadline) {
			callErr := clientrt.ContextError(context.DeadlineExceeded)
			return clientrt.WrapError(callErr.Code, callErr.Message, errors.Join(context.DeadlineExceeded, err))
		}
		code = clients.Unavailable
	case clients.Canceled:
		// Since ctx is still active, connect-go's Canceled indicates a reset
		// or prematurely closed connection rather than caller cancellation.
		code = clients.Unavailable
	}
	return clientrt.WrapError(code, connectErr.Message(), err)
}

// details decodes gRPC error details via protobuf-go's global registry,
// falling back to *anypb.Any for unregistered types.
func details(err *connect.Error) []any {
	var out []any
	for _, d := range err.Details() {
		v, err := d.Value()
		if err != nil {
			out = append(out, &anypb.Any{TypeUrl: "type.googleapis.com/" + d.Type(), Value: d.Bytes()})
			continue
		}
		out = append(out, v)
	}
	return out
}
