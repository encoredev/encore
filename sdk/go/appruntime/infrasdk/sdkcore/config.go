package sdkcore

/*
#include "encore_sdk_core.h"
#include "trampolines.h"
*/
import "C"

import (
	goruntime "runtime"
	"sync/atomic"
	"time"
)

// cBool is a C int flag: 1 for true.
func cBool(b bool) C.int {
	if b {
		return 1
	}
	return 0
}

// ConfigRevision reports whether the runtime has a value for a config and,
// if so, its revision: a number that grows whenever the value changes. A
// config name has one scope across the app, so the name alone says which.
func ConfigRevision(name string) (found bool, revision uint64, err error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	var cFound C.int
	var cRevision C.uint64_t
	var cErr *C.char
	if C.encore_config_revision(rt.h, cName, &cFound, &cRevision, &cErr) != C.ENCORE_OK {
		return false, 0, goErr(cErr)
	}
	return cFound == 1, uint64(cRevision), nil
}

type configCounter struct {
	ptr *C.uint64_t
}

// ConfigRevisionReader returns a function that reads the current revision
// without a cgo call, or nil if the config is absent. The set of config
// names is fixed for the life of the runtime.
func ConfigRevisionReader(name string) (func() uint64, error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	var ptr *C.uint64_t
	var cErr *C.char
	if C.encore_config_counter(rt.h, cName, &ptr, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	if ptr == nil {
		return nil, nil
	}
	c := &configCounter{ptr: ptr}
	goruntime.AddCleanup(c, func(p *C.uint64_t) { C.encore_config_counter_free(p) }, ptr)
	return c.revision, nil
}

func (c *configCounter) revision() uint64 {
	// Rust publishes to this AtomicU64 before notifying listeners. Keep
	// our reference to the allocation alive through the atomic load.
	n := atomic.LoadUint64((*uint64)(c.ptr))
	goruntime.KeepAlive(c)
	return n
}

// ConfigGet returns a config's value now, as JSON with a placeholder where
// each secret field goes, and its revision. found is false when the runtime
// has no value for the config.
func ConfigGet(name string) (found bool, revision uint64, value []byte, err error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	var cFound C.int
	var cRevision C.uint64_t
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_config_get(rt.h, cName, &cFound, &cRevision, &out, &cErr) != C.ENCORE_OK {
		return false, 0, nil, goErr(cErr)
	}
	if cFound != 1 {
		return false, 0, nil, nil
	}
	return true, uint64(cRevision), bufBytes(out), nil
}

// ConfigWait blocks until a config's revision is newer than after, or timeout
// passes, and returns the revision then. It fails for a config the runtime has
// no value for, which never changes.
func ConfigWait(name string, after uint64, timeout time.Duration) (uint64, error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	k := newCall()
	defer k.release()
	rc := C.encore_config_wait(rt.h, cName, C.uint64_t(after), C.uint64_t(timeout.Milliseconds()),
		&k.out.rows_affected, &k.out.err, k.completion())
	if k.wait(nil, rc, nil) != C.ENCORE_OK {
		return 0, goErr(k.out.err)
	}
	return uint64(k.out.rows_affected), nil
}
