// Package sdkcore links the Encore SDK core Rust library (crates/encore_sdk_core)
// over its C ABI and exposes its infrastructure integrations — secrets, SQL,
// Pub/Sub, object storage, and metrics — to the Go SDK. It is the single
// implementation behind those resources; cgo is required.
//
// The library is linked statically, from the static archive in the module
// sdk.encore.dev/runtime/<goos>-<goarch>/v2, which
// link_module_<goos>_<goarch>.go imports for the platform being built. A
// plain `go build` of the published SDK downloads it like any other
// dependency, so a program builds with nothing but the Go toolchain and a C
// compiler. A build of Encore that is no release, whose runtime modules
// aren't published, replaces them with the directories under sdk/go/runtime,
// where `cargo xtask build-go-runtime` stages the host's archive.
//
// The archive is the core's gateway variant, libencore_sdk_core_gateway,
// which holds the Gateway Core besides everything the plain library does.
// Every program links it, gateway or not: one module per platform halves
// what `go mod tidy` downloads, at about 0.1 MiB more in a service's binary,
// as the linker leaves out the Gateway Core a service never calls. A gateway
// program — a service hosting a gateway, built with the `encore_gateway`
// tag — calls the functions only it has, in gateway.go.
//
// Each needs the C headers in `include/`, which `cargo xtask build-go-runtime`
// copies in, and a release publishes inside the module.
//
// This file holds only the C declarations shared by every mode.
//
// See crates/encore_sdk_core/FFI.md for the integration guide and the
// ABI/ownership conventions mirrored here.
package sdkcore

/*
#include <stdlib.h>
#include "encore_sdk_core.h"
*/
import "C"

import (
	"errors"
	"log"
	"os"
	"sync"
	"testing"
	"unsafe"
)

// Runtime is a handle to an initialized Encore runtime in the Rust core. It is
// reference-counted and thread-safe on the Rust side; the Go wrapper is a thin,
// immutable pointer holder.
type Runtime struct {
	h *C.EncoreRuntime
}

var (
	initOnce sync.Once
	runtime  *Runtime
	// initErr is why the runtime failed to initialize, if it did.
	initErr error

	readyMu    sync.Mutex
	readyFuncs []func()
	readyRun   bool
)

// OnRuntimeReady registers fn to run once the core runtime exists, or runs it
// immediately if it already does.
//
// This exists so that process-wide wiring — a meter provider, say — can be
// declared at package init without *booting* the core there. Booting at init
// would make merely importing a package fatal outside an Encore process (the
// core requires a runtime config), and it would tie the core's lifetime to the
// import graph rather than to first use.
func OnRuntimeReady(fn func()) {
	readyMu.Lock()
	if readyRun {
		readyMu.Unlock()
		fn()
		return
	}
	readyFuncs = append(readyFuncs, fn)
	readyMu.Unlock()
}

// runReadyHooks runs the registered hooks exactly once. It marks itself done
// before invoking them so that a hook calling Get() — which most will, to reach
// the runtime they are wiring — re-enters harmlessly instead of deadlocking.
func runReadyHooks() {
	readyMu.Lock()
	if readyRun {
		readyMu.Unlock()
		return
	}
	readyRun = true
	fns := readyFuncs
	readyFuncs = nil
	readyMu.Unlock()

	for _, fn := range fns {
		fn()
	}
}

// Get returns the process-wide runtime handle, creating it on first use from the
// ambient Encore environment (the same ENCORE_RUNTIME_CONFIG / ENCORE_APP_META /
// … variables the first-party runtimes read). The core is a hard requirement, so
// a failure to initialize is fatal — there is no fallback.
//
// In a test binary (go test's) the core is told so: it is then in test mode
// without `encore test`, unless the environment says otherwise, and the
// app's .env values are set for the names the process lacks, as `encore
// test` would have.
func Get() *Runtime {
	if !Available() {
		log.Fatalf("encore: failed to initialize the SDK runtime: %s", initErr)
	}
	return runtime
}

// Available reports whether the process has a runtime, creating it on first
// use as [Get] does. It is for what can do without one: where Get would be
// fatal it is false, and Get stays fatal.
func Available() bool {
	initOnce.Do(func() {
		var cErr *C.char
		var h *C.EncoreRuntime
		if testing.Testing() {
			h = C.encore_runtime_new_for_test_runner(&cErr)
		} else {
			h = C.encore_runtime_new_from_env(&cErr)
		}
		if h == nil {
			initErr = goErr(cErr)
			return
		}
		runtime = &Runtime{h: h}
		if testing.Testing() {
			setTestDotenv(runtime)
		}
	})
	if runtime == nil {
		return false
	}
	runReadyHooks()
	return true
}

// setTestDotenv sets what the app's .env files set for a test process, for
// each name the environment lacks. Outside test mode there is none.
func setTestDotenv(rt *Runtime) {
	pairs, err := testDotenv(rt)
	if err != nil {
		log.Printf("encore: cannot read the app's .env values for the test: %v", err)
		return
	}
	for _, kv := range pairs {
		if _, ok := os.LookupEnv(kv[0]); !ok {
			os.Setenv(kv[0], kv[1])
		}
	}
}

// ---------------------------------------------------------------------------
// Conversion helpers shared across the resource wrappers. They mirror the
// ownership rules in FFI.md: everything the library returns is owned by us and
// released with the matching free function.
// ---------------------------------------------------------------------------

// goErr consumes an owned out_err C string (if any), frees it, and returns it as
// a Go error. It never returns nil for a failed call: a missing message yields a
// generic error so callers can always rely on a non-nil error on failure.
func goErr(cErr *C.char) error {
	if cErr == nil {
		return errors.New("encore: native call failed without an error message")
	}
	defer C.encore_string_free(cErr)
	return errors.New(C.GoString(cErr))
}

// bufBytes copies an owned EncoreBuf into Go memory and frees the C buffer.
func bufBytes(b C.EncoreBuf) []byte {
	defer C.encore_buf_free(b)
	if b.data == nil || b.len == 0 {
		return nil
	}
	return C.GoBytes(unsafe.Pointer(b.data), C.int(b.len))
}

// goStringFree copies an owned C string into Go memory and frees it. A nil input
// yields the empty string.
func goStringFree(s *C.char) string {
	if s == nil {
		return ""
	}
	defer C.encore_string_free(s)
	return C.GoString(s)
}

// cString allocates a NUL-terminated C copy of s; free it with C.free via the
// returned closure.
func cString(s string) (*C.char, func()) {
	p := C.CString(s)
	return p, func() { C.free(unsafe.Pointer(p)) }
}
