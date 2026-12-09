// Package streamconn is what the api package's streams have their messages
// travel on: a WebSocket, or in a test, the memory of package apitest.
package streamconn

// Conn is the connection of a stream, carrying messages as JSON.
type Conn interface {
	// Recv waits for the next message the other side sends. It fails with
	// io.EOF once the stream is closed.
	Recv() ([]byte, error)
	Send(msg []byte) error
	Close() error
	// Skipped is told of a message that is not of the stream's type.
	Skipped(err error)
}

// Attach has stream, an api package's one, use conn. Set by that package.
var Attach func(stream any, conn Conn)
