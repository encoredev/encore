// Package stack collects stack traces.
package stack

import "runtime"

type Stack struct {
	Frames []uintptr
}

// Build collects the calling goroutine's stack. skip counts as it does for
// runtime.Callers, where 1 identifies Build and 2 its caller.
func Build(skip int) Stack {
	pcs := make([]uintptr, 101)
	n := runtime.Callers(skip, pcs)
	if n == 0 {
		return Stack{}
	}
	return Stack{Frames: pcs[:n]}
}
