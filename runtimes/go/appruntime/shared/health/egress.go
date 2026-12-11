package health

import (
	"context"
	"errors"
	"net"
	"strings"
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
	// egressProgressLogEvery is how often a check still waiting says so, so a
	// slow start explains itself.
	egressProgressLogEvery = 10 * time.Second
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
// egress through Cloud NAT works; with this check in its runtime config,
// the startup probe, which calls healthz, holds the instance back
// until it does. It latches: once reachable, or given up on, it stays so.
type EgressCheck struct {
	targets     []string
	giveUpAfter time.Duration
	logger      zerolog.Logger
	state       atomic.Int32
	runOnce     sync.Once

	// dial is net.Dialer.DialContext; tests replace it.
	dial func(ctx context.Context, network, addr string) (net.Conn, error)
	// now is time.Now and after time.After; tests replace them.
	now   func() time.Time
	after func(time.Duration) <-chan time.Time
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
		after:       time.After,
	}
}

// Run tries the targets until one accepts a connection, the check gives up,
// or ctx is done. Only the first call does anything.
func (c *EgressCheck) Run(ctx context.Context) {
	c.runOnce.Do(func() { c.run(ctx) })
}

func (c *EgressCheck) run(ctx context.Context) {
	started := c.now()
	c.log(egressPending, 0, 0, nil, "egress: waiting for egress before reporting ready")
	nextProgressLog := egressProgressLogEvery
	for attempt := 1; ; attempt++ {
		err := c.tryTargets(ctx)
		waited := c.now().Sub(started)
		if err == nil {
			c.state.Store(egressReachable)
			c.log(egressReachable, attempt, waited, nil, "egress: reachable, the container is ready")
			return
		}
		if waited >= c.giveUpAfter {
			c.state.Store(egressGaveUp)
			c.log(egressGaveUp, attempt, waited, err,
				"egress: no target reachable, giving up and reporting ready anyway")
			return
		}
		if waited >= nextProgressLog {
			c.log(egressPending, attempt, waited, err,
				"egress: still waiting, no target is reachable from this container yet, "+
					"so it is not reporting ready and takes no requests")
			nextProgressLog = waited + egressProgressLogEvery
		}
		select {
		case <-ctx.Done():
			return
		case <-c.after(egressRetryEvery):
		}
	}
}

// log logs where the check stands. Every line carries the same egress_*
// fields, whatever its message, so that a tool can follow a container's wait
// for egress from its logs: egress_state is what healthz reports for the
// check (Status), egress_targets the targets as configured (comma-separated),
// and the rest are numbers, in milliseconds where they are times.
// egress_last_error is empty when there is none.
func (c *EgressCheck) log(state int32, attempts int, waited time.Duration, lastErr error, msg string) {
	ev := c.logger.Info()
	if state == egressGaveUp {
		ev = c.logger.Warn()
	}
	errStr := ""
	if lastErr != nil {
		errStr = lastErr.Error()
	}
	ev.Str("egress_state", stateName(state)).
		Str("egress_targets", strings.Join(c.targets, ",")).
		Int("egress_attempts", attempts).
		Int64("egress_waited_ms", waited.Milliseconds()).
		Int64("egress_give_up_after_ms", c.giveUpAfter.Milliseconds()).
		Str("egress_last_error", errStr).
		Msg(msg)
}

// tryTargets returns nil if one of the targets accepts a TCP connection
// within egressDialTimeout, trying them all at once, and otherwise the error
// of one that did not.
func (c *EgressCheck) tryTargets(ctx context.Context) error {
	ctx, cancel := context.WithTimeout(ctx, egressDialTimeout)
	defer cancel()
	errs := make(chan error, len(c.targets))
	for _, t := range c.targets {
		go func(t string) {
			conn, err := c.dial(ctx, "tcp", t)
			if err == nil {
				_ = conn.Close()
			}
			errs <- err
		}(t)
	}
	var last error
	for range c.targets {
		if err := <-errs; err == nil {
			return nil
		} else {
			last = err
		}
	}
	return last
}

// Status is "pending", "reachable" or "gave_up".
func (c *EgressCheck) Status() string {
	return stateName(c.state.Load())
}

// stateName is how Status and the logs name an egress check's state.
func stateName(state int32) string {
	switch state {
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
