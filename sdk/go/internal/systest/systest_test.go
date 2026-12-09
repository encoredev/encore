package systest

import "testing"

// A failed test logs the tree of what it caused, indented under a heading,
// and nothing when it caused nothing.
func TestAFailedTestSaysWhatItCaused(t *testing.T) {
	got := caused("test TestOrder\n  POST orders /orders 200  12ms\n")
	want := "What this test caused in the app:\n  test TestOrder\n    POST orders /orders 200  12ms"
	if got != want {
		t.Errorf("caused = %q, want %q", got, want)
	}
	if got := caused(""); got != "" {
		t.Errorf("a test that caused nothing says %q", got)
	}
}
