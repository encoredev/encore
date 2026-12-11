package health

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/rs/zerolog"
)

func TestNoEgressCheckUnlessConfiguredWithATarget(t *testing.T) {
	if c := NewEgressCheck(nil, 0, zerolog.Nop()); c != nil {
		t.Fatalf("NewEgressCheck(nil) = %v, want nil", c)
	}
}

func TestEgressHoldsBackReadinessUntilATargetAccepts(t *testing.T) {
	c := NewEgressCheck([]string{"203.0.113.1:443", "203.0.113.2:443"}, time.Hour, zerolog.Nop())
	var open atomic.Bool
	c.dial = func(_ context.Context, _, addr string) (net.Conn, error) {
		if open.Load() && addr == "203.0.113.2:443" {
			a, b := net.Pipe()
			_ = b.Close()
			return a, nil
		}
		return nil, errors.New("unreachable")
	}

	if err := healthErr(c); err == nil {
		t.Fatal("healthy before the check has run")
	}
	done := make(chan struct{})
	go func() { c.Run(context.Background()); close(done) }()

	time.Sleep(50 * time.Millisecond)
	if got := c.Status(); got != "pending" {
		t.Fatalf("Status() = %q while no target accepts, want pending", got)
	}
	if err := healthErr(c); err == nil {
		t.Fatal("healthy while no target accepts")
	}

	open.Store(true)
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("Run did not return once a target accepted")
	}
	if got := c.Status(); got != "reachable" {
		t.Fatalf("Status() = %q, want reachable", got)
	}
	if err := healthErr(c); err != nil {
		t.Fatalf("unhealthy once reachable: %v", err)
	}
}

func TestEgressGivesUpAndReportsReady(t *testing.T) {
	c := NewEgressCheck([]string{"203.0.113.1:443"}, time.Minute, zerolog.Nop())
	c.dial = func(context.Context, string, string) (net.Conn, error) {
		return nil, errors.New("unreachable")
	}
	start := time.Now()
	var calls atomic.Int32
	c.now = func() time.Time {
		// The second look at the clock is past the deadline.
		if calls.Add(1) > 1 {
			return start.Add(2 * time.Minute)
		}
		return start
	}
	c.Run(context.Background())
	if got := c.Status(); got != "gave_up" {
		t.Fatalf("Status() = %q, want gave_up", got)
	}
	if err := healthErr(c); err != nil {
		t.Fatalf("unhealthy after giving up: %v", err)
	}
}

func healthErr(c *EgressCheck) error {
	res := c.HealthCheck(context.Background())
	if len(res) != 1 || res[0].Name != "egress" {
		panic("want one result named egress")
	}
	return res[0].Err
}

// While it waits, the check says so every egressProgressLogEvery, with why.
func TestEgressLogsWhileWaiting(t *testing.T) {
	var logs bytes.Buffer
	c := NewEgressCheck([]string{"203.0.113.1:443"}, 35*time.Second, zerolog.New(&logs))
	c.dial = func(context.Context, string, string) (net.Conn, error) {
		return nil, errors.New("connection timed out")
	}
	now := time.Unix(0, 0)
	c.now = func() time.Time { return now }
	c.after = func(d time.Duration) <-chan time.Time {
		now = now.Add(d)
		ch := make(chan time.Time, 1)
		ch <- now
		return ch
	}
	c.Run(context.Background())

	if got := c.Status(); got != "gave_up" {
		t.Fatalf("Status() = %q, want gave_up", got)
	}
	var waited []int64
	for _, line := range strings.Split(strings.TrimSpace(logs.String()), "\n") {
		var rec map[string]any
		if err := json.Unmarshal([]byte(line), &rec); err != nil {
			t.Fatalf("log line is not JSON: %s", line)
		}
		state, _ := rec["egress_state"].(string)
		if state == "" {
			t.Fatalf("log line lacks egress_state: %s", line)
		}
		for _, k := range []string{"egress_attempts", "egress_waited_ms", "egress_give_up_after_ms"} {
			if _, ok := rec[k].(float64); !ok {
				t.Errorf("%s is not a number: %s", k, line)
			}
		}
		if rec["egress_targets"] != "203.0.113.1:443" || rec["egress_give_up_after_ms"] != float64(35000) {
			t.Errorf("unexpected targets or deadline: %s", line)
		}
		if state == "pending" && rec["egress_attempts"].(float64) > 0 {
			if rec["egress_last_error"] != "connection timed out" {
				t.Errorf("progress log lacks the last error: %s", line)
			}
			waited = append(waited, int64(rec["egress_waited_ms"].(float64)))
		}
		if state == "gave_up" && rec["level"] != "warn" {
			t.Errorf("giving up is not a warning: %s", line)
		}
	}
	if want := []int64{10000, 20000, 30000}; fmt.Sprint(waited) != fmt.Sprint(want) {
		t.Fatalf("progress logs at %v ms, want %v; logs:\n%s", waited, want, logs.String())
	}
}

// A check that stalls for several progress intervals logs once when it
// resumes, not on every retry until it has caught up.
func TestEgressLogsOnceAfterAStall(t *testing.T) {
	var logs bytes.Buffer
	c := NewEgressCheck([]string{"203.0.113.1:443"}, 60*time.Second, zerolog.New(&logs))
	c.dial = func(context.Context, string, string) (net.Conn, error) {
		return nil, errors.New("connection timed out")
	}
	now := time.Unix(0, 0)
	c.now = func() time.Time { return now }
	retries := 0
	c.after = func(d time.Duration) <-chan time.Time {
		retries++
		if retries == 5 {
			d = 40 * time.Second // the process was descheduled
		}
		now = now.Add(d)
		ch := make(chan time.Time, 1)
		ch <- now
		return ch
	}
	c.Run(context.Background())

	var waited []int64
	for _, line := range strings.Split(strings.TrimSpace(logs.String()), "\n") {
		var rec map[string]any
		if err := json.Unmarshal([]byte(line), &rec); err != nil {
			t.Fatalf("log line is not JSON: %s", line)
		}
		if rec["egress_state"] == "pending" && rec["egress_attempts"].(float64) > 0 {
			waited = append(waited, int64(rec["egress_waited_ms"].(float64)))
		}
	}
	// 4s, then a 40s stall: 44s, then every 10s from there.
	if want := []int64{44000, 54000}; fmt.Sprint(waited) != fmt.Sprint(want) {
		t.Fatalf("progress logs at %v ms, want %v; logs:\n%s", waited, want, logs.String())
	}
}
