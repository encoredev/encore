package sdkcore

/*
#include <stdlib.h>
#include "encore_sdk_core.h"
#include "trampolines.h"
*/
import "C"

import (
	"context"
	"runtime/cgo"
	"sync"
	"unsafe"
)

// Asynchronous calls
//
// The core's calls that wait on the network can block the calling thread,
// or return at once and call back when they finish (see EncoreCompletion in
// the core's header). Blocked, each call in flight holds an OS thread, for
// cgo cannot park a goroutine inside C: a service with a thousand queries
// waiting would hold a thousand threads. So the SDK calls them
// asynchronously, and the goroutine waits on a channel, holding no thread.
//
// A call's results are written once it has returned, so to C memory: a
// call's cell, an EncoreGoCall, which is also its user_data. Cells are
// reused, each holding the cgo.Handle of the call it belongs to, so a call
// costs no allocation nor handle.

// call is an asynchronous call: the cell it writes its results to, and
// what the goroutine waiting for it receives its status on.
type call struct {
	out  *C.EncoreGoCall
	done chan C.int
}

var calls struct {
	mu   sync.Mutex
	free []*call
}

// newCall is a call to make, its cell zeroed. Put it back with release once
// its results are read.
func newCall() *call {
	calls.mu.Lock()
	if n := len(calls.free); n > 0 {
		c := calls.free[n-1]
		calls.free = calls.free[:n-1]
		calls.mu.Unlock()
		return c
	}
	calls.mu.Unlock()
	c := &call{
		out:  (*C.EncoreGoCall)(C.calloc(1, C.sizeof_EncoreGoCall)),
		done: make(chan C.int, 1),
	}
	// The cell, and with it the handle, lives as long as the process: calls
	// are reused, never freed.
	c.out.handle = C.uintptr_t(cgo.NewHandle(c))
	return c
}

// release makes c reusable, once what its cell holds has been taken.
func (c *call) release() {
	h := c.out.handle
	*c.out = C.EncoreGoCall{handle: h}
	calls.mu.Lock()
	calls.free = append(calls.free, c)
	calls.mu.Unlock()
}

// completion is the EncoreCompletion that completes c.
func (c *call) completion() C.EncoreCompletion {
	return C.EncoreCompletion{
		complete:  (*[0]byte)(C.encoreCompleteTrampoline),
		user_data: unsafe.Pointer(c.out),
	}
}

// wait returns the call's status: status, the one it returned, unless that
// says it is pending; then the one it completes with. Once ctx is done,
// cancel, if not nil, is called, and the call still waited for: it writes
// to the cell until it completes.
func (c *call) wait(ctx context.Context, status C.int, cancel func()) C.int {
	if status != C.ENCORE_PENDING {
		return status
	}
	if ctx == nil || ctx.Done() == nil || cancel == nil {
		return <-c.done
	}
	select {
	case status = <-c.done:
		return status
	case <-ctx.Done():
		cancel()
		return <-c.done
	}
}

// encoreGoComplete completes the call whose cell is userData, on the core's
// thread that finished it: it only wakes the goroutine waiting.
//
//export encoreGoComplete
func encoreGoComplete(userData unsafe.Pointer, status C.int) {
	c := handleFromUserData(userData).Value().(*call)
	c.done <- status
}
