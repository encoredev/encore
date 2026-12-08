//go:build !linux

package sqldb

import (
	"syscall"
	"time"
)

// tcpUserTimeoutControl reports that TCP_USER_TIMEOUT is not available here.
//
// The option is Linux specific, so on other platforms it is left at the system
// default instead of failing the dial.
func tcpUserTimeoutControl(time.Duration) func(network, address string, c syscall.RawConn) error {
	return nil
}
