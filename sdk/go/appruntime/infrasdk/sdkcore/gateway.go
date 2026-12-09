//go:build encore_gateway

package sdkcore

/*
#include <stdlib.h>
#include "encore_sdk_core_gateway.h"
*/
import "C"

import (
	"time"
	"unsafe"
)

// A gateway program's Middleware run in the gateway variant of the core
// (link_gateway_*.go), which this program links: its hooks are events the
// program pulls with GatewayNext and answers with GatewayReply. The layouts
// of a batch and a reply are documented in
// crates/encore_sdk_core_gateway/src/packed.rs.

// GatewayRuntime reports whether the program links the gateway variant of
// the core, as a program built with the `encore_gateway` tag does.
const GatewayRuntime = true

// GatewayRegister registers a Middleware, stated as the core's JSON spec,
// and returns the id its events name.
func GatewayRegister(specJSON string) (uint32, error) {
	rt := Get()
	cSpec, free := cString(specJSON)
	defer free()
	var id C.uint32_t
	var cErr *C.char
	if C.encore_gateway_register(rt.h, cSpec, &id, &cErr) != C.ENCORE_OK {
		return 0, goErr(cErr)
	}
	return uint32(id), nil
}

// GatewayServe serves the gateway this process hosts with the Middleware
// registered, until the graceful shutdown. It returns once the gateway is
// listening.
func GatewayServe() error {
	rt := Get()
	var cErr *C.char
	if C.encore_gateway_serve(rt.h, &cErr) != C.ENCORE_OK {
		return goErr(cErr)
	}
	return nil
}

// GatewayNext blocks until hook events are queued, or timeout passes, and
// returns up to max of them as a packed batch. A nil batch with closed false
// is a timeout; closed reports that the gateway has stopped and every event
// has been taken.
func GatewayNext(max uint32, timeout time.Duration) (batch []byte, closed bool, err error) {
	rt := Get()
	var out C.EncoreBuf
	var cErr *C.char
	switch C.encore_gateway_next(rt.h, C.uint32_t(max), C.uint64_t(timeout.Milliseconds()), &out, &cErr) {
	case C.ENCORE_OK:
		return bufBytes(out), false, nil
	case C.ENCORE_GATEWAY_TIMEOUT:
		return nil, false, nil
	case C.ENCORE_GATEWAY_CLOSED:
		return nil, true, nil
	default:
		return nil, false, goErr(cErr)
	}
}

// GatewayReply answers the event eventID with the packed reply. It does not
// block. expired reports that no hook waits for the event any more: it
// timed out.
func GatewayReply(eventID uint64, reply []byte) (expired bool, err error) {
	rt := Get()
	var ptr *C.uint8_t
	if len(reply) > 0 {
		ptr = (*C.uint8_t)(unsafe.Pointer(&reply[0]))
	}
	var cErr *C.char
	switch C.encore_gateway_reply(rt.h, C.uint64_t(eventID), ptr, C.size_t(len(reply)), &cErr) {
	case C.ENCORE_OK:
		return false, nil
	case C.ENCORE_GATEWAY_EXPIRED:
		return true, nil
	default:
		return false, goErr(cErr)
	}
}
