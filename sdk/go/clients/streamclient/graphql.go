package streamclient

import (
	"bytes"
	"context"
	"encoding/json/jsontext"
	"encoding/json/v2"
	"errors"
	"io"
	"sync"
	"time"

	"github.com/coder/websocket"

	"sdk.encore.dev/v2/appruntime/clientrt"
	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/internal/clientcall"
)

// graphqlWSProtocol is the WebSocket subprotocol of GraphQL subscriptions
// (graphql-ws).
const graphqlWSProtocol = "graphql-transport-ws"

const graphqlSubID = "1"

// GraphQLSubscribe executes a GraphQL subscription over graphql-transport-ws,
// returning a [Receiver] yielding each `next` message's decoded `data` object.
// For the generated code.
func GraphQLSubscribe[In any](
	ctx context.Context,
	s *clientcall.Service,
	settings *clients.ClientSettings,
	opts []clients.CallOption,
	path, document string,
	variables map[string]any,
) (*Receiver[In], error) {
	c, err := dialGraphQL(ctx, s, settings, opts, path, document, variables)
	if err != nil {
		return nil, err
	}
	return &Receiver[In]{c: c}, nil
}

type graphqlWSMessage struct {
	Type    string         `json:"type"`
	ID      string         `json:"id,omitempty"`
	Payload jsontext.Value `json:"payload,omitempty"`
}

type graphqlConn struct {
	ws   *websocket.Conn
	ctx  context.Context
	stop func() bool

	writeMu sync.Mutex

	incoming chan []byte
	ended    chan struct{}
	err      error

	closing sync.Once
	closed  chan struct{}
}

func dialGraphQL(
	ctx context.Context,
	s *clientcall.Service,
	settings *clients.ClientSettings,
	opts []clients.CallOption,
	path, document string,
	variables map[string]any,
) (*graphqlConn, error) {
	p, err := clientrt.Prepare(ctx, s, settings, opts)
	if err != nil {
		return nil, err
	}
	// Once connected and subscribed, the stream is no longer held to the call's timeout.
	defer p.Cancel()

	if variables == nil {
		variables = map[string]any{}
	}
	subPayload, err := json.Marshal(map[string]any{
		"type": "subscribe",
		"id":   graphqlSubID,
		"payload": map[string]any{
			"query":     document,
			"variables": variables,
		},
	})
	if err != nil {
		return nil, clientrt.WrapError(clients.InvalidArgument, "encoding the variables: "+err.Error(), err)
	}

	u := p.BaseURL + path
	ws, resp, err := websocket.Dial(p.Ctx, u, &websocket.DialOptions{
		HTTPClient:   p.Client,
		HTTPHeader:   p.Header,
		Subprotocols: []string{graphqlWSProtocol},
	})
	if resp != nil {
		p.RecordHeader(resp.StatusCode, resp.Header)
	}
	if err != nil {
		return nil, clientrt.HandshakeError(p.Ctx, u, resp, err)
	}
	ws.SetReadLimit(64 << 20)

	// Perform graphql-transport-ws connection_init / connection_ack handshake
	// under p.Ctx so the call timeout bounds connecting and handshake.
	if err := ws.Write(p.Ctx, websocket.MessageText, []byte(`{"type":"connection_init"}`)); err != nil {
		_ = ws.CloseNow()
		return nil, handshakeStepErr(p.Ctx, err)
	}
	for {
		_, data, err := ws.Read(p.Ctx)
		if err != nil {
			_ = ws.CloseNow()
			return nil, handshakeStepErr(p.Ctx, err)
		}
		var msg graphqlWSMessage
		if err := json.Unmarshal(data, &msg); err != nil {
			_ = ws.CloseNow()
			return nil, clientrt.WrapError(clients.Internal, "decoding graphql-ws message: "+err.Error(), err)
		}
		switch msg.Type {
		case "connection_ack":
			goto acked
		case "ping":
			if err := ws.Write(p.Ctx, websocket.MessageText, []byte(`{"type":"pong"}`)); err != nil {
				_ = ws.CloseNow()
				return nil, handshakeStepErr(p.Ctx, err)
			}
		}
	}

acked:
	if err := ws.Write(p.Ctx, websocket.MessageText, subPayload); err != nil {
		_ = ws.CloseNow()
		return nil, handshakeStepErr(p.Ctx, err)
	}

	c := &graphqlConn{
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

func handshakeStepErr(ctx context.Context, err error) error {
	if ctxErr := ctx.Err(); ctxErr != nil {
		return clientrt.ContextError(ctxErr)
	}
	var ce websocket.CloseError
	if errors.As(err, &ce) && ce.Reason != "" {
		return clientrt.WrapError(clients.Unavailable, "graphql subscription handshake failed: "+ce.Reason, err)
	}
	return clientrt.WrapError(clients.Unavailable, "graphql subscription handshake failed: "+err.Error(), err)
}

func (c *graphqlConn) writeText(ctx context.Context, data []byte) error {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	return c.ws.Write(ctx, websocket.MessageText, data)
}

func (c *graphqlConn) read() {
	defer close(c.ended)
	defer c.stop()
	for {
		_, data, err := c.ws.Read(context.Background())
		if err != nil {
			c.err = c.readErr(err)
			return
		}
		var msg graphqlWSMessage
		if err := json.Unmarshal(data, &msg); err != nil {
			c.err = clientrt.WrapError(clients.Internal, "decoding graphql-ws message: "+err.Error(), err)
			_ = c.ws.Close(websocket.StatusNormalClosure, "")
			return
		}
		switch msg.Type {
		case "next":
			if msg.ID != graphqlSubID {
				continue
			}
			var payload struct {
				Data   jsontext.Value `json:"data"`
				Errors jsontext.Value `json:"errors"`
			}
			if err := json.Unmarshal(msg.Payload, &payload); err != nil {
				c.err = clientrt.WrapError(clients.Internal, "decoding graphql-ws payload: "+err.Error(), err)
				_ = c.ws.Close(websocket.StatusNormalClosure, "")
				return
			}
			if clientrt.HasGraphQLErrors(payload.Errors) {
				c.err = clientrt.GraphQLError(payload.Errors, 0)
				_ = c.ws.Close(websocket.StatusNormalClosure, "")
				return
			}
			trimmed := bytes.TrimSpace(payload.Data)
			if len(trimmed) == 0 || string(trimmed) == "null" {
				c.err = clientrt.WrapError(clients.Unknown, "graphql: subscription next message has neither data nor errors", nil)
				_ = c.ws.Close(websocket.StatusNormalClosure, "")
				return
			}
			select {
			case c.incoming <- []byte(payload.Data):
			case <-c.closed:
				c.err = io.EOF
				return
			case <-c.ctx.Done():
				c.err = clientrt.ContextError(c.ctx.Err())
				return
			}
		case "error":
			if msg.ID != graphqlSubID {
				continue
			}
			c.err = clientrt.GraphQLError(msg.Payload, 0)
			_ = c.ws.Close(websocket.StatusNormalClosure, "")
			return
		case "complete":
			if msg.ID != graphqlSubID {
				continue
			}
			c.err = io.EOF
			_ = c.ws.Close(websocket.StatusNormalClosure, "")
			return
		case "ping":
			_ = c.writeText(context.Background(), []byte(`{"type":"pong"}`))
		}
	}
}

func (c *graphqlConn) readErr(err error) error {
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
		return clientrt.WrapError(clients.Unavailable, "the subscription's connection was lost: "+err.Error(), err)
	}
	if ce.Code == websocket.StatusNormalClosure || ce.Code == websocket.StatusNoStatusRcvd {
		return io.EOF
	}
	msg := "the service closed the subscription"
	if ce.Reason != "" {
		msg += ": " + ce.Reason
	}
	return clientrt.WrapError(clients.Unavailable, msg, err)
}

func (c *graphqlConn) next() ([]byte, error) {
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

func (c *graphqlConn) close() error {
	c.closing.Do(func() {
		close(c.closed)
		// Best-effort graphql-ws complete message before closing the socket.
		writeCtx, cancel := context.WithTimeout(context.Background(), time.Second)
		_ = c.writeText(writeCtx, []byte(`{"type":"complete","id":"`+graphqlSubID+`"}`))
		cancel()
		_ = c.ws.Close(websocket.StatusNormalClosure, "")
		c.stop()
	})
	return nil
}
