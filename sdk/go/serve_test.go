package encore_test

import (
	"bufio"
	"bytes"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	encore "sdk.encore.dev/v2"
	"sdk.encore.dev/v2/appruntime/shared/encoreenv"
	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/internal/teststop"
	"sdk.encore.dev/v2/shutdown"
)

// Each test runs Serve or Run in a child process of the test binary, as a
// service's main would, since they serve until the shutdown, on the address
// the parent gives it in ENCORE_LISTEN_ADDR.
const childEnv = "SERVE_TEST_CHILD"

type obj = testruntime.Object

func TestMain(m *testing.M) {
	value := testruntime.Set(obj{
		"environment": obj{
			"app_id": "test-app", "app_slug": "test-app", "env_id": "test-env", "env_name": "dev",
			// Not "test", under which Encore leaves the signals alone.
			"env_type": "development", "cloud": "local",
		},
		"deployment": obj{
			"deploy_id":         "test-deploy",
			"hosted_services":   []obj{{"name": "svc"}},
			"graceful_shutdown": obj{"total": "5s"},
		},
	})
	// encoreenv read the environment as the package initialized.
	encoreenv.Set("ENCORE_RUNTIME_CONFIG", value)
	os.Exit(m.Run())
}

func inChild() bool { return os.Getenv(childEnv) != "" }

// say writes a line for the parent to read.
func say(format string, args ...any) { fmt.Fprintf(os.Stdout, format+"\n", args...) }

type child struct {
	t      *testing.T
	cmd    *exec.Cmd
	out    *bufio.Reader
	stderr lockedBuffer
}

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

// startChild runs the calling test in a child process listening on addr.
func startChild(t *testing.T, addr string) *child {
	t.Helper()
	cmd := teststop.Command(os.Args[0], "-test.run=^"+t.Name()+"$")
	for _, kv := range os.Environ() {
		if !strings.HasPrefix(kv, "ENCORE_RUNTIME_CONFIG=") {
			cmd.Env = append(cmd.Env, kv)
		}
	}
	cmd.Env = append(cmd.Env, childEnv+"=1", "ENCORE_LISTEN_ADDR="+addr)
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

func (c *child) expect(want string) {
	c.t.Helper()
	line, err := c.out.ReadString('\n')
	if strings.TrimSuffix(line, "\n") != want {
		c.t.Fatalf("child said %q (%v), want %q; stderr:\n%s", line, err, want, c.stderr.String())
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

// freeAddr is a loopback address nothing listens on.
func freeAddr(t *testing.T) string {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	return ln.Addr().String()
}

// waitServing waits for the child to serve at base.
func waitServing(t *testing.T, c *child, base string) {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	for {
		resp, err := http.Get(base + "/ready")
		if err == nil {
			resp.Body.Close()
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("the child never served: %v; stderr:\n%s", err, c.stderr.String())
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// readyMux answers /ready, and /slow after saying "request".
func readyMux() *http.ServeMux {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /ready", func(http.ResponseWriter, *http.Request) {})
	mux.HandleFunc("GET /slow", func(w http.ResponseWriter, r *http.Request) {
		say("request")
		time.Sleep(300 * time.Millisecond)
		_, _ = io.WriteString(w, "done")
	})
	return mux
}

// On a signal, Run answers the request in flight, waits for the shutdown
// to complete, and returns nil, leaving the exit to main.
func TestRunAnswersTheRequestsInFlightAndReturns(t *testing.T) {
	if inChild() {
		err := encore.Run(readyMux())
		say("returned %v", err)
		os.Exit(7)
	}
	addr := freeAddr(t)
	c := startChild(t, addr)
	base := "http://" + addr
	waitServing(t, c, base)

	type result struct {
		body string
		err  error
	}
	slow := make(chan result, 1)
	go func() {
		resp, err := http.Get(base + "/slow")
		if err != nil {
			slow <- result{err: err}
			return
		}
		defer resp.Body.Close()
		b, err := io.ReadAll(resp.Body)
		slow <- result{string(b), err}
	}()
	c.expect("request")
	if err := teststop.Signal(c.cmd.Process); err != nil {
		t.Fatal(err)
	}
	if r := <-slow; r.err != nil || r.body != "done" {
		t.Errorf("the request in flight: %q, %v", r.body, r.err)
	}
	if rest, code := c.exit(); code != 7 || rest != "returned <nil>\n" {
		t.Errorf("exit code %d, output %q, want the app's 7 after Run returned; stderr:\n%s", code, rest, c.stderr.String())
	}
}

// Run returns an error at once if it cannot listen.
func TestRunReturnsWhenTheAddressIsTaken(t *testing.T) {
	if inChild() {
		err := encore.Run(http.NotFoundHandler())
		say("returned err: %v", err)
		os.Exit(7)
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	c := startChild(t, ln.Addr().String())
	rest, code := c.exit()
	if code != 7 {
		t.Errorf("exit code %d, want the app's 7", code)
	}
	if !strings.Contains(rest, "encore: Run: listen tcp") {
		t.Errorf("output %q does not contain expected listen error", rest)
	}
}

func TestListenAddr(t *testing.T) {
	t.Setenv("ENCORE_LISTEN_ADDR", "127.0.0.1:4321")
	t.Setenv("PORT", "9000")
	if got := encore.ListenAddr(); got != "127.0.0.1:4321" {
		t.Fatalf("ListenAddr() = %q, want 127.0.0.1:4321", got)
	}

	t.Setenv("ENCORE_LISTEN_ADDR", "")
	if got := encore.ListenAddr(); got != ":9000" {
		t.Fatalf("ListenAddr() = %q, want :9000", got)
	}

	t.Setenv("PORT", "")
	if got := encore.ListenAddr(); got != ":8080" {
		t.Fatalf("ListenAddr() = %q, want :8080", got)
	}
}

// Start does not install OS signal handlers, and WithoutLogging leaves slog's
// default handler unchanged.
func TestStartDoesNotHandleSignalsAndRespectsWithoutLogging(t *testing.T) {
	if inChild() {
		before := fmt.Sprintf("%T", slog.Default().Handler())
		encore.Start(encore.WithoutLogging())
		afterWithout := fmt.Sprintf("%T", slog.Default().Handler())
		if before != afterWithout {
			say("logging changed: %s -> %s", before, afterWithout)
			os.Exit(2)
		}
		encore.Start()
		afterWith := fmt.Sprintf("%T", slog.Default().Handler())
		if before == afterWith {
			say("logging not installed: %s", afterWith)
			os.Exit(3)
		}

		sig := make(chan os.Signal, 1)
		signal.Notify(sig, syscall.SIGTERM, os.Interrupt)
		say("ready")
		<-sig
		time.Sleep(200 * time.Millisecond)
		say("phase %d", shutdown.CurrentPhase())
		os.Exit(shutdown.Finish().Code())
	}
	c := startChild(t, freeAddr(t))
	c.expect("ready")
	if err := teststop.Signal(c.cmd.Process); err != nil {
		t.Fatal(err)
	}
	c.expect(fmt.Sprintf("phase %d", shutdown.PhaseNotStarted))
	if _, code := c.exit(); code != 0 {
		t.Errorf("exit code %d; stderr:\n%s", code, c.stderr.String())
	}
}

// Run with WithoutSignals leaves signals to the app and stops when the app
// calls shutdown.Begin.
func TestRunWithoutSignalsLeavesSignalsToApp(t *testing.T) {
	if inChild() {
		sig := make(chan os.Signal, 1)
		signal.Notify(sig, syscall.SIGTERM, os.Interrupt)
		go func() {
			<-sig
			time.Sleep(200 * time.Millisecond)
			say("phase %d", shutdown.CurrentPhase())
			shutdown.Begin(errors.New("app stopping"))
		}()
		err := encore.Run(readyMux(), encore.WithoutSignals())
		say("returned %v", err)
		os.Exit(7)
	}
	addr := freeAddr(t)
	c := startChild(t, addr)
	waitServing(t, c, "http://"+addr)
	if err := teststop.Signal(c.cmd.Process); err != nil {
		t.Fatal(err)
	}
	c.expect(fmt.Sprintf("phase %d", shutdown.PhaseNotStarted))
	if rest, code := c.exit(); code != 7 || rest != "returned <nil>\n" {
		t.Errorf("exit code %d, output %q; stderr:\n%s", code, rest, c.stderr.String())
	}
}

type prepareHandler struct {
	http.Handler
	prepared bool
}

func (p *prepareHandler) EncorePrepare() { p.prepared = true }

// Run invokes EncorePrepare on handlers that implement it before listening.
func TestRunCallsEncorePrepareBeforeListening(t *testing.T) {
	// Use an invalid address so Run fails immediately after EncorePrepare
	// without needing to bind a socket.
	t.Setenv("ENCORE_LISTEN_ADDR", "127.0.0.1:-1")
	h := &prepareHandler{Handler: http.NewServeMux()}
	if err := encore.Run(h); err == nil {
		t.Fatal("expected listen error")
	}
	if !h.prepared {
		t.Error("EncorePrepare was not called before listening")
	}
}
