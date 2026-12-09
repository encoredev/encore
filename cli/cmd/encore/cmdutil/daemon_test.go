package cmdutil

import (
	"context"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	"google.golang.org/grpc"
)

// A daemon just started answers only once it has opened and migrated its
// database, a while after it created its socket: on a CI runner, more than a
// running daemon has to answer. The CLI that started it waits for it.
func TestDialStartedDaemonWaitsForItToAnswer(t *testing.T) {
	// A short directory: a Unix socket's path is limited to ~100 bytes.
	dir, err := os.MkdirTemp("", "encored")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(dir) })
	socketPath := filepath.Join(dir, "encored.sock")

	ln, err := net.Listen("unix", socketPath)
	if err != nil {
		t.Fatal(err)
	}
	srv := grpc.NewServer()
	t.Cleanup(srv.Stop)
	const startup = 2 * runningDaemonDialTimeout
	go func() {
		time.Sleep(startup)
		_ = srv.Serve(ln)
	}()

	ctx := context.Background()
	if cc, err := dialDaemon(ctx, socketPath); err == nil {
		_ = cc.Close()
		t.Fatalf("a daemon answering after %v answered a running daemon's dial", startup)
	}
	cc, err := dialStartedDaemon(ctx, socketPath)
	if err != nil {
		t.Fatalf("dialing a daemon that answers after %v: %v", startup, err)
	}
	_ = cc.Close()
}
