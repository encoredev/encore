//go:build linux

package sqldb

import (
	"context"
	"net"
	"syscall"
	"testing"
	"time"

	"encore.dev/appruntime/exported/config"
)

// The point of setting it through the dialer is that it lands on the socket
// the pool connects with, so read it back from a connection opened the way the
// pool opens them.
func TestTCPUserTimeoutReachesTheSocket(t *testing.T) {
	unsetPGEnv(t)

	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	defer ln.Close()

	cfg, err := dbConf(&config.SQLServer{
		Host:           "test:123",
		TCPUserTimeout: 30 * time.Second,
	}, &config.SQLDatabase{
		DatabaseName: "dbname",
		User:         "user",
	}, "")
	if err != nil {
		t.Fatalf("db config: %v", err)
	}

	conn, err := cfg.ConnConfig.DialFunc(context.Background(), "tcp", ln.Addr().String())
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()

	sc, err := conn.(*net.TCPConn).SyscallConn()
	if err != nil {
		t.Fatalf("syscall conn: %v", err)
	}

	var (
		got     int
		sockErr error
	)
	if err := sc.Control(func(fd uintptr) {
		got, sockErr = syscall.GetsockoptInt(int(fd), syscall.IPPROTO_TCP, syscall.TCP_USER_TIMEOUT)
	}); err != nil {
		t.Fatalf("control: %v", err)
	}
	if sockErr != nil {
		t.Fatalf("getsockopt: %v", sockErr)
	}
	if want := 30_000; got != want {
		t.Errorf("TCP_USER_TIMEOUT is %d, want %d", got, want)
	}
}
