package sdkcore

import "testing"

// TestSetMetricsCollectorLinks guards the callback trampolines.
//
// Their addresses are handed to the core as C function pointers. While the
// trampolines were `static` in a cgo preamble they had internal linkage, so the
// reference only resolved as long as no Go code actually reached the
// registration — the link broke the moment something did.
//
// This test's value is that it *calls* the registration: if the trampolines lose
// external linkage again, the test binary fails to link rather than the first
// app that observes a metric.
func TestSetMetricsCollectorLinks(t *testing.T) {
	if err := (CoreMeters{}).SetCollector(func(Observer) {}); err != nil {
		t.Fatalf("SetCollector: %v", err)
	}
	// Without a metrics destination nothing collects, so the collector is
	// not called here.
}

// Same guard for the subscription trampoline, which shares the linkage problem
// and has no other caller under test.
//
// Referencing the functions is deliberately all this does. Linkage is what
// broke, and a live reference is what forces the linker to resolve the
// trampoline symbol — the call itself is not needed and cannot be made here:
// subscribing to a topic that is absent from the runtime config blocks inside
// the core rather than returning an error.
var _ = PubsubSubscribe

// TestOnRuntimeReadyRunsAfterBoot pins the hook contract that the meter
// provider's installation depends on: hooks registered before the core exists run once it
// does, and hooks registered afterwards run immediately. Both must tolerate the
// hook itself calling Get(), which is what every real hook does.
func TestOnRuntimeReadyRunsAfterBoot(t *testing.T) {
	// By now other tests have booted the core, so this is the "already ready"
	// path: it must run inline rather than being queued forever.
	ran := false
	OnRuntimeReady(func() {
		// Re-entering Get() from a hook must not deadlock.
		if Get() == nil {
			t.Error("Get() returned nil inside a runtime-ready hook")
		}
		ran = true
	})
	if !ran {
		t.Error("hook registered after boot did not run immediately")
	}
}
