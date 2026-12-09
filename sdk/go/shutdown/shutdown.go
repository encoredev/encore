// Package shutdown lets an application participate in Encore's graceful
// shutdown while keeping main in control of the process lifecycle.
//
// Shutdown begins on SIGTERM or SIGINT, or when the application calls [Begin].
// Encore stops fetching new Pub/Sub messages and waits for in-flight message
// handlers and any application drain hooks registered with [OnShutdown] to
// finish. It then closes database, cache, and other infrastructure
// connections, flushes metrics and telemetry, and reports the shutdown result.
// A second signal (or a call to [ForceCleanup]) skips the remainder of the
// drain wait and proceeds directly to cleanup.
//
// Register your server's shutdown method with [OnShutdown] and defer [Exit] at
// the start of main:
//
//	func main() {
//		defer shutdown.Exit()
//		srv := &http.Server{Addr: addr, Handler: mux}
//		shutdown.OnShutdown(srv.Shutdown)
//		if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
//			slog.Error("serving failed", "err", err)
//		}
//	}
//
// However main returns, [Exit] initiates shutdown if it has not started yet,
// waits for in-flight requests to drain before closing infrastructure, and
// exits with the shutdown status code. If main blocks indefinitely and never
// reaches [Exit] or [Finish], Encore exits the process once shutdown completes.
//
// For a standard net/http handler, [sdk.encore.dev/v2.Run] handles all of
// this and returns once shutdown completes, leaving process exit to main.
//
// Outside Encore (such as under plain "go run"), no signals are intercepted,
// [Started] and [Cleanup] never close, and [Finish] runs registered drain
// hooks and returns [Success].
package shutdown

import (
	"context"
	"errors"
	"fmt"
	"os"
	"runtime/debug"
	"sync"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/appconf"
	"sdk.encore.dev/v2/appruntime/shared/drain"
)

// Result describes the outcome of a graceful shutdown.
type Result int

const (
	// Success indicates shutdown completed within its deadline.
	Success Result = iota
	// Timeout indicates the deadline expired before draining or cleanup
	// finished. Cleanup still ran to completion.
	Timeout
	// Failed indicates cleanup failed.
	Failed
)

// Code returns the process exit code for r: 0 for [Success], and 1 otherwise.
func (r Result) Code() int {
	if r == Success {
		return 0
	}
	return 1
}

// Err is the outcome as an error: nil for [Success], else [ErrTimeout] or
// [ErrFailed].
func (r Result) Err() error {
	switch r {
	case Success:
		return nil
	case Timeout:
		return ErrTimeout
	default:
		return ErrFailed
	}
}

var (
	// ErrTimeout is [Timeout] as an error.
	ErrTimeout = errors.New("encore: the shutdown did not complete within its deadline")
	// ErrFailed is [Failed] as an error.
	ErrFailed = errors.New("encore: the shutdown's cleanup failed")
)

func (r Result) String() string {
	switch r {
	case Success:
		return "success"
	case Timeout:
		return "timeout"
	default:
		return "failed"
	}
}

// Phase represents the current stage of graceful shutdown.
type Phase int

const (
	// PhaseNotStarted indicates shutdown has not begun.
	PhaseNotStarted Phase = iota
	// PhaseStarted indicates Pub/Sub has stopped fetching new messages and
	// registered drain hooks and in-flight handlers are draining.
	PhaseStarted
	// PhaseCleanup indicates draining has finished or timed out, and
	// infrastructure connections are being closed.
	PhaseCleanup
	// PhaseCompleted indicates cleanup is complete and the shutdown result is
	// known.
	PhaseCompleted
)

// OnShutdown registers a drain function to run when graceful shutdown begins
// (for example, an HTTP server's Shutdown method):
//
//	shutdown.OnShutdown(srv.Shutdown)
//
// Encore waits for all registered drain functions to return before closing
// infrastructure connections, keeping databases and other resources available
// to in-flight requests. Each fn receives [DrainContext], which is canceled
// when the drain deadline expires; Encore then proceeds to cleanup even if fn
// has not returned. Any error returned by fn is logged.
//
// Do not call [Finish], [Exit], or [Wait] inside fn, as they wait for fn
// itself and would deadlock until the drain deadline expires.
func OnShutdown(fn func(ctx context.Context) error) {
	drain.Register(fn)
	if startRuntime() {
		sdkcore.WatchShutdownSignals()
	}
}

// Started returns a channel that is closed when graceful shutdown begins.
func Started() <-chan struct{} {
	if !startRuntime() {
		return never
	}
	sdkcore.WatchShutdownSignals()
	return sdkcore.ShutdownStarted()
}

// Cleanup returns a channel that is closed once draining ends—either because
// all drain hooks and Pub/Sub handlers finished, the drain deadline expired,
// or [ForceCleanup] was called. Encore closes infrastructure connections at
// this point, making it the right time to close your own application clients.
func Cleanup() <-chan struct{} {
	if !startRuntime() {
		return never
	}
	return sdkcore.ShutdownCleanup()
}

// DrainContext returns a context that is canceled when the drain period ends
// (at the same time [Cleanup] closes). It is never canceled before shutdown
// begins. Pass it to drain operations such as http.Server.Shutdown; Pub/Sub
// handlers also receive a context derived from it.
func DrainContext() context.Context {
	if !startRuntime() {
		return context.Background()
	}
	return sdkcore.ShutdownDrainContext()
}

// CurrentPhase returns the current shutdown phase, for example to fail
// readiness checks once shutdown has begun.
func CurrentPhase() Phase {
	if !appconf.UnderEncore() {
		return PhaseNotStarted
	}
	return Phase(sdkcore.CurrentShutdownPhase())
}

// Begin starts graceful shutdown programmatically without waiting for a signal
// (for example, when an HTTP server fails). If reason is non-nil, it is
// logged. Only the first trigger—whether a signal or a call to Begin—has an
// effect.
func Begin(reason error) {
	if !startRuntime() {
		return
	}
	if reason == nil {
		sdkcore.BeginShutdown("the app began it")
	} else {
		sdkcore.BeginShutdown(reason.Error())
	}
}

// ForceCleanup stops waiting for remaining drain hooks and in-flight Pub/Sub
// handlers and moves immediately to infrastructure cleanup. Use this when the
// application cannot wait longer (for instance, ahead of an external
// deadline). Running handlers are not forcibly terminated. A second SIGTERM or
// SIGINT has the same effect. ForceCleanup does nothing if shutdown has not
// started.
func ForceCleanup() {
	if appconf.UnderEncore() {
		sdkcore.ForceShutdownCleanup()
	}
}

// IgnoreSignals stops Encore from triggering graceful shutdown on SIGTERM and
// SIGINT, leaving signal handling to the application. Call [Begin] manually
// when you are ready to shut down (for example, after a custom grace period).
// If you do not install your own signal handler with signal.Notify, SIGTERM
// and SIGINT revert to their default OS behavior and terminate the process
// immediately.
func IgnoreSignals() {
	if appconf.UnderEncore() {
		sdkcore.IgnoreShutdownSignals()
	}
}

// Wait blocks until graceful shutdown finishes and returns the outcome. It
// does not start shutdown or exit the process. Outside Encore, Wait returns
// [Success] immediately.
func Wait() Result {
	if !startRuntime() {
		return Success
	}
	sdkcore.WatchShutdownSignals()
	return Result(sdkcore.WaitShutdown())
}

// Finish starts graceful shutdown if it has not begun, waits for draining and
// cleanup to complete, and returns the outcome. The caller is responsible for
// exiting the process:
//
//	os.Exit(shutdown.Finish().Code())
//
// Consider using [Exit] instead, which also recovers and reports panics.
func Finish() Result {
	if !startRuntime() {
		runDrainsOutsideEncore()
		return Success
	}
	return Result(sdkcore.FinishShutdown())
}

// Exit completes graceful shutdown and exits the process with the resulting
// exit code. Defer it at the start of main so it runs however main terminates:
//
//	func main() {
//		defer shutdown.Exit()
//		// ...
//	}
//
// If main panics, Exit prints the panic and stack trace just as Go would,
// completes graceful shutdown, and exits with status code 2.
func Exit() {
	if r := recover(); r != nil {
		fmt.Fprintf(os.Stderr, "panic: %v\n\n%s", r, debug.Stack())
		Finish()
		os.Exit(2)
	}
	os.Exit(Finish().Code())
}

// startRuntime initializes the Encore runtime (which installs signal handlers)
// and reports whether the process is running under Encore.
func startRuntime() bool {
	if !appconf.UnderEncore() {
		return false
	}
	sdkcore.Get()
	return true
}

// never is a channel that is never closed.
var never = make(chan struct{})

var outsideOnce sync.Once

// runDrainsOutsideEncore runs all registered drain hooks once concurrently
// when Finish is called outside Encore.
func runDrainsOutsideEncore() {
	outsideOnce.Do(func() {
		var wg sync.WaitGroup
		for _, fn := range drain.All() {
			wg.Go(func() { _ = fn(context.Background()) })
		}
		wg.Wait()
	})
}
