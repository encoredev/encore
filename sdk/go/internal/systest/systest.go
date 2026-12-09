// Package systest is what encoretest and encoretest/system share of system
// tests: how a test that ended says so to its test session.
package systest

import (
	"encoding/json/v2"
	"strings"
	"testing"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testscope"
)

// Report tells the test session how the system test t ended, and logs what
// a failed one caused in the app, under its failure. Call it before the
// test's scope ends. It does nothing for a test that is no system test.
func Report(t testing.TB, s *testscope.Scope) {
	if s.Carried == nil {
		return
	}
	t.Helper()
	outcome := sdkcore.TestPassed
	switch {
	case t.Failed():
		outcome = sdkcore.TestFailed
	case t.Skipped():
		outcome = sdkcore.TestSkipped
	}
	sdkcore.TestSetOutcome(s.ID, outcome)
	if outcome != sdkcore.TestFailed {
		return
	}
	// As it is now: a failed test may have left the app at work.
	data, err := sdkcore.TestTelemetry(s.ID, false, 0)
	if err != nil {
		return
	}
	var recorded struct {
		// The tree of what the test caused, as the runtime renders it.
		Rendered string `json:"rendered"`
	}
	if json.Unmarshal(data, &recorded) != nil {
		return
	}
	if text := caused(recorded.Rendered); text != "" {
		t.Log(text)
	}
}

// caused is what a failed test logs of tree, the tree of what it caused in
// the app: nothing for a test that caused nothing.
func caused(tree string) string {
	tree = strings.TrimRight(tree, "\n")
	if tree == "" {
		return ""
	}
	var b strings.Builder
	b.WriteString("What this test caused in the app:")
	for line := range strings.SplitSeq(tree, "\n") {
		b.WriteString("\n  ")
		b.WriteString(line)
	}
	return b.String()
}
