package health

import (
	"context"
	"errors"
	"net"
	"sync"
	"sync/atomic"
	"time"

	"github.com/rs/zerolog"
)

// DefaultEgressGiveUpAfter is how long an EgressCheck waits for a target
// when the config does not say.
const DefaultEgressGiveUpAfter = 90 * time.Second

const (
	egressDialTimeout = 2 * time.Second
	egressRetryEvery  = 1 * time.Second
)

const (
	egressPending int32 = iota
	egressReachable
	egressGaveUp
)

// EgressCheck holds back the container's readiness until it can open a TCP
// connection to one of its targets outside the container, or until it gives up.
//
// Cloud Run with Direct VPC egress sends a new instance requests before its
// egress through Cloud NAT works; the platform configures this check there,
// so that the startup probe, which calls healthz, holds the instance back
// until it does. It latches: once reachable, or given up on, it stays so.
type EgressCheck struct {
	targets     []string
	giveUpAfter time.Duration
	logger      zerolog.Logger
	state       atomic.Int32
	runOnce     sync.Once

	// dial is net.Dialer.DialContext; tests replace it.
	dial func(ctx context.Context, network, addr string) (net.Conn, error)
	// now is time.Now; tests replace it.
	now func() time.Time
}

// NewEgressCheck returns a check of targets ("host:port"), or nil if there
// are none. It reports healthy once one of them accepts a connection, or once
// giveUpAfter (DefaultEgressGiveUpAfter if zero) has passed since Run began.
func NewEgressCheck(targets []string, giveUpAfter time.Duration, logger zerolog.Logger) *EgressCheck {
	if len(targets) == 0 {
		return nil
	}
	if giveUpAfter <= 0 {
		giveUpAfter = DefaultEgressGiveUpAfter
	}
	var d net.Dialer
	return &EgressCheck{
		targets:     targets,
		giveUpAfter: giveUpAfter,
		logger:      logger,
		dial:        d.DialContext,
		now:         time.Now,
	}
}

// Run tries the targets until one accepts a connection, the check gives up,
// or ctx is done. Only the first call does anything.
func (c *EgressCheck) Run(ctx context.Context) {
	c.runOnce.Do(func() { c.run(ctx) })
}

func (c *EgressCheck) run(ctx context.Context) {
	started := c.now()
	for attempt := 1; ; attempt++ {
		if c.anyReachable(ctx) {
			c.state.Store(egressReachable)
			c.logger.Info().Int("attempts", attempt).Dur("after", c.now().Sub(started)).
				Strs("targets", c.targets).Msg("egress: reachable, the container is ready")
			return
		}
		if c.now().Sub(started) >= c.giveUpAfter {
			c.state.Store(egressGaveUp)
			c.logger.Warn().Int("attempts", attempt).Dur("after", c.now().Sub(started)).
				Strs("targets", c.targets).
				Msg("egress: no target reachable, giving up and reporting ready anyway")
			return
		}
		if attempt == 1 {
			c.logger.Info().Strs("targets", c.targets).
				Msg("egress: no target reachable yet, holding back readiness")
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(egressRetryEvery):
		}
	}
}

// anyReachable reports whether one of the targets accepts a TCP connection
// within egressDialTimeout, trying them all at once.
func (c *EgressCheck) anyReachable(ctx context.Context) bool {
	ctx, cancel := context.WithTimeout(ctx, egressDialTimeout)
	defer cancel()
	ok := make(chan bool, len(c.targets))
	for _, t := range c.targets {
		go func(t string) {
			conn, err := c.dial(ctx, "tcp", t)
			if err == nil {
				_ = conn.Close()
			}
			ok <- err == nil
		}(t)
	}
	for range c.targets {
		if <-ok {
			return true
		}
	}
	return false
}

// Status is "pending", "reachable" or "gave_up".
func (c *EgressCheck) Status() string {
	switch c.state.Load() {
	case egressReachable:
		return "reachable"
	case egressGaveUp:
		return "gave_up"
	default:
		return "pending"
	}
}

var errEgressNotReady = errors.New("this container cannot reach the network outside it yet")

// HealthCheck fails while no target has been reached and the check has not
// given up.
func (c *EgressCheck) HealthCheck(context.Context) []CheckResult {
	var err error
	if c.state.Load() == egressPending {
		err = errEgressNotReady
	}
	return []CheckResult{{Name: "egress", Err: err}}
}
