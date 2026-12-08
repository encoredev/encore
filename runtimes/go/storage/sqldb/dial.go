package sqldb

import (
	"net"

	"encore.dev/appruntime/exported/config"
)

// newDialer returns the dialer to use for connections to the given SQL server,
// or nil if the server's config asks for no socket level tuning.
//
// Without one the pool dials with the Go defaults: keepalive probes start
// after 15 seconds, but how many may go unanswered before the kernel closes the
// connection, and how long unacknowledged data may keep it open, are left to
// the system. Those defaults can leave a query waiting for many minutes after
// its reply was lost on the network.
func newDialer(srv *config.SQLServer) *net.Dialer {
	keepalive := srv.KeepalivesIdle > 0 ||
		srv.KeepalivesInterval > 0 ||
		srv.KeepalivesRetries > 0
	if !keepalive && srv.TCPUserTimeout <= 0 && srv.ConnectTimeout <= 0 {
		return nil
	}

	d := &net.Dialer{Timeout: srv.ConnectTimeout}
	if keepalive {
		// A setting left at zero keeps the Go runtime's default for it.
		d.KeepAliveConfig = net.KeepAliveConfig{
			Enable:   true,
			Idle:     srv.KeepalivesIdle,
			Interval: srv.KeepalivesInterval,
			Count:    srv.KeepalivesRetries,
		}
	}
	if srv.TCPUserTimeout > 0 {
		// Platforms without TCP_USER_TIMEOUT get a nil control function and
		// keep their own behavior for it.
		d.Control = tcpUserTimeoutControl(srv.TCPUserTimeout)
	}
	return d
}
