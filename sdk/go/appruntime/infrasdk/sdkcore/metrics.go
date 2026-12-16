package sdkcore

/*
// Recording may log a warning, which calls the Go log handler: no
// nocallback. Observing only buffers.
#cgo noescape encore_metrics_record_i64
#cgo noescape encore_metrics_record_u64
#cgo noescape encore_metrics_record_f64
#cgo noescape encore_metrics_observe_i64
#cgo nocallback encore_metrics_observe_i64
#cgo noescape encore_metrics_observe_f64
#cgo nocallback encore_metrics_observe_f64
#include <stdlib.h>
#include "encore_sdk_core.h"
#include "trampolines.h"
*/
import "C"

import (
	goruntime "runtime"
	"time"
	"unsafe"
)

// CollectTimeout is how long a collection waits for the host's collector.
const CollectTimeout = C.ENCORE_METRICS_COLLECT_TIMEOUT_MS * time.Millisecond

// InstrumentKind is an instrument's kind; the values match the
// ENCORE_INSTRUMENT_* constants of the C ABI.
type InstrumentKind uint8

const (
	InstrumentCounter                 InstrumentKind = C.ENCORE_INSTRUMENT_COUNTER
	InstrumentUpDownCounter           InstrumentKind = C.ENCORE_INSTRUMENT_UP_DOWN_COUNTER
	InstrumentHistogram               InstrumentKind = C.ENCORE_INSTRUMENT_HISTOGRAM
	InstrumentGauge                   InstrumentKind = C.ENCORE_INSTRUMENT_GAUGE
	InstrumentObservableCounter       InstrumentKind = C.ENCORE_INSTRUMENT_OBSERVABLE_COUNTER
	InstrumentObservableUpDownCounter InstrumentKind = C.ENCORE_INSTRUMENT_OBSERVABLE_UP_DOWN_COUNTER
	InstrumentObservableGauge         InstrumentKind = C.ENCORE_INSTRUMENT_OBSERVABLE_GAUGE
)

// NumberKind is the numbers an instrument records; the values match the
// ENCORE_NUMBER_* constants of the C ABI. The OpenTelemetry API's are int64
// and float64; Encore metrics also record uint64.
type NumberKind uint8

const (
	NumberI64 NumberKind = C.ENCORE_NUMBER_I64
	NumberU64 NumberKind = C.ENCORE_NUMBER_U64
	NumberF64 NumberKind = C.ENCORE_NUMBER_F64
)

// InstrumentDesc is an instrument to register, in its meter's
// instrumentation scope. Empty strings are none.
type InstrumentDesc struct {
	ScopeName      string
	ScopeVersion   string
	ScopeSchemaURL string
	// ScopeAttrs are the scope's attributes, encoded as a JSON object.
	ScopeAttrs  []byte
	Kind        InstrumentKind
	Number      NumberKind
	Name        string
	Unit        string
	Description string
	// Boundaries are a histogram's advisory explicit bucket boundaries; nil
	// for none.
	Boundaries []float64
}

// Meters is the runtime's meter provider, as a host records through it.
type Meters interface {
	// Instrument registers d. Identical registrations share one aggregation.
	Instrument(d InstrumentDesc) (Instrument, error)
	// SetCollector sets the host's collector, once: it fails when one is
	// set, which stays. Once per collection, on a thread of the runtime's,
	// the collector runs every observable callback and observes into the
	// Observer it is given, valid for that call only. A collection waits
	// for it at most CollectTimeout.
	SetCollector(collect func(Observer)) error
}

// Instrument records measurements. attrs is a JSON object (the contract in
// crates/encore_telemetry/src/metrics/attributes.rs), empty for none; span
// is the span context the measurement was taken in, in its wire form
// (SpanContextLen bytes), or nil. Recording never fails.
type Instrument interface {
	// ID identifies an observable instrument's observations.
	ID() uint32
	RecordI64(v int64, attrs, span []byte)
	RecordU64(v uint64, attrs, span []byte)
	RecordF64(v float64, attrs, span []byte)
}

// Observer takes a collection's observations, each for the observable
// instrument of an ID.
type Observer interface {
	ObserveI64(id uint32, v int64, attrs []byte)
	ObserveF64(id uint32, v float64, attrs []byte)
}

// CoreMeters is Meters over the runtime's meter provider. Its first use
// boots the runtime. Instruments record nothing without a metrics
// destination.
type CoreMeters struct{}

var _ Meters = CoreMeters{}

// Enabled reports whether the runtime exports metrics. Its answer stays
// the same for the lifetime of the runtime.
func (CoreMeters) Enabled() bool {
	return C.encore_metrics_enabled(Get().h) == 1
}

func (CoreMeters) Instrument(d InstrumentDesc) (Instrument, error) {
	rt := Get()
	var allocs []unsafe.Pointer
	defer func() {
		for _, p := range allocs {
			C.free(p)
		}
	}()
	// The descriptor is passed by value, so it holds C copies: cgo forbids
	// Go pointers inside an argument.
	ref := func(b []byte) C.EncoreBytesRef {
		if len(b) == 0 {
			return C.EncoreBytesRef{}
		}
		p := C.CBytes(b)
		allocs = append(allocs, p)
		return C.EncoreBytesRef{data: (*C.uint8_t)(p), len: C.size_t(len(b))}
	}
	str := func(s string) C.EncoreBytesRef { return ref([]byte(s)) }
	desc := C.EncoreInstrumentDesc{
		scope_name:       str(d.ScopeName),
		scope_version:    str(d.ScopeVersion),
		scope_schema_url: str(d.ScopeSchemaURL),
		scope_attrs:      ref(d.ScopeAttrs),
		kind:             C.uint8_t(d.Kind),
		number:           C.uint8_t(d.Number),
		name:             str(d.Name),
		unit:             str(d.Unit),
		description:      str(d.Description),
	}
	if d.Boundaries != nil {
		n := len(d.Boundaries)
		p := C.malloc(C.size_t(max(n, 1)) * C.size_t(unsafe.Sizeof(C.double(0))))
		allocs = append(allocs, p)
		copy(unsafe.Slice((*float64)(p), n), d.Boundaries)
		desc.boundaries = (*C.double)(p)
		desc.boundaries_len = C.size_t(n)
	}
	var id C.uint32_t
	var cErr *C.char
	h := C.encore_metrics_instrument_new(rt.h, desc, &id, &cErr)
	if h == nil {
		return nil, goErr(cErr)
	}
	inst := &coreInstrument{h: h, id: uint32(id)}
	goruntime.AddCleanup(inst, func(h *C.EncoreInstrument) { C.encore_metrics_instrument_free(h) }, h)
	return inst, nil
}

func (CoreMeters) SetCollector(collect func(Observer)) error {
	rt := Get()
	ud := newUserData(collect)
	var cErr *C.char
	rc := C.encore_metrics_set_collector(
		rt.h, C.EncoreMetricsCollectFn(C.encoreMetricsTrampoline), ud, &cErr,
	)
	if rc != C.ENCORE_OK {
		handleFromUserData(ud).Delete()
		C.free(ud)
		return goErr(cErr)
	}
	return nil
}

type coreInstrument struct {
	h  *C.EncoreInstrument
	id uint32
}

func (i *coreInstrument) ID() uint32 { return i.id }

func (i *coreInstrument) RecordI64(v int64, attrs, span []byte) {
	C.encore_metrics_record_i64(i.h, C.int64_t(v), bytesPtr(attrs), C.size_t(len(attrs)), ctxPtr(span))
	goruntime.KeepAlive(i)
}

func (i *coreInstrument) RecordU64(v uint64, attrs, span []byte) {
	C.encore_metrics_record_u64(i.h, C.uint64_t(v), bytesPtr(attrs), C.size_t(len(attrs)), ctxPtr(span))
	goruntime.KeepAlive(i)
}

func (i *coreInstrument) RecordF64(v float64, attrs, span []byte) {
	C.encore_metrics_record_f64(i.h, C.double(v), bytesPtr(attrs), C.size_t(len(attrs)), ctxPtr(span))
	goruntime.KeepAlive(i)
}

// coreObserver pushes observations into the runtime's observer of one
// collection.
type coreObserver struct {
	o *C.EncoreObserver
}

func (o coreObserver) ObserveI64(id uint32, v int64, attrs []byte) {
	C.encore_metrics_observe_i64(o.o, C.uint32_t(id), C.int64_t(v), bytesPtr(attrs), C.size_t(len(attrs)))
}

func (o coreObserver) ObserveF64(id uint32, v float64, attrs []byte) {
	C.encore_metrics_observe_f64(o.o, C.uint32_t(id), C.double(v), bytesPtr(attrs), C.size_t(len(attrs)))
}
