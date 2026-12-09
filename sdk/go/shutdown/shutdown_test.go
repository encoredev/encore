package shutdown

import (
	"bufio"
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/signal"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/encoreenv"
	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/internal/teststop"
)

// Each test runs its scenario in a child process of the test binary, since
// a shutdown ends the process. The child is told its scenario, and the
// shutdown deadline to run it with, in these variables.
const (
	childEnv = "SHUTDOWN_TEST_CHILD"
	totalEnv = "SHUTDOWN_TEST_TOTAL"
	// outsideEnv runs the child without a runtime config: outside Encore.
	outsideEnv = "SHUTDOWN_TEST_OUTSIDE"
)

type obj = testruntime.Object

func TestMain(m *testing.M) {
	if os.Getenv(outsideEnv) == "" {
		total := os.Getenv(totalEnv)
		if total == "" {
			total = "5s"
		}
		value := testruntime.Set(obj{
			"environment": obj{
				"app_id": "test-app", "app_slug": "test-app", "env_id": "test-env", "env_name": "dev",
				// Not "test", under which Encore leaves the signals alone.
				"env_type": "development", "cloud": "local",
			},
			"deployment": obj{
				"deploy_id":         "test-deploy",
				"hosted_services":   []obj{{"name": "svc"}},
				"graceful_shutdown": obj{"total": total},
			},
		})
		// encoreenv read the environment as the package initialized.
		encoreenv.Set("ENCORE_RUNTIME_CONFIG", value)
	}
	os.Exit(m.Run())
}

// say writes a line for the parent to read.
func say(format string, args ...any) { fmt.Fprintf(os.Stdout, format+"\n", args...) }

// child is a child process running one test's scenario.
type child struct {
	t      *testing.T
	cmd    *exec.Cmd
	out    *bufio.Reader
	stderr lockedBuffer
}

// lockedBuffer is a buffer the child's stderr is copied into while the test
// may read it.
type lockedBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (b *lockedBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.Write(p)
}

func (b *lockedBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.String()
}

// startChild runs the calling test in a child process, with env added.
func startChild(t *testing.T, env ...string) *child {
	t.Helper()
	cmd := teststop.Command(os.Args[0], "-test.run=^"+t.Name()+"$")
	for _, kv := range os.Environ() {
		// The child's TestMain sets its own config.
		if !strings.HasPrefix(kv, "ENCORE_RUNTIME_CONFIG=") {
			cmd.Env = append(cmd.Env, kv)
		}
	}
	cmd.Env = append(cmd.Env, append([]string{childEnv + "=1"}, env...)...)
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	c := &child{t: t, cmd: cmd, out: bufio.NewReader(stdout)}
	cmd.Stderr = &c.stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = cmd.Process.Kill() })
	return c
}

// expect reads the child's next line, failing unless it is want.
func (c *child) expect(want string) {
	c.t.Helper()
	line, err := c.out.ReadString('\n')
	if strings.TrimSuffix(line, "\n") != want {
		c.t.Fatalf("child said %q (%v), want %q; stderr:\n%s", line, err, want, c.stderr.String())
	}
}

// signal sends the child SIGTERM; on Windows, Ctrl-Break.
func (c *child) signal() {
	c.t.Helper()
	if err := teststop.Signal(c.cmd.Process); err != nil {
		c.t.Fatal(err)
	}
}

// exit waits for the child to exit, returning its remaining output and exit
// code; within 20s, or the test fails.
func (c *child) exit() (string, int) {
	c.t.Helper()
	rest, _ := io.ReadAll(c.out)
	done := make(chan error, 1)
	go func() { done <- c.cmd.Wait() }()
	select {
	case err := <-done:
		var exitErr *exec.ExitError
		if errors.As(err, &exitErr) {
			return string(rest), exitErr.ExitCode()
		} else if err != nil {
			c.t.Fatal(err)
		}
		return string(rest), 0
	case <-time.After(20 * time.Second):
		c.t.Fatalf("child did not exit; stderr:\n%s", c.stderr.String())
		return "", 0
	}
}

func inChild() bool { return os.Getenv(childEnv) != "" }

// holdExitUntil keeps Encore from exiting the child, once the shutdown is
// complete, until said is closed: for a line the child says after the
// shutdown has begun, where nothing the app does keeps the exit. Encore exits
// a process whose main hasn't called Finish as soon as the shutdown
// completes, and doesn't wait for a drain whose time is over; cleanup, which
// comes before, waits for what is registered for it.
func holdExitUntil(said <-chan struct{}) {
	sdkcore.OnShutdownCleanup(func() { <-said })
}

// Finish begins the shutdown, waits for the drain, which runs before
// cleanup, and returns the outcome for the app to exit with.
func TestFinishWaitsForTheDrainsAndReturnsTheOutcome(t *testing.T) {
	if inChild() {
		OnShutdown(func(ctx context.Context) error {
			time.Sleep(200 * time.Millisecond)
			say("drained")
			return nil
		})
		saidCleanup := make(chan struct{})
		go func() {
			<-Cleanup()
			say("cleanup")
			close(saidCleanup)
		}()
		r := Finish()
		// Finish doesn't wait for what Cleanup wakes: said as it wakes, it
		// could come after the result.
		<-saidCleanup
		say("result %v, phase %d", r, CurrentPhase())
		os.Exit(7 + r.Code())
	}
	c := startChild(t)
	c.expect("drained")
	c.expect("cleanup")
	c.expect(fmt.Sprintf("result success, phase %d", PhaseCompleted))
	if _, code := c.exit(); code != 7 {
		t.Errorf("exit code %d, want the app's 7", code)
	}
}

// On a signal, Encore drains and exits by itself when main never finishes,
// as when it blocks forever.
func TestASignalWithoutFinishIsExitedByEncore(t *testing.T) {
	if inChild() {
		OnShutdown(func(ctx context.Context) error {
			say("drained")
			return nil
		})
		say("ready")
		select {}
	}
	c := startChild(t)
	c.expect("ready")
	c.signal()
	if rest, code := c.exit(); code != 0 || rest != "drained\n" {
		t.Errorf("exit code %d, output %q", code, rest)
	}
}

// Once main calls Finish, the exit is the app's, even when a signal began
// the shutdown.
func TestFinishAfterASignalLeavesTheExitToTheApp(t *testing.T) {
	if inChild() {
		OnShutdown(func(ctx context.Context) error {
			time.Sleep(300 * time.Millisecond)
			return nil
		})
		say("ready")
		<-Started()
		r := Finish()
		say("result %v", r)
		os.Exit(7)
	}
	c := startChild(t)
	c.expect("ready")
	c.signal()
	if rest, code := c.exit(); code != 7 || rest != "result success\n" {
		t.Errorf("exit code %d, output %q, want the app's 7 after it", code, rest)
	}
}

// A drain still running at the deadline sees DrainContext canceled, is not
// waited for, and the outcome is a timeout.
func TestADrainPastTheDeadlineTimesOut(t *testing.T) {
	if inChild() {
		canceled := make(chan error, 1)
		OnShutdown(func(ctx context.Context) error {
			<-ctx.Done()
			canceled <- context.Cause(ctx)
			select {} // Never returns.
		})
		start := time.Now()
		r := Finish()
		ms := time.Since(start).Milliseconds()
		// Finish doesn't wait for the drain to see its context canceled: said
		// as it sees it, it could come after the result, or not before exit.
		say("drain canceled: %v", <-canceled)
		say("result %v", r)
		say("%d", ms)
		os.Exit(r.Code())
	}
	c := startChild(t, totalEnv+"=1s")
	c.expect("drain canceled: encore: the shutdown's time to drain is over")
	c.expect("result timeout")
	rest, code := c.exit()
	if code != 1 {
		t.Errorf("exit code %d, want 1", code)
	}
	// Ended by the deadline, not by the drain, which never returns.
	if ms, err := strconv.Atoi(strings.TrimSpace(rest)); err != nil || ms < 900 || ms > 5000 {
		t.Errorf("Finish took %q ms, want about the 1s deadline", rest)
	}
}

// A second signal stops the waiting for draining, long before the deadline.
func TestASecondSignalForcesCleanup(t *testing.T) {
	if inChild() {
		said := make(chan struct{})
		holdExitUntil(said)
		OnShutdown(func(ctx context.Context) error {
			say("draining")
			<-ctx.Done()
			say("drain canceled")
			close(said)
			return nil
		})
		say("ready")
		select {}
	}
	c := startChild(t, totalEnv+"=60s")
	c.expect("ready")
	start := time.Now()
	c.signal()
	c.expect("draining")
	c.signal()
	c.expect("drain canceled")
	if _, code := c.exit(); code != 0 {
		t.Errorf("exit code %d, want 0: forcing cleanup is no timeout", code)
	}
	if took := time.Since(start); took > 10*time.Second {
		t.Errorf("took %v, as if waiting for the deadline", took)
	}
}

// With IgnoreSignals, a signal is the app's: the shutdown begins when the
// app says so.
func TestIgnoreSignalsLeavesThemToTheApp(t *testing.T) {
	if inChild() {
		IgnoreSignals()
		sig := make(chan os.Signal, 1)
		// On Windows the signal is Ctrl-Break, which Go delivers as
		// os.Interrupt.
		signal.Notify(sig, syscall.SIGTERM, os.Interrupt)
		OnShutdown(func(ctx context.Context) error { return nil })
		say("ready")
		<-sig
		// Give a shutdown begun by Encore the time to show.
		time.Sleep(200 * time.Millisecond)
		say("signal is the app's; phase %d", CurrentPhase())
		Begin(errors.New("the app's own grace period is over"))
		os.Exit(Finish().Code())
	}
	c := startChild(t)
	c.expect("ready")
	c.signal()
	c.expect(fmt.Sprintf("signal is the app's; phase %d", PhaseNotStarted))
	if _, code := c.exit(); code != 0 {
		t.Errorf("exit code %d", code)
	}
}

// Begin starts the shutdown without a signal.
func TestBeginWithoutASignal(t *testing.T) {
	if inChild() {
		said := make(chan struct{})
		holdExitUntil(said)
		Begin(errors.New("the server failed"))
		<-Started()
		say("started")
		close(said)
		os.Exit(Finish().Code())
	}
	c := startChild(t)
	c.expect("started")
	if _, code := c.exit(); code != 0 {
		t.Errorf("exit code %d", code)
	}
}

// A panic in main still finishes the shutdown, and is printed.
func TestExitHandlesAPanic(t *testing.T) {
	if inChild() {
		defer Exit()
		OnShutdown(func(ctx context.Context) error {
			say("drained")
			return nil
		})
		panic("boom")
	}
	c := startChild(t)
	rest, code := c.exit()
	if code != 2 || rest != "drained\n" {
		t.Errorf("exit code %d, output %q, want 2 after draining", code, rest)
	}
	if !strings.Contains(c.stderr.String(), "panic: boom") || !strings.Contains(c.stderr.String(), "TestExitHandlesAPanic") {
		t.Errorf("stderr lacks the panic and its stack:\n%s", c.stderr.String())
	}
}

// Outside Encore there is no shutdown: Finish runs the drains and reports
// success, and nothing waits.
func TestOutsideEncore(t *testing.T) {
	if inChild() {
		OnShutdown(func(ctx context.Context) error {
			say("drained")
			return nil
		})
		select {
		case <-Started():
			say("started outside Encore")
		default:
		}
		say("wait %v, finish %v, phase %d", Wait(), Finish(), CurrentPhase())
		os.Exit(0)
	}
	c := startChild(t, outsideEnv+"=1")
	c.expect("drained")
	c.expect(fmt.Sprintf("wait success, finish success, phase %d", PhaseNotStarted))
	c.exit()
}
