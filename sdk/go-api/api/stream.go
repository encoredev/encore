package api

import (
	"context"
	"encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"iter"
	"net/http"
	"reflect"
	"strings"
	"sync"
	"unicode/utf8"

	"github.com/coder/websocket"

	"framework.encore.dev/v2/errs"
	"framework.encore.dev/v2/internal/streamconn"
)

// StreamIn is a stream of messages from a client, taken by a stream endpoint
// as its last parameter and bound with [HandleStreamIn], [HandleStreamInReq],
// [HandleStreamInResp], or [HandleStreamInReqResp]:
//
//	func (s *Service) Upload(ctx context.Context, p *UploadParams, stream *api.StreamIn[Chunk]) (*UploadResponse, error) {
//		for chunk, err := range stream.All() {
//			if err != nil {
//				return nil, err
//			}
//			// ...
//		}
//		return &UploadResponse{}, nil
//	}
type StreamIn[In any] struct{ conn streamconn.Conn }

// Recv returns the next message the client sends, waiting for it. It returns
// [io.EOF] once the stream is closed, by the client or the service, and an
// error wrapping [ErrStreamClosed] if the connection was lost. A message that
// is not the JSON of an In is logged and skipped.
func (s *StreamIn[In]) Recv() (In, error) { return recv[In](s.conn) }

// All iterates over the messages the client sends, until the stream is
// closed. If the connection is lost, the last iteration yields its error.
func (s *StreamIn[In]) All() iter.Seq2[In, error] { return all[In](s.conn) }

// StreamOut is a stream of messages to a client, taken by a stream endpoint
// as its last parameter and bound with [HandleStreamOut] or [HandleStreamOutReq]:
//
//	func (s *Service) Logs(ctx context.Context, p *LogsParams, stream *api.StreamOut[LogLine]) error {
//		for line := range s.tail(ctx, p.Rows) {
//			if err := stream.Send(line); err != nil {
//				return err
//			}
//		}
//		return nil
//	}
type StreamOut[Out any] struct{ conn streamconn.Conn }

// Send sends the client a message, as JSON. It returns an error wrapping
// [ErrStreamClosed] if the stream is closed. It may be called concurrently,
// and from outside the endpoint while it runs, as to broadcast a message to
// several streams.
func (s *StreamOut[Out]) Send(msg Out) error { return send(s.conn, msg) }

// Close closes the stream, as the endpoint returning does.
func (s *StreamOut[Out]) Close() error { return closeConn(s.conn) }

// StreamInOut is a stream of messages both from and to a client, taken by a
// stream endpoint as its last parameter and bound with [HandleStreamInOut] or
// [HandleStreamInOutReq]:
//
//	func (s *Service) Chat(ctx context.Context, p *ChatParams, stream *api.StreamInOut[Post, Message]) error {
//		for post, err := range stream.All() {
//			if err != nil {
//				return err
//			}
//			if err := stream.Send(Message{Text: post.Text}); err != nil {
//				return err
//			}
//		}
//		return nil
//	}
type StreamInOut[In, Out any] struct{ conn streamconn.Conn }

// Recv returns the next message the client sends, as [StreamIn.Recv] does.
func (s *StreamInOut[In, Out]) Recv() (In, error) { return recv[In](s.conn) }

// All iterates over the messages the client sends, as [StreamIn.All] does.
func (s *StreamInOut[In, Out]) All() iter.Seq2[In, error] { return all[In](s.conn) }

// Send sends the client a message, as [StreamOut.Send] does.
func (s *StreamInOut[In, Out]) Send(msg Out) error { return send(s.conn, msg) }

// Close closes the stream, as [StreamOut.Close] does.
func (s *StreamInOut[In, Out]) Close() error { return closeConn(s.conn) }

// ErrStreamClosed is wrapped by the errors of sending to a stream that is
// closed, and of receiving from one whose connection was lost.
var ErrStreamClosed = errors.New("api: the stream is closed")

// stream is a parameter that is a stream: a pointer to one of the types
// above.
type stream interface {
	attach(streamconn.Conn)
	// takes reports whether the client sends it messages.
	takes() bool
	// messages are the types of the messages it carries.
	messages() []reflect.Type
}

func (s *StreamIn[In]) attach(c streamconn.Conn)         { s.conn = c }
func (s *StreamOut[Out]) attach(c streamconn.Conn)       { s.conn = c }
func (s *StreamInOut[In, Out]) attach(c streamconn.Conn) { s.conn = c }

func (*StreamIn[In]) takes() bool         { return true }
func (*StreamOut[Out]) takes() bool       { return false }
func (*StreamInOut[In, Out]) takes() bool { return true }

func (*StreamIn[In]) messages() []reflect.Type   { return []reflect.Type{reflect.TypeFor[In]()} }
func (*StreamOut[Out]) messages() []reflect.Type { return []reflect.Type{reflect.TypeFor[Out]()} }
func (*StreamInOut[In, Out]) messages() []reflect.Type {
	return []reflect.Type{reflect.TypeFor[In](), reflect.TypeFor[Out]()}
}

var streamType = reflect.TypeFor[stream]()

// isStream reports whether t is a stream parameter's type.
func isStream(t reflect.Type) bool {
	return t.Kind() == reflect.Pointer && t.Implements(streamType)
}

const (
	// streamProtocol is the WebSocket subprotocol of Encore's streams.
	streamProtocol = "encore-ws"
	// maxMessage is the most bytes a message a client sends may hold, as in
	// Encore v1.
	maxMessage = 64 << 20
	// maxReason is the most bytes the reason a WebSocket is closed with may
	// hold (RFC 6455, section 5.5).
	maxReason = 123
)

// streamConn is the connection a stream's messages travel on.
type streamConn struct {
	ws *websocket.Conn
	// ctx is the endpoint's: done once the client is gone, the stream is
	// closed, or the endpoint has returned.
	ctx    context.Context
	cancel context.CancelFunc
	// endpoint names the endpoint, for logs.
	endpoint string

	// incoming hands over the messages the client sends, one at a time: a
	// client is read no faster than the endpoint takes its messages.
	incoming chan []byte
	// ended is closed once the client is read no more, and err, set before
	// it, says why.
	ended chan struct{}
	err   error

	closing sync.Once
	// closed is closed once this side begins to close the stream.
	closed   chan struct{}
	closeErr error
}

// read reads what the client sends until the connection is closed, which
// nothing else notices. A stream that takes no messages is closed by one.
func (c *streamConn) read(takes bool) {
	defer c.cancel()
	defer close(c.ended)
	for {
		_, msg, err := c.ws.Read(context.Background())
		if err != nil {
			c.err = c.readErr(err)
			return
		}
		if !takes {
			_ = c.close(websocket.StatusPolicyViolation, "the stream takes no messages")
			c.err = io.EOF
			return
		}
		select {
		case c.incoming <- msg:
		case <-c.ctx.Done():
			// Nobody takes it: read on, for the client's close.
		}
	}
}

// readErr is the error receiving fails with when reading failed with err.
func (c *streamConn) readErr(err error) error {
	select {
	case <-c.closed:
		return io.EOF
	default:
	}
	switch websocket.CloseStatus(err) {
	case websocket.StatusNormalClosure, websocket.StatusGoingAway, websocket.StatusNoStatusRcvd:
		return io.EOF
	}
	return fmt.Errorf("%w: %w", ErrStreamClosed, err)
}

// close closes the stream with code and reason, once. Messages sent before
// are delivered.
func (c *streamConn) close(code websocket.StatusCode, reason string) error {
	c.closing.Do(func() {
		close(c.closed)
		c.cancel()
		err := c.ws.Close(code, reason)
		// The client closing it first, or being gone, is no failure to.
		select {
		case <-c.ended:
		default:
			c.closeErr = err
		}
	})
	return c.closeErr
}

// Send, Recv, Close and Skipped are how a stream uses its connection
// (streamconn.Conn).
func (c *streamConn) Send(msg []byte) error {
	// Not the endpoint's context, whose end would break the connection off
	// within a message, rather than close it.
	if err := c.ws.Write(context.Background(), websocket.MessageText, msg); err != nil {
		return fmt.Errorf("%w: %w", ErrStreamClosed, err)
	}
	return nil
}

func (c *streamConn) Recv() ([]byte, error) {
	select {
	case msg := <-c.incoming:
		return msg, nil
	case <-c.ended:
		return nil, c.err
	case <-c.closed:
		return nil, io.EOF
	}
}

func (c *streamConn) Close() error { return c.close(websocket.StatusNormalClosure, "") }

func (c *streamConn) Skipped(err error) {
	diagnosticLogger().WarnContext(c.ctx, "api: skipped a message a stream's client sent, which is not of its type",
		"endpoint", c.endpoint, "err", err)
}

func init() {
	streamconn.Attach = func(s any, c streamconn.Conn) { s.(stream).attach(c) }
}

// connected is c, which a stream made by neither the server nor apitest has
// none of.
func connected(c streamconn.Conn) streamconn.Conn {
	if c == nil {
		panic("api: the stream has no client: in a test, make it with package apitest")
	}
	return c
}

func closeConn(c streamconn.Conn) error { return connected(c).Close() }

func send(c streamconn.Conn, msg any) error {
	c = connected(c)
	b, err := json.Marshal(msg)
	if err != nil {
		return fmt.Errorf("api: the message cannot be encoded as JSON: %w", err)
	}
	return c.Send(b)
}

func recv[In any](c streamconn.Conn) (In, error) {
	c = connected(c)
	for {
		var msg In
		b, err := c.Recv()
		if err != nil {
			return msg, err
		}
		if err := json.Unmarshal(b, &msg); err != nil {
			c.Skipped(err)
			continue
		}
		return msg, nil
	}
}

func all[In any](c streamconn.Conn) iter.Seq2[In, error] {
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

// checkMessage checks that a message of type t, or a stream's response, is
// all in the message: a field tagged to travel elsewhere has nowhere to.
func checkMessage(t reflect.Type) error {
	if t.Kind() == reflect.Pointer {
		t = t.Elem()
	}
	if t.Kind() != reflect.Struct {
		return nil
	}
	fs, err := fields(t, requestTags)
	if err != nil {
		return err
	}
	for _, f := range fs {
		if f.loc != locUntagged {
			return fmt.Errorf("the field %s is tagged to travel outside the message, as only a handshake's may", f.goName)
		}
	}
	return nil
}

// serveStream serves a request routed to a stream endpoint: it decodes the
// handshake, accepts the WebSocket, and runs the endpoint's method with the
// stream, which is closed when it returns.
func (ep *endpoint) serveStream(w http.ResponseWriter, r *http.Request) {
	if !hasToken(r.Header, "Connection", "upgrade") || !hasToken(r.Header, "Upgrade", "websocket") {
		ep.fail(w, r, invalid("the endpoint is a stream: connect to it with a WebSocket"))
		return
	}
	var handshake any
	if ep.req != nil {
		v, err := ep.req.decode(r)
		if err != nil {
			ep.fail(w, r, err)
			return
		}
		handshake = v.Interface()
	}
	if !ep.streams.begin() {
		ep.fail(w, r, &errs.Error{Code: errs.Unavailable, Message: "the service is shutting down"})
		return
	}
	defer ep.streams.end()

	ws, err := websocket.Accept(w, r, &websocket.AcceptOptions{
		Subprotocols: []string{streamProtocol},
		// Who may connect from which origin is the gateway's to say, which
		// alone knows the origins a request comes to the app through.
		InsecureSkipVerify: true,
	})
	if err != nil {
		// Accept has answered it.
		return
	}
	defer func() { _ = ws.CloseNow() }()
	ws.SetReadLimit(maxMessage)

	ctx, cancel := context.WithCancel(r.Context())
	defer cancel()
	conn := &streamConn{
		ws:       ws,
		ctx:      ctx,
		cancel:   cancel,
		endpoint: ep.info.label(),
		incoming: make(chan []byte),
		ended:    make(chan struct{}),
		closed:   make(chan struct{}),
	}
	// It may have begun to shut down since: then it is closed here.
	if !ep.streams.add(conn) {
		_ = conn.close(websocket.StatusGoingAway, shuttingDown)
		return
	}
	defer ep.streams.remove(conn)

	go conn.read(ep.stream.takes)

	returned := false
	defer func() {
		if !returned {
			// It panicked, which the server reports.
			_ = conn.close(websocket.StatusInternalError, closeReason(errs.Internal, "an internal error occurred"))
		}
	}()
	resp, hasResp, err := ep.stream.run(ctx, handshake, conn)
	returned = true

	if err == nil && hasResp {
		err = send(conn, resp)
	}
	if err == nil || err == io.EOF || errors.Is(err, ErrStreamClosed) {
		// The client being gone, or the stream closed, ends it as well.
		_ = conn.close(websocket.StatusNormalClosure, "")
		return
	}
	e := ep.answer(r, err)
	code, status := errs.Code(e), websocket.StatusInternalError
	if code.HTTPStatus() < 500 {
		status = websocket.StatusPolicyViolation
	}
	if st, ok := r.Context().Value(stateKey{}).(*state); ok {
		st.streamFailed = code.HTTPStatus() >= 500
	}
	_ = conn.close(status, closeReason(code, errs.PublicMessage(e)))
}

const shuttingDown = "the service is shutting down"

// closeReason is the reason a stream that failed is closed with, cut to what
// one may hold.
func closeReason(code errs.ErrCode, msg string) string {
	s := code.String() + ": " + msg
	if len(s) <= maxReason {
		return s
	}
	s = s[:maxReason]
	for !utf8.ValidString(s) {
		s = s[:len(s)-1]
	}
	return s
}

// hasToken reports whether one of the comma-separated values of the header
// is token, ignoring case.
func hasToken(h http.Header, name, token string) bool {
	for _, v := range h.Values(name) {
		for t := range strings.SplitSeq(v, ",") {
			if strings.EqualFold(strings.TrimSpace(t), token) {
				return true
			}
		}
	}
	return false
}

// streams are the streams a server has open. An http.Server neither closes
// nor waits for the connections of them.
type streams struct {
	mu       sync.Mutex
	draining bool
	open     map[*streamConn]struct{}
	// running counts the requests being served, which drain waits for.
	running int
	idle    chan struct{}
}

// begin counts a request in, or is false if the server is shutting down.
func (s *streams) begin() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.draining {
		return false
	}
	s.running++
	return true
}

func (s *streams) end() {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.running--
	if s.running == 0 && s.idle != nil {
		close(s.idle)
		s.idle = nil
	}
}

func (s *streams) add(c *streamConn) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.draining {
		return false
	}
	if s.open == nil {
		s.open = map[*streamConn]struct{}{}
	}
	s.open[c] = struct{}{}
	return true
}

func (s *streams) remove(c *streamConn) {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.open, c)
}

// drain closes the open streams, for their clients to connect elsewhere, and
// waits for their endpoints to return, or ctx to be done.
func (s *streams) drain(ctx context.Context) error {
	s.mu.Lock()
	s.draining = true
	for c := range s.open {
		go func() { _ = c.close(websocket.StatusGoingAway, shuttingDown) }()
	}
	var idle chan struct{}
	if s.running > 0 {
		if s.idle == nil {
			s.idle = make(chan struct{})
		}
		idle = s.idle
	}
	s.mu.Unlock()
	if idle == nil {
		return nil
	}
	select {
	case <-idle:
		return nil
	case <-ctx.Done():
		return fmt.Errorf("api: streams are still open: %w", ctx.Err())
	}
}
