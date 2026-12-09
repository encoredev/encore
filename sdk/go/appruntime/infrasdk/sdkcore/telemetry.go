package sdkcore

/*
#include <stdlib.h>
#include "encore_sdk_core.h"
*/
import "C"

import (
	"context"
	"math"
	"sync/atomic"
	"unsafe"

	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/internal/reqfields"
)

// SDKScope is the instrumentation scope of Encore SDK telemetry.
const SDKScope = "encore.sdk"

// SpanContextLen is the length of a span context in its wire form:
// trace id (16), span id (8), trace flags (1).
const SpanContextLen = 25

// SpanStart is a started span's identity and clocks.
type SpanStart struct {
	// Ctx is the span's context in its wire form.
	Ctx            [SpanContextLen]byte
	Tracestate     string
	StartUnixNanos uint64
	StartMonoNanos uint64
}

// Telemetry is the runtime's span lifecycle. The host keeps span state; the
// runtime keeps none between SpanStart and SpanEnd.
type Telemetry interface {
	// SpanStart starts a span. kind is the packed span kind; parent is the
	// parent's wire context or nil for a root; startUnixNanos is 0 for now;
	// packed holds the start attributes and links in the packed layout.
	SpanStart(name string, kind uint8, parent []byte, tracestate string, startUnixNanos uint64, packed []byte) (SpanStart, error)
	// SpanEnd ends a span; packed is the finished span in the packed layout.
	SpanEnd(packed []byte) error
	// Dropped is the number of telemetry items dropped because the queue was
	// full.
	Dropped() uint64
}

// CoreTelemetry is Telemetry over the runtime's pipeline. Its first use
// boots the runtime.
type CoreTelemetry struct{}

var _ Telemetry = CoreTelemetry{}

func (CoreTelemetry) SpanStart(name string, kind uint8, parent []byte, tracestate string, startUnixNanos uint64, packed []byte) (SpanStart, error) {
	rt := Get()
	cName, freeName := cString(name)
	defer freeName()
	cTracestate, freeTracestate := optCString(tracestate)
	defer freeTracestate()

	var out SpanStart
	var outTracestate *C.char
	var startUnix, startMono C.uint64_t
	var cErr *C.char
	rc := C.encore_span_start(
		rt.h, cName, C.uint8_t(kind), ctxPtr(parent), cTracestate, C.uint64_t(startUnixNanos),
		bytesPtr(packed), C.size_t(len(packed)),
		(*C.uint8_t)(unsafe.Pointer(&out.Ctx[0])), &outTracestate, &startUnix, &startMono, &cErr,
	)
	if rc != C.ENCORE_OK {
		return SpanStart{}, goErr(cErr)
	}
	out.Tracestate = goStringFree(outTracestate)
	out.StartUnixNanos = uint64(startUnix)
	out.StartMonoNanos = uint64(startMono)
	return out, nil
}

func (CoreTelemetry) SpanEnd(packed []byte) error {
	rt := Get()
	var cErr *C.char
	if C.encore_span_end(rt.h, bytesPtr(packed), C.size_t(len(packed)), &cErr) != C.ENCORE_OK {
		return goErr(cErr)
	}
	return nil
}

func (CoreTelemetry) Dropped() uint64 {
	return uint64(C.encore_telemetry_dropped(Get().h))
}

// spanParentTest is the bit of a parent's flags byte that says the bytes go
// on, with the test what is done under it is done for.
const spanParentTest = C.ENCORE_SPAN_PARENT_TEST

// testContext makes a context the test's that what is done with it belongs
// to: nil but in a system test's process.
var testContext atomic.Pointer[func(context.Context) context.Context]

// SetTestContext says how a context is made the test's that what is done
// with it belongs to: ofTest gives ctx with the test added where it has
// none. Set in a system test's process, where what a test's own code does
// with the app's resources — a query, an object read — is recorded as the
// test's, a child of its span carrying its id, as its calls are.
func SetTestContext(ofTest func(ctx context.Context) context.Context) {
	testContext.Store(&ofTest)
}

// SpanParent is the wire context of the span in ctx: the parent infra
// operations record their spans under. Nil without a valid span context.
// In a system test's process ctx is first made the test's (SetTestContext).
//
// Under test, where ctx holds the field with the id of the test its request
// is made for, the bytes go on with it, a length byte and the field's wire
// form, and their flags say so: the runtime's spans of the operation then
// carry the test's id, as those started with ctx do. They are zero before
// it without a valid span context.
func SpanParent(ctx context.Context) []byte {
	if ctx == nil {
		return nil
	}
	if ofTest := testContext.Load(); ofTest != nil {
		ctx = (*ofTest)(ctx)
	}
	sc := trace.SpanContextFromContext(ctx)
	test := reqfields.TestOf(ctx)
	if len(test) > math.MaxUint8 {
		test = ""
	}
	if !sc.IsValid() && test == "" {
		return nil
	}
	b := make([]byte, SpanContextLen, SpanContextLen+1+len(test))
	if sc.IsValid() {
		tid, sid := sc.TraceID(), sc.SpanID()
		copy(b[:16], tid[:])
		copy(b[16:24], sid[:])
		// The bit is this call's to set, never a context's to carry.
		b[24] = byte(sc.TraceFlags()) &^ spanParentTest
	}
	if test != "" {
		b[24] |= spanParentTest
		b = append(b, byte(len(test)))
		b = append(b, test...)
	}
	return b
}

// remoteSpanContext is the span context of a wire context from the runtime;
// invalid unless b is SpanContextLen bytes with non-zero ids.
func remoteSpanContext(b []byte) trace.SpanContext {
	if len(b) != SpanContextLen {
		return trace.SpanContext{}
	}
	var tid trace.TraceID
	var sid trace.SpanID
	copy(tid[:], b[:16])
	copy(sid[:], b[16:24])
	return trace.NewSpanContext(trace.SpanContextConfig{
		TraceID:    tid,
		SpanID:     sid,
		TraceFlags: trace.TraceFlags(b[24]),
		Remote:     true,
	})
}

// withTraceState is sc with the W3C tracestate s, as the runtime hands it:
// the delivery context's, which carries the propagation mark when the
// runtime config says to check propagation. sc as it is when s is empty or
// not a valid tracestate.
func withTraceState(sc trace.SpanContext, s string) trace.SpanContext {
	if s == "" {
		return sc
	}
	ts, err := trace.ParseTraceState(s)
	if err != nil {
		return sc
	}
	return sc.WithTraceState(ts)
}

// ctxPtr is the C view of a wire span context, or NULL unless it is
// SpanContextLen bytes, or more for one that goes on (see SpanParent).
func ctxPtr(b []byte) *C.uint8_t {
	if len(b) < SpanContextLen {
		return nil
	}
	return (*C.uint8_t)(unsafe.Pointer(&b[0]))
}

// bytesPtr is the C view of b, or NULL when empty.
func bytesPtr(b []byte) *C.uint8_t {
	if len(b) == 0 {
		return nil
	}
	return (*C.uint8_t)(unsafe.Pointer(&b[0]))
}
