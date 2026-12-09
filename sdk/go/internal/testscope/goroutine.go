package testscope

import (
	"sync"
	"unsafe"
)

// Which test a goroutine is part of, for a call made with a context that
// names none.
//
// Go has no goroutine-local storage, but the runtime hands a goroutine's
// profiler labels on to each goroutine it starts. encoretest gives the
// test's goroutine labels of its own (runtime/pprof.SetGoroutineLabels) and
// then [Scope.ClaimGoroutine] records the label set it now has, which is
// the same pointer in every goroutine started from it, and from those in
// turn. A goroutine's labels say which test it is part of, then, without
// decoding them: a lookup is one load of the pointer and one map lookup.
//
// Labels the test's code sets itself (pprof.Do) are a set of their own,
// which no test claimed: a call made with no test's context on such a
// goroutine is placed as before, by which tests are running. So is one on a
// goroutine started before the test began, as a pool's or a server's.
//
// Only reading the labels is done here, through the runtime's own function:
// the runtime exports it for this (go.dev/issue/67401), and runtime/pprof,
// which sets them, need not be linked into an app that never runs a test.

//go:linkname getProfLabel runtime/pprof.runtime_getProfLabel
func getProfLabel() unsafe.Pointer

// claimed are the scopes by the label sets they claimed.
var claimed sync.Map // unsafe.Pointer -> *Scope

// ClaimGoroutine makes the calling goroutine s's, and every goroutine it
// starts from now on, by the profiler labels it has: call it once they are
// labels of the test's own. The claim ends with s.
func (s *Scope) ClaimGoroutine() {
	labels := getProfLabel()
	if labels == nil {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended {
		return
	}
	claimed.Store(labels, s)
	s.labels = append(s.labels, labels)
}

// Goroutine is the test the calling goroutine is part of, if it is one's
// whose scope has not ended.
func Goroutine() *Scope { return goroutineScope() }

// goroutineScope is [Goroutine].
func goroutineScope() *Scope {
	labels := getProfLabel()
	if labels == nil {
		return nil
	}
	if s, ok := claimed.Load(labels); ok {
		return s.(*Scope)
	}
	return nil
}

// unclaim forgets the label sets s claimed: a goroutine that outlives its
// test is placed as one no test started.
func unclaim(labels []unsafe.Pointer) {
	for _, l := range labels {
		claimed.Delete(l)
	}
}
