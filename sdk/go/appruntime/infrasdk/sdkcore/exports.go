package sdkcore

/*
#include <stdlib.h>
#include "encore_sdk_core.h"
*/
import "C"

import (
	"encoding/json/v2"
	"runtime/cgo"
	"unsafe"
)

// user_data tokens
//
// The Rust core retains the user_data pointer for the lifetime of a subscription
// or collector registration, so we cannot hand it a Go pointer (cgo forbids C
// retaining Go pointers). Instead we wrap the Go value in a runtime/cgo.Handle
// (an integer token) and store that integer in a small C-allocated cell; the cell
// pointer is what crosses the boundary. The cell and handle live for the process
// lifetime (registrations are never torn down before exit), so they are
// intentionally not freed.

func newUserData(v any) unsafe.Pointer {
	h := cgo.NewHandle(v)
	cell := C.malloc(C.size_t(unsafe.Sizeof(C.uintptr_t(0))))
	*(*C.uintptr_t)(cell) = C.uintptr_t(h)
	return cell
}

func handleFromUserData(p unsafe.Pointer) cgo.Handle {
	return cgo.Handle(uintptr(*(*C.uintptr_t)(p)))
}

// ---------------------------------------------------------------------------
// Pub/Sub subscription dispatch.
// ---------------------------------------------------------------------------

// encoreGoSubDispatch hands a delivered message to its subscription's
// handler, on a goroutine of its own, and returns: it runs on one of the
// core's threads, which must not wait for the handler. The handler's outcome
// is reported with encore_pubsub_delivery_done.
//
//export encoreGoSubDispatch
func encoreGoSubDispatch(
	userData unsafe.Pointer,
	messageID *C.char,
	publishTimeUnixNano C.int64_t,
	deliveryAttempt C.uint32_t,
	attrsJSON *C.char,
	orderingKey *C.char,
	data *C.uint8_t,
	dataLen C.size_t,
	spanCtx *C.uint8_t,
	spanTracestate *C.char,
	delivery *C.EncoreDelivery,
) {
	handler, ok := handleFromUserData(userData).Value().(SubscriptionHandler)
	if !ok || handler == nil {
		C.encore_pubsub_delivery_done(delivery, 1) // nack: nothing to deliver to
		return
	}

	// The arguments are valid for this call only: copied before it returns.
	id := C.GoString(messageID)
	attrs := C.GoString(attrsJSON)
	var key string
	if orderingKey != nil {
		key = C.GoString(orderingKey)
	}
	var body []byte
	if data != nil && dataLen > 0 {
		body = C.GoBytes(unsafe.Pointer(data), C.int(dataLen))
	}
	var wire []byte
	if spanCtx != nil {
		wire = C.GoBytes(unsafe.Pointer(spanCtx), C.int(SpanContextLen))
	}
	var tracestate string
	if spanTracestate != nil {
		tracestate = C.GoString(spanTracestate)
	}

	go func() {
		status := C.int(1) // nack: redeliver per the broker's retry policy
		// A handler that panics nacks the message, then the panic goes on.
		defer func() { C.encore_pubsub_delivery_done(delivery, status) }()
		delivery := withTraceState(remoteSpanContext(wire), tracestate)
		if err := handler(delivery, id, int64(publishTimeUnixNano), int(deliveryAttempt), parseAttrs(attrs), key, body); err == nil {
			status = 0 // ack
		}
	}()
}

func parseAttrs(s string) map[string]string {
	if s == "" || s == "{}" {
		return nil
	}
	m := make(map[string]string)
	if err := json.Unmarshal([]byte(s), &m); err != nil {
		return nil
	}
	return m
}

// ---------------------------------------------------------------------------
// Metrics collection dispatch.
// ---------------------------------------------------------------------------

//export encoreGoMetricsCollect
func encoreGoMetricsCollect(userData unsafe.Pointer, observer *C.EncoreObserver) {
	collect, ok := handleFromUserData(userData).Value().(func(Observer))
	if !ok || collect == nil {
		return
	}
	collect(coreObserver{o: observer})
}
