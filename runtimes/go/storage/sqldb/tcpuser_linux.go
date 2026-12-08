//go:build linux

package sqldb

import (
	"syscall"
	"time"
)

// tcpUserTimeoutControl returns a dialer control function that applies
// TCP_USER_TIMEOUT to the socket before it connects.
//
// Linux closes a connection whose transmitted data goes unacknowledged for
// that long, which turns a lost reply into an error the pool can discard the
// connection for, rather than a query that never settles.
func tcpUserTimeoutControl(timeout time.Duration) func(network, address string, c syscall.RawConn) error {
	ms := int(timeout.Milliseconds())
	return func(network, _ string, c syscall.RawConn) error {
		switch network {
		case "tcp", "tcp4", "tcp6":
		default:
			// TCP_USER_TIMEOUT is a TCP level option.
			return nil
		}
		var sockErr error
		if err := c.Control(func(fd uintptr) {
			sockErr = syscall.SetsockoptInt(int(fd), syscall.IPPROTO_TCP, syscall.TCP_USER_TIMEOUT, ms)
		}); err != nil {
			return err
		}
		return sockErr
	}
}
