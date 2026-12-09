package sdkcore

/*
#include "encore_sdk_core.h"
*/
import "C"

import (
	"context"
	"encoding/json/v2"
	"errors"
	"fmt"
	"os"
	"os/signal"
	"reflect"
	goruntime "runtime"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"

	"sdk.encore.dev/v2/appruntime/shared/drain"
)

// The graceful shutdown is the core's: its deadline, draining Pub/Sub,
// closing the infrastructure, flushing telemetry, and the outcome. Go
// receives the signals, since a handler the core installed would contend
// with the Go runtime's, drains the app's own work in between, and decides
// who exits the process: the app, once it has called Finish, else Go once
// the shutdown is complete.

// ShutdownPhase is how far the shutdown has come.
type ShutdownPhase int32

const (
	ShutdownPhaseNotStarted ShutdownPhase = iota
	// ShutdownPhaseStarted: Pub/Sub has stopped fetching; the app's drains and
	// the Pub/Sub handlers in flight are draining.
	ShutdownPhaseStarted
	// ShutdownPhaseCleanup: draining is over, or its time is: the infrastructure
	// is being closed.
	ShutdownPhaseCleanup
	// ShutdownPhaseCompleted: cleanup is done; the outcome is known.
	ShutdownPhaseCompleted
)

// ShutdownResult is the outcome of a shutdown.
type ShutdownResult int

const (
	ShutdownSuccess ShutdownResult = iota
	ShutdownTimeout
	ShutdownFailed
)

// Code is the exit code for the outcome: 0 for success, else 1.
func (r ShutdownResult) Code() int {
	if r == ShutdownSuccess {
		return 0
	}
	return 1
}

// errDrainOver is the cause DrainContext is canceled with.
var errDrainOver = errors.New("encore: the shutdown's time to drain is over")

var shutdown = newShutdownState()

type shutdownState struct {
	phase atomic.Int32
	// finishing is set by Finish: the process's exit is the app's.
	finishing atomic.Bool

	beginOnce sync.Once
	// started, cleanup and completed are closed as the shutdown reaches
	// each phase.
	started, cleanup, completed chan struct{}
	// result is the outcome, set before completed is closed.
	result ShutdownResult

	drainCtx    context.Context
	cancelDrain context.CancelCauseFunc

	// signals is where Go's signal handling delivers SIGTERM and SIGINT to
	// the shutdown, or nil while it does not. ignoreSignals is set by
	// IgnoreShutdownSignals. Both are guarded by signalsMu.
	signalsMu     sync.Mutex
	signals       chan os.Signal
	ignoreSignals bool
}

func newShutdownState() *shutdownState {
	ctx, cancel := context.WithCancelCause(context.Background())
	return &shutdownState{
		started:     make(chan struct{}),
		cleanup:     make(chan struct{}),
		completed:   make(chan struct{}),
		drainCtx:    ctx,
		cancelDrain: cancel,
	}
}

var (
	cleanupMu  sync.Mutex
	cleanupFns []func()
)

// OnShutdownCleanup registers fn to run once the shutdown reaches cleanup:
// the app and the Pub/Sub handlers have drained, or the deadline passed. For
// Go-side infrastructure clients, such as connection pools, to close as the
// core closes its own.
func OnShutdownCleanup(fn func()) {
	cleanupMu.Lock()
	defer cleanupMu.Unlock()
	cleanupFns = append(cleanupFns, fn)
}

// ShutdownStarted returns a channel closed when the shutdown begins.
func ShutdownStarted() <-chan struct{} { return shutdown.started }

// ShutdownCleanup returns a channel closed when draining is over and the
// infrastructure is being closed.
func ShutdownCleanup() <-chan struct{} { return shutdown.cleanup }

// ShutdownDrainContext is canceled when the shutdown's time to drain is over:
// when cleanup begins, which is at the deadline, on ForceShutdownCleanup, or
// once everything has drained. Pub/Sub handlers run with it.
func ShutdownDrainContext() context.Context { return shutdown.drainCtx }

// CurrentShutdownPhase reports how far the shutdown has come.
func CurrentShutdownPhase() ShutdownPhase { return ShutdownPhase(shutdown.phase.Load()) }

// BeginShutdown begins the graceful shutdown, logging why. Only the first
// call, by the app or a signal, has an effect. The shutdown is cooperative if
// the app has registered drains: cleanup waits for them, or the deadline.
func BeginShutdown(reason string) {
	rt := Get()
	shutdown.beginOnce.Do(func() { rt.beginShutdown(reason) })
}

// ForceShutdownCleanup stops waiting for what is still draining and proceeds
// to cleanup. It does nothing before the shutdown has begun.
func ForceShutdownCleanup() {
	if CurrentShutdownPhase() == ShutdownPhaseNotStarted {
		return
	}
	var cErr *C.char
	if C.encore_shutdown_force_cleanup(Get().h, &cErr) != C.ENCORE_OK {
		Log(LogError, "sdk.encore.dev/v2/shutdown", "cannot force the shutdown cleanup", map[string]any{"exception.message": goErr(cErr).Error()})
	}
}

// WaitShutdown blocks until the shutdown is complete, and returns its
// outcome. It begins nothing.
func WaitShutdown() ShutdownResult {
	<-shutdown.completed
	return shutdown.result
}

// FinishShutdown begins the shutdown if nothing has, waits for it to
// complete, and returns its outcome. From then on, the process's exit is
// the caller's: Go no longer exits once the shutdown completes.
func FinishShutdown() ShutdownResult {
	shutdown.finishing.Store(true)
	BeginShutdown("the app finished")
	return WaitShutdown()
}

// LeaveExitToApp makes the process's exit the app's from now on, as
// FinishShutdown does, without beginning the shutdown: Go no longer exits
// once the shutdown completes. For what serves until the shutdown completes
// and returns then, as encore.Run does.
func LeaveExitToApp() {
	shutdown.finishing.Store(true)
}

// IgnoreShutdownSignals stops Go's signal handling from beginning the
// shutdown: the app handles SIGTERM and SIGINT itself, and begins it with
// BeginShutdown. A signal no handler of the app's takes has its default
// effect again, ending the process.
func IgnoreShutdownSignals() {
	shutdown.signalsMu.Lock()
	defer shutdown.signalsMu.Unlock()
	shutdown.ignoreSignals = true
	if shutdown.signals != nil {
		signal.Stop(shutdown.signals)
		shutdown.signals = nil
	}
}

// WatchShutdownSignals begins the shutdown on SIGTERM or SIGINT, and forces
// its cleanup on a second one, unless this is a test environment, where the
// default handling stands, or the app handles the signals itself. On Windows
// the daemon's stop request counts as SIGINT, as Ctrl-Break does.
// Subsequent calls are no-ops.
func WatchShutdownSignals() {
	rt := Get()
	watchShutdownSignals(rt)
}

func watchShutdownSignals(rt *Runtime) {
	if isTestEnvironment(rt) {
		return
	}
	// The flag is read under the lock: read before it, an
	// IgnoreShutdownSignals in between would find no handling to stop, and
	// this would install it after.
	shutdown.signalsMu.Lock()
	defer shutdown.signalsMu.Unlock()
	if shutdown.ignoreSignals || shutdown.signals != nil {
		return
	}
	sig := make(chan os.Signal, 2)
	shutdown.signals = sig
	signal.Notify(sig, syscall.SIGTERM, syscall.SIGINT)
	go func() {
		first := true
		for s := range sig {
			if first {
				first = false
				shutdown.beginOnce.Do(func() { rt.beginShutdown(s.String()) })
				continue
			}
			Log(LogWarn, "sdk.encore.dev/v2/shutdown", "second shutdown signal; no longer waiting for draining", map[string]any{"signal": s.String()})
			ForceShutdownCleanup()
		}
	}()
	watchStopRequest()
}

// isTestEnvironment reports whether the runtime config says this is a test
// environment.
func isTestEnvironment(rt *Runtime) bool {
	data, err := rt.appMetaJSON()
	if err != nil {
		return false
	}
	var meta struct {
		Environment struct {
			Type string `json:"type"`
		} `json:"environment"`
	}
	return json.Unmarshal(data, &meta) == nil && meta.Environment.Type == "test"
}

// beginShutdown begins the shutdown in the core and follows it through its
// phases. It returns once the shutdown has begun.
func (rt *Runtime) beginShutdown(reason string) {
	Log(LogInfo, "sdk.encore.dev/v2/shutdown", "graceful shutdown begun", map[string]any{"reason": reason})
	drains := drain.All()
	var cErr *C.char
	if C.encore_shutdown_begin(rt.h, C.bool(len(drains) > 0), &cErr) != C.ENCORE_OK {
		Log(LogError, "sdk.encore.dev/v2/shutdown", "cannot begin the shutdown", map[string]any{"exception.message": goErr(cErr).Error()})
		shutdown.complete(ShutdownFailed)
		return
	}
	shutdown.phase.Store(int32(ShutdownPhaseStarted))
	close(shutdown.started)

	// The drains have until cleanup begins; any still running then are not
	// waited for. Their return tells the core the app has drained.
	if len(drains) > 0 {
		go func() {
			runDrains(shutdown.drainCtx, drains)
			C.encore_shutdown_mark_application_drained(rt.h)
		}()
	}
	go rt.followShutdown()
}

// followShutdown waits for the core's cleanup and completion, and exits the
// process at the end unless the app will.
func (rt *Runtime) followShutdown() {
	if err := rt.waitShutdown(C.ENCORE_SHUTDOWN_CLEANUP, nil); err != nil {
		Log(LogError, "sdk.encore.dev/v2/shutdown", "cannot wait for the shutdown cleanup", map[string]any{"exception.message": err.Error()})
	}
	shutdown.cancelDrain(errDrainOver)
	shutdown.phase.Store(int32(ShutdownPhaseCleanup))
	close(shutdown.cleanup)
	runCleanup()

	result := ShutdownFailed
	if err := rt.waitShutdown(C.ENCORE_SHUTDOWN_COMPLETED, nil); err != nil {
		Log(LogError, "sdk.encore.dev/v2/shutdown", "cannot wait for the shutdown to complete", map[string]any{"exception.message": err.Error()})
	} else {
		switch C.encore_shutdown_result(rt.h) {
		case C.ENCORE_SHUTDOWN_RESULT_SUCCESS:
			result = ShutdownSuccess
		case C.ENCORE_SHUTDOWN_RESULT_TIMEOUT:
			result = ShutdownTimeout
		}
	}
	shutdown.complete(result)
	if !shutdown.finishing.Load() {
		os.Exit(result.Code())
	}
}

// complete records the outcome and closes what has not been closed.
func (s *shutdownState) complete(result ShutdownResult) {
	s.result = result
	s.cancelDrain(errDrainOver)
	for _, ch := range []chan struct{}{s.started, s.cleanup} {
		select {
		case <-ch:
		default:
			close(ch)
		}
	}
	s.phase.Store(int32(ShutdownPhaseCompleted))
	close(s.completed)
}

func (rt *Runtime) waitShutdown(phase C.uint8_t, code *C.int) error {
	var cErr *C.char
	if C.encore_shutdown_wait(rt.h, phase, code, &cErr) != C.ENCORE_OK {
		return goErr(cErr)
	}
	return nil
}

// runDrains runs the app's drains concurrently, returning once they all have
// or ctx is done.
func runDrains(ctx context.Context, drains []drain.Func) {
	if len(drains) == 0 {
		return
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		var wg sync.WaitGroup
		for _, fn := range drains {
			wg.Go(func() { runDrain(ctx, fn) })
		}
		wg.Wait()
	}()
	select {
	case <-done:
	case <-ctx.Done():
		Log(LogWarn, "sdk.encore.dev/v2/shutdown", "shutdown drains did not return in time; closing infrastructure", nil)
	}
}

func runDrain(ctx context.Context, fn drain.Func) {
	name := functionName(fn)
	defer logPanic("drain", name)
	if err := fn(ctx); err != nil {
		Log(LogError, "sdk.encore.dev/v2/shutdown", "shutdown drain returned an error", map[string]any{
			"drain":             name,
			"exception.message": err.Error(),
		})
	}
}

// runCleanup runs the cleanup functions concurrently, returning once they
// all have. One that panics is logged, so that the core still closes the
// infrastructure and flushes telemetry.
func runCleanup() {
	cleanupMu.Lock()
	fns := cleanupFns
	cleanupMu.Unlock()
	var wg sync.WaitGroup
	for _, fn := range fns {
		wg.Go(func() {
			defer logPanic("cleanup", functionName(fn))
			fn()
		})
	}
	wg.Wait()
}

// logPanic, deferred, recovers a panic in the shutdown's kind of function
// named name, and logs it.
func logPanic(kind, name string) {
	if r := recover(); r != nil {
		Log(LogError, "sdk.encore.dev/v2/shutdown", "shutdown "+kind+" panicked", map[string]any{
			kind:                name,
			"exception.message": fmt.Sprint(r),
		})
	}
}

func functionName(fn any) (name string) {
	defer func() {
		if r := recover(); r != nil && name == "" {
			name = fmt.Sprintf("<panic getting function name: %v>", r)
		}
	}()
	return strings.TrimSuffix(goruntime.FuncForPC(reflect.ValueOf(fn).Pointer()).Name(), "-fm")
}
