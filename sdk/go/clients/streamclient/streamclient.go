// Package streamclient provides the streams of Encore's generated service
// clients: what a client has of a stream endpoint of the API Framework
// (framework.encore.dev/v2/api).
//
// A stream's messages are JSON values sent over a WebSocket. Which type a
// generated function returns follows from the endpoint: a [Stream] for one
// that both takes and sends messages (api.StreamInOut), a [Receiver] for one
// that sends them (api.StreamOut), and for one that takes them (api.StreamIn)
// a [Sender], or a [Caller] if it answers with a response.
//
// A stream lasts until either side closes it or the context it was connected
// with ends. Close a stream that is done with before the service is, or cancel
// its context: it holds a connection until then. A call's timeout
// (clients.WithTimeout, ClientSettings.Timeout) limits connecting alone.
//
// Failures are a [*clients.CallError]: an answer that refuses the handshake,
// with its status; the error the endpoint failed with, which closed the
// stream; or Unavailable if the connection was lost or the service shut down.
//
// This package is separate from sdk.encore.dev/v2/clients so services without
// streams do not pull in a WebSocket implementation. Except for the stream
// types, its symbols are intended for Encore's generated client code and may
// change alongside the code generator.
package streamclient

import (
	"context"
	"encoding/json/v2"
	"errors"
	"io"
	"iter"
	"strings"
	"sync"

	"github.com/coder/websocket"

	"sdk.encore.dev/v2/appruntime/clientrt"
	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/internal/clientcall"
)

// Stream is a stream of messages both to and from a service.
type Stream[Out, In any] struct{ c *conn }

// Send sends the service a message. It returns a [*clients.CallError] if the
// stream is closed, saying why where the service said. It may be called
// concurrently with Recv.
func (s *Stream[Out, In]) Send(msg Out) error { return s.c.send(msg) }

// Recv returns the next message the service sends, waiting for it, and
// [io.EOF] once the service closes the stream without an error, or this side
// does.
func (s *Stream[Out, In]) Recv() (In, error) { return recv[In](s.c) }

// All iterates over the messages the service sends, until the stream is
// closed. If it fails, the last iteration yields its error.
func (s *Stream[Out, In]) All() iter.Seq2[In, error] { return all[In](s.c) }

// Close closes the stream.
func (s *Stream[Out, In]) Close() error { return s.c.close() }

// messageSource is the underlying transport for a [Receiver].
type messageSource interface {
	next() ([]byte, error)
	close() error
}

// Receiver is a stream of messages from a service.
type Receiver[In any] struct{ c messageSource }

// Recv returns the next message the service sends, as [Stream.Recv] does.
func (r *Receiver[In]) Recv() (In, error) { return recv[In](r.c) }

// All iterates over the messages the service sends, as [Stream.All] does.
func (r *Receiver[In]) All() iter.Seq2[In, error] { return all[In](r.c) }

// Close closes the stream.
func (r *Receiver[In]) Close() error { return r.c.close() }

// Sender is a stream of messages to a service.
type Sender[Out any] struct{ c *conn }

// Send sends the service a message, as [Stream.Send] does.
func (s *Sender[Out]) Send(msg Out) error { return s.c.send(msg) }

// Wait waits for the service to close the stream, and returns the error it
// closed it with, if any.
func (s *Sender[Out]) Wait() error {
	for {
		if _, err := s.c.next(); err == io.EOF {
			return nil
		} else if err != nil {
			return err
		}
	}
}

// Close closes the stream. The service receives the messages sent before, but
// cannot answer: tell it in a message that there are no more and call Wait to
// learn how the endpoint ended.
func (s *Sender[Out]) Close() error { return s.c.close() }

// Caller is a stream of messages to a service that answers with a response.
type Caller[Out, Resp any] struct {
	c    *conn
	once sync.Once
	resp Resp
	err  error
}

// Send sends the service a message, as [Stream.Send] does.
func (c *Caller[Out, Resp]) Send(msg Out) error { return c.c.send(msg) }

// Response waits for the response, which the service sends when it has taken
// the messages it wants, and the stream then ends. WebSockets cannot be closed
// one way: tell the service in a message that there are no more.
func (c *Caller[Out, Resp]) Response() (Resp, error) {
	c.once.Do(func() {
		c.resp, c.err = recv[Resp](c.c)
		if c.err == io.EOF {
			c.err = clientrt.WrapError(clients.Unavailable, "the stream was closed without a response", nil)
		}
		_ = c.c.close()
	})
	return c.resp, c.err
}

// Close closes the stream, giving up its response.
func (c *Caller[Out, Resp]) Close() error { return c.c.close() }

// Connect connects to a stream endpoint that takes and sends messages. For the
// generated code.
func Connect[Out, In any](ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, req *clientrt.Request) (*Stream[Out, In], error) {
	c, err := dial(ctx, s, settings, opts, req)
	if err != nil {
		return nil, err
	}
	return &Stream[Out, In]{c}, nil
}

// Receive connects to a stream endpoint that sends messages. For the generated
// code.
func Receive[In any](ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, req *clientrt.Request) (*Receiver[In], error) {
	c, err := dial(ctx, s, settings, opts, req)
	if err != nil {
		return nil, err
	}
	return &Receiver[In]{c}, nil
}

// Send connects to a stream endpoint that takes messages. For the generated
// code.
func Send[Out any](ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, req *clientrt.Request) (*Sender[Out], error) {
	c, err := dial(ctx, s, settings, opts, req)
	if err != nil {
		return nil, err
	}
	return &Sender[Out]{c}, nil
}

// Call connects to a stream endpoint that takes messages and answers with a
// response. For the generated code.
func Call[Out, Resp any](ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, req *clientrt.Request) (*Caller[Out, Resp], error) {
	c, err := dial(ctx, s, settings, opts, req)
	if err != nil {
		return nil, err
	}
	return &Caller[Out, Resp]{c: c}, nil
}

// protocol is the WebSocket subprotocol of Encore's streams.
const protocol = "encore-ws"

// conn is a stream's connection.
type conn struct {
	ws *websocket.Conn
	// ctx is the caller's, whose end ends the stream.
	ctx  context.Context
	stop func() bool

	// incoming hands over the messages the service sends, one at a time.
	incoming chan []byte
	// ended is closed once nothing more is read, and err, set before it, says
	// why: io.EOF if the stream was closed without an error.
	ended chan struct{}
	err   error

	closing sync.Once
	// closed is closed once this side closes the stream.
	closed chan struct{}
}

// dial connects to req's path.
func dial(ctx context.Context, s *clientcall.Service, settings *clients.ClientSettings, opts []clients.CallOption, req *clientrt.Request) (*conn, error) {
	p, err := clientrt.Prepare(ctx, s, settings, opts)
	if err != nil {
		return nil, err
	}
	// Once connected, the stream is no longer held to the call's timeout.
	defer p.Cancel()
	u, err := clientrt.Address(p, req)
	if err != nil {
		return nil, err
	}
	ws, resp, err := websocket.Dial(p.Ctx, u, &websocket.DialOptions{
		HTTPClient:   p.Client,
		HTTPHeader:   p.Header,
		Subprotocols: []string{protocol},
	})
	if resp != nil {
		p.RecordHeader(resp.StatusCode, resp.Header)
	}
	if err != nil {
		handshakeErr := clientrt.HandshakeError(p.Ctx, u, resp, err)
		if resp != nil {
			p.RecordTrailer(resp.Trailer)
		}
		return nil, handshakeErr
	}
	// What a service sends is not the client's to limit.
	ws.SetReadLimit(-1)
	c := &conn{
		ws:       ws,
		ctx:      ctx,
		incoming: make(chan []byte),
		ended:    make(chan struct{}),
		closed:   make(chan struct{}),
	}
	c.stop = context.AfterFunc(ctx, func() { _ = ws.CloseNow() })
	go c.read()
	return c, nil
}

// read reads what the service sends until the stream is closed, which sending
// alone does not tell the reason of.
func (c *conn) read() {
	defer close(c.ended)
	defer c.stop()
	for {
		_, msg, err := c.ws.Read(context.Background())
		if err != nil {
			c.err = c.readErr(err)
			return
		}
		select {
		case c.incoming <- msg:
		case <-c.closed:
			// Nobody takes it: read on, for the service's close.
		case <-c.ctx.Done():
		}
	}
}

// readErr is the error receiving fails with when reading failed with err.
func (c *conn) readErr(err error) error {
	select {
	case <-c.closed:
		return io.EOF
	default:
	}
	if ctxErr := c.ctx.Err(); ctxErr != nil {
		return clientrt.ContextError(ctxErr)
	}
	var ce websocket.CloseError
	if !errors.As(err, &ce) {
		return clientrt.WrapError(clients.Unavailable, "the stream's connection was lost: "+err.Error(), err)
	}
	switch ce.Code {
	case websocket.StatusNormalClosure, websocket.StatusNoStatusRcvd:
		return io.EOF
	case websocket.StatusPolicyViolation, websocket.StatusInternalError:
		// The endpoint's error, as the service says it: <code>: <message>.
		if name, msg, ok := strings.Cut(ce.Reason, ": "); ok {
			if code, ok := clientrt.ParseCode(name); ok {
				return clientrt.AnswerError(code, msg, err)
			}
		}
	}
	// The service shutting down is no end of its messages.
	msg := "the service closed the stream"
	if ce.Reason != "" {
		msg += ": " + ce.Reason
	}
	return clientrt.WrapError(clients.Unavailable, msg, err)
}

func (c *conn) send(msg any) error {
	b, err := json.Marshal(msg)
	if err != nil {
		return clientrt.WrapError(clients.InvalidArgument, "encoding the message: "+err.Error(), err)
	}
	if ctxErr := c.ctx.Err(); ctxErr != nil {
		return clientrt.ContextError(ctxErr)
	}
	// Not the caller's context, whose end closes the stream itself.
	err = c.ws.Write(context.Background(), websocket.MessageText, b)
	if err == nil {
		return nil
	}
	if ctxErr := c.ctx.Err(); ctxErr != nil {
		return clientrt.ContextError(ctxErr)
	}
	// Why the service closed it, if that is known.
	select {
	case <-c.ended:
		if c.err != io.EOF {
			return c.err
		}
	default:
	}
	return clientrt.WrapError(clients.Unavailable, "the stream is closed", err)
}

func (c *conn) next() ([]byte, error) {
	// Closed, or ended, it has nothing to receive, whatever comes.
	if c.ctx.Err() != nil {
		return nil, clientrt.ContextError(c.ctx.Err())
	}
	select {
	case msg := <-c.incoming:
		return msg, nil
	case <-c.ended:
		return nil, c.err
	case <-c.closed:
		return nil, io.EOF
	case <-c.ctx.Done():
		return nil, clientrt.ContextError(c.ctx.Err())
	}
}

func (c *conn) close() error {
	c.closing.Do(func() {
		close(c.closed)
		// The service closing it first, or being gone, is no failure to.
		_ = c.ws.Close(websocket.StatusNormalClosure, "")
		c.stop()
	})
	return nil
}

func recv[In any](c messageSource) (In, error) {
	var msg In
	b, err := c.next()
	if err != nil {
		return msg, err
	}
	if err := json.Unmarshal(b, &msg); err != nil {
		return msg, clientrt.WrapError(clients.Internal, "decoding the message: "+err.Error(), err)
	}
	return msg, nil
}

func all[In any](c messageSource) iter.Seq2[In, error] {
	return func(yield func(In, error) bool) {
		for {
			msg, err := recv[In](c)
			if err == io.EOF {
				return
			}
			if !yield(msg, err) || err != nil {
				return
			}
		}
	}
}
