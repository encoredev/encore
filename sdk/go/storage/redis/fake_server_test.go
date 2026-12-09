package redis

import (
	"bufio"
	"fmt"
	"io"
	"net"
	"strconv"
	"strings"
	"sync"
	"testing"
)

// fakeServer is the Redis the tests' database connects to. It is no Redis:
// it records the commands the core sends and answers each from a script, so
// that a test checks what crosses the FFI, both ways, and nothing of how a
// server behaves, which the core's own tests check against encore-miniredis.
type fakeServer struct {
	ln net.Listener

	mu sync.Mutex
	// replies answers a command by its name, in upper case, with RESP.
	// Commands without one answer +OK.
	replies map[string][]string
	// sent is every command received, as its arguments, in order, but for the
	// ones the core sends on its own to set up a connection.
	sent [][]string
	// subscribers are the connections that subscribed, by channel.
	subscribers map[string]net.Conn
}

func startFakeServer() *fakeServer {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		panic(err)
	}
	s := &fakeServer{ln: ln, replies: map[string][]string{}, subscribers: map[string]net.Conn{}}
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go s.serve(conn)
		}
	}()
	return s
}

func (s *fakeServer) addr() string { return s.ln.Addr().String() }

// script has the next commands named name answered with replies, one each,
// in order; the last one answers any after them.
func (s *fakeServer) script(name string, replies ...string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.replies[name] = replies
}

// reset forgets the commands received and the scripts.
func (s *fakeServer) reset() {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.replies = map[string][]string{}
	s.sent = nil
}

// commands returns the commands received since the last reset, each joined
// by spaces.
func (s *fakeServer) commands() []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := make([]string, len(s.sent))
	for i, args := range s.sent {
		out[i] = strings.Join(args, " ")
	}
	return out
}

// publish pushes a message to the connection subscribed to channel.
func (s *fakeServer) publish(t *testing.T, channel, payload string) {
	t.Helper()
	s.mu.Lock()
	conn := s.subscribers[channel]
	s.mu.Unlock()
	if conn == nil {
		t.Fatalf("nothing subscribed to %q", channel)
	}
	fmt.Fprintf(conn, "*3\r\n%s%s%s", bulk("message"), bulk(channel), bulk(payload))
}

func (s *fakeServer) serve(conn net.Conn) {
	defer conn.Close()
	r := bufio.NewReader(conn)
	for {
		args, err := readCommand(r)
		if err != nil {
			return
		}
		name := strings.ToUpper(args[0])
		switch name {
		case "CLIENT":
			io.WriteString(conn, "+OK\r\n")
			continue
		case "PING":
			io.WriteString(conn, "+PONG\r\n")
			continue
		}
		s.mu.Lock()
		s.sent = append(s.sent, args)
		var reply string
		switch scripted := s.replies[name]; {
		case name == "SUBSCRIBE":
			for i, ch := range args[1:] {
				s.subscribers[ch] = conn
				reply += fmt.Sprintf("*3\r\n%s%s:%d\r\n", bulk("subscribe"), bulk(ch), i+1)
			}
		case len(scripted) > 0:
			reply = scripted[0]
			if len(scripted) > 1 {
				s.replies[name] = scripted[1:]
			}
		default:
			reply = "+OK\r\n"
		}
		s.mu.Unlock()
		io.WriteString(conn, reply)
	}
}

// readCommand reads one command, an array of bulk strings.
func readCommand(r *bufio.Reader) ([]string, error) {
	line, err := r.ReadString('\n')
	if err != nil {
		return nil, err
	}
	if !strings.HasPrefix(line, "*") {
		return nil, fmt.Errorf("not a command: %q", line)
	}
	n, err := strconv.Atoi(strings.TrimSpace(line[1:]))
	if err != nil {
		return nil, err
	}
	args := make([]string, n)
	for i := range args {
		size, err := r.ReadString('\n')
		if err != nil {
			return nil, err
		}
		length, err := strconv.Atoi(strings.TrimSpace(size[1:]))
		if err != nil {
			return nil, err
		}
		buf := make([]byte, length+2)
		if _, err := io.ReadFull(r, buf); err != nil {
			return nil, err
		}
		args[i] = string(buf[:length])
	}
	return args, nil
}

// bulk is s as a RESP bulk string.
func bulk(s string) string { return fmt.Sprintf("$%d\r\n%s\r\n", len(s), s) }

// array is the RESP array of elems, each already RESP.
func array(elems ...string) string {
	return fmt.Sprintf("*%d\r\n%s", len(elems), strings.Join(elems, ""))
}

const (
	nilReply = "$-1\r\n"
	okReply  = "+OK\r\n"
)

func integer(n int64) string { return fmt.Sprintf(":%d\r\n", n) }
