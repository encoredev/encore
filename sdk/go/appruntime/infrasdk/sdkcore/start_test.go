package sdkcore

import (
	"strings"
	"testing"
)

func TestOnStartRunsWhenTheAppStarts(t *testing.T) {
	notStarted(t)
	var ran []string
	OnStart("orders/process", func() { ran = append(ran, "before") })
	if len(ran) != 0 {
		t.Fatal("ran before Start")
	}

	// Until Start, the app is warned it has not called it.
	logs := captureLogs(t)
	warnNotStarted()
	if got := logs(); len(got) != 1 || !strings.Contains(got[0].Message, "encore.Start()") || !strings.Contains(string(got[0].Attrs), "orders/process") {
		t.Errorf("warning %+v", got)
	}

	Start()
	if len(ran) != 1 {
		t.Fatalf("ran %v at Start", ran)
	}
	Start()
	if len(ran) != 1 {
		t.Fatalf("ran %v at the second Start", ran)
	}
	OnStart("orders/audit", func() { ran = append(ran, "after") })
	if len(ran) != 2 || ran[1] != "after" {
		t.Fatalf("ran %v: registered after Start, not run at once", ran)
	}

	// Started, there is nothing to warn of.
	warnNotStarted()
	if got := logs(); len(got) != 1 {
		t.Errorf("warned after Start: %+v", got[1:])
	}
}

// notStarted has the app not have called Start, for the length of the test:
// Start runs once a process, so the test run again in one (-count) finds it
// called by the run before. What was started before is back after.
func notStarted(t *testing.T) {
	startMu.Lock()
	wasStarted, fns, names, timer := started, startFns, startNames, warnTimer
	started, startFns, startNames, warnTimer = false, nil, nil, nil
	startMu.Unlock()
	t.Cleanup(func() {
		startMu.Lock()
		defer startMu.Unlock()
		if warnTimer != nil {
			warnTimer.Stop()
		}
		started, startFns, startNames, warnTimer = wasStarted, fns, names, timer
	})
}
