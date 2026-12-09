package sdkcore

import (
	"bufio"
	"context"
	"errors"
	"io"
	"os"
	"os/exec"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"sdk.encore.dev/v2/appruntime/shared/drain"
	"sdk.encore.dev/v2/internal/teststop"
)

// captureLogs collects the lines logged with Log until the test ends.
func captureLogs(t *testing.T) func() []LogRecord {
	var mu sync.Mutex
	var lines []LogRecord
	prev := logSink
	logSink = func(r *LogRecord) {
		mu.Lock()
		defer mu.Unlock()
		lines = append(lines, *r)
	}
	t.Cleanup(func() { logSink = prev })
	return func() []LogRecord {
		mu.Lock()
		defer mu.Unlock()
		return lines
	}
}

func TestDrainsRunConcurrentlyAndTheirFailuresAreLogged(t *testing.T) {
	logs := captureLogs(t)
	var ran atomic.Int32
	both := make(chan struct{})
	var once sync.Once
	wait := func(context.Context) error {
		if ran.Add(1) == 2 {
			once.Do(func() { close(both) })
		}
		<-both
		return nil
	}
	runDrains(context.Background(), []drain.Func{
		wait,
		func(ctx context.Context) error { return wait(ctx) },
		func(context.Context) error { return errors.New("boom") },
		func(context.Context) error { panic("bang") },
	})
	if ran.Load() != 2 {
		t.Errorf("%d drains ran, want 2", ran.Load())
	}
	var msgs []string
	for _, l := range logs() {
		msgs = append(msgs, l.Message+" "+string(l.Attrs))
	}
	got := strings.Join(msgs, "\n")
	if !strings.Contains(got, "returned an error") || !strings.Contains(got, "boom") ||
		!strings.Contains(got, "panicked") || !strings.Contains(got, "bang") {
		t.Errorf("logged:\n%s", got)
	}
}

func TestDrainsAreNotWaitedForPastTheirContext(t *testing.T) {
	captureLogs(t)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() {
		runDrains(ctx, []drain.Func{func(context.Context) error {
			select {} // Never returns.
		}})
		close(done)
	}()
	cancel()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("runDrains waited for a drain past its context")
	}
}

// A cleanup function that panics is logged, and the others and the shutdown
// go on.
func TestCleanupPanicsAreLogged(t *testing.T) {
	logs := captureLogs(t)
	cleanupMu.Lock()
	prev := cleanupFns
	cleanupFns = nil
	cleanupMu.Unlock()
	t.Cleanup(func() {
		cleanupMu.Lock()
		defer cleanupMu.Unlock()
		cleanupFns = prev
	})

	var ran atomic.Int32
	OnShutdownCleanup(func() { ran.Add(1) })
	OnShutdownCleanup(func() { panic("bang") })
	OnShutdownCleanup(func() { ran.Add(1) })
	runCleanup()
	if ran.Load() != 2 {
		t.Errorf("%d cleanup functions ran, want 2", ran.Load())
	}
	var msgs []string
	for _, l := range logs() {
		msgs = append(msgs, l.Message)
	}
	if got := strings.Join(msgs, "\n"); got != "shutdown cleanup panicked" {
		t.Errorf("logged:\n%s", got)
	}
}

// TestShutdown runs a shutdown in a child process, since it ends with the
// core's force-exit safety net armed.
func TestShutdown(t *testing.T) {
	if os.Getenv("SDKCORE_SHUTDOWN_CHILD") != "" {
		var cleaned atomic.Bool
		drain.Register(func(ctx context.Context) error {
			os.Stdout.WriteString("drained\n")
			return nil
		})
		OnShutdownCleanup(func() {
			cleaned.Store(true)
			os.Stdout.WriteString("cleaned up\n")
		})
		result := FinishShutdown()
		if !cleaned.Load() {
			os.Exit(3)
		}
		os.Exit(result.Code())
	}

	cmd := exec.Command(os.Args[0], "-test.run=^TestShutdown$")
	cmd.Env = append(os.Environ(), "SDKCORE_SHUTDOWN_CHILD=1")
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("shutdown exited with %v; output:\n%s", err, out)
	}
	if got := string(out); !strings.Contains(got, "drained\ncleaned up\n") {
		t.Errorf("output:\n%s", got)
	}
}

// TestSIGTERMShutsDown sends SIGTERM to a child process running the runtime;
// on Windows, Ctrl-Break.
func TestSIGTERMShutsDown(t *testing.T) {
	if os.Getenv("SDKCORE_SIGTERM_CHILD") != "" {
		drain.Register(func(ctx context.Context) error {
			os.Stdout.WriteString("drained\n")
			return nil
		})
		WatchShutdownSignals()
		os.Stdout.WriteString("ready\n")
		select {}
	}

	cmd := teststop.Command(os.Args[0], "-test.run=^TestSIGTERMShutsDown$")
	cmd.Env = append(os.Environ(), "SDKCORE_SIGTERM_CHILD=1")
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	r := bufio.NewReader(stdout)
	if line, err := r.ReadString('\n'); err != nil || line != "ready\n" {
		t.Fatalf("child said %q, %v", line, err)
	}
	if err := teststop.Signal(cmd.Process); err != nil {
		t.Fatal(err)
	}
	rest, _ := io.ReadAll(r)
	if err := cmd.Wait(); err != nil {
		t.Fatalf("child exited with %v; output:\n%s", err, rest)
	}
	if string(rest) != "drained\n" {
		t.Errorf("output after the signal: %q", rest)
	}
}
