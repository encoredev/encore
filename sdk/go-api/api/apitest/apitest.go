// Package apitest makes streams for testing stream endpoints by calling their
// methods, without a server or a connection.
//
// Each stream comes with its client: the other end, which the test sends and
// receives with.
//
//	func TestChat(t *testing.T) {
//		stream, client := apitest.StreamInOut[Post, Message]()
//		done := make(chan error, 1)
//		go func() { done <- (&Service{}).Chat(t.Context(), &ChatParams{Room: "go"}, stream) }()
//
//		client.Send(Post{Text: "hi"})
//		msg, err := client.Recv()
//		// ...
//		client.Close()
//		err = <-done
//	}
//
// Messages are encoded and decoded as JSON, as they are over a connection, and
// kept until they are received, however many there are. So an endpoint that
// only receives can be called once its client has sent everything and closed,
// and one that only sends before its client receives anything:
//
//	stream, client := apitest.StreamOut[LogLine]()
//	err := (&Service{}).Logs(t.Context(), &LogsParams{Rows: 3}, stream)
//	stream.Close()
//	for line, err := range client.All() {
//		// ...
//	}
//
// Closing either end closes the stream, for which there is no half: the end
// that closed it receives nothing more, and neither can send. The other end
// still receives the messages sent before.
//
// What the server does around a method is the test's: closing the stream when
// the method returns, as above, and canceling its context when the client
// leaves.
package apitest

import (
	"fmt"
	"io"
	"sync"

	"framework.encore.dev/v2/api"
	"framework.encore.dev/v2/internal/streamconn"
)

// StreamIn returns a stream for an endpoint to receive from, and its client.
func StreamIn[In any]() (stream *api.StreamIn[In], client *api.StreamOut[In]) {
	stream, client = new(api.StreamIn[In]), new(api.StreamOut[In])
	connect(stream, client)
	return stream, client
}

// StreamOut returns a stream for an endpoint to send to, and its client.
func StreamOut[Out any]() (stream *api.StreamOut[Out], client *api.StreamIn[Out]) {
	stream, client = new(api.StreamOut[Out]), new(api.StreamIn[Out])
	connect(stream, client)
	return stream, client
}

// StreamInOut returns a stream for an endpoint to receive from and send to,
// and its client.
func StreamInOut[In, Out any]() (stream *api.StreamInOut[In, Out], client *api.StreamInOut[Out, In]) {
	stream, client = new(api.StreamInOut[In, Out]), new(api.StreamInOut[Out, In])
	connect(stream, client)
	return stream, client
}

func connect(stream, client any) {
	p := &pipe{}
	p.changed.L = &p.mu
	a, b := &end{pipe: p}, &end{pipe: p}
	a.other, b.other = b, a
	streamconn.Attach(stream, a)
	streamconn.Attach(client, b)
}

// pipe is what the two ends of a stream share.
type pipe struct {
	mu sync.Mutex
	// changed is told of a message and of the close.
	changed sync.Cond
	closed  bool
}

type end struct {
	pipe  *pipe
	other *end
	// queue holds the messages sent to this end and not received yet.
	queue [][]byte
	// done is whether this end closed the stream, and receives no more.
	done bool
}

func (e *end) Send(msg []byte) error {
	e.pipe.mu.Lock()
	defer e.pipe.mu.Unlock()
	if e.pipe.closed {
		return api.ErrStreamClosed
	}
	e.other.queue = append(e.other.queue, msg)
	e.pipe.changed.Broadcast()
	return nil
}

func (e *end) Recv() ([]byte, error) {
	e.pipe.mu.Lock()
	defer e.pipe.mu.Unlock()
	for {
		if e.done {
			return nil, io.EOF
		}
		if len(e.queue) > 0 {
			msg := e.queue[0]
			e.queue = e.queue[1:]
			return msg, nil
		}
		if e.pipe.closed {
			return nil, io.EOF
		}
		e.pipe.changed.Wait()
	}
}

func (e *end) Close() error {
	e.pipe.mu.Lock()
	defer e.pipe.mu.Unlock()
	e.pipe.closed = true
	e.done = true
	e.pipe.changed.Broadcast()
	return nil
}

// Skipped is told of a message that is not of the stream's type, as a type
// whose encoding it cannot decode itself makes one.
func (e *end) Skipped(err error) {
	panic(fmt.Sprintf("apitest: a message cannot be decoded as the stream's type, which a connection would skip: %v", err))
}
