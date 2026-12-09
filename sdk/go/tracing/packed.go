package tracing

// The packed span buffer. The layout is documented by its decoder,
// crates/encore_telemetry/src/packed.rs.

import (
	"encoding/binary"
	"math"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

const (
	packedVersion = 1
	headerLen     = 120
	attrLen       = 24
	itemLen       = 8
	eventLen      = 24
	linkLen       = 48

	// ctxLen is the length of a span context buffer: trace id, span id, flags.
	ctxLen = 25

	// maxCount bounds the buffer; the runtime enforces the real limits.
	maxCount = 128
)

const (
	typeStr uint8 = iota
	typeBool
	typeI64
	typeF64
	typeStrArray
	typeBoolArray
	typeI64Array
	typeF64Array
)

// Packed span kinds.
const (
	kindInternal uint8 = iota
	kindServer
	kindClient
	kindProducer
	kindConsumer
)

// Packed status codes.
const (
	statusUnset uint8 = iota
	statusOK
	statusError
)

// scope is an instrumentation scope; an empty version is none.
type scope struct {
	name, version string
}

// packedHeader holds the span-level fields of a packed buffer.
type packedHeader struct {
	scope      scope
	name       string
	kind       uint8
	statusCode uint8
	// statusMessage is read for ERROR only.
	statusMessage string
	tracestate    string
	// ctx is zero when absent.
	ctx [ctxLen]byte
	// parentSpanID is zero when absent.
	parentSpanID   trace.SpanID
	startUnixNanos uint64
	startMonoNanos uint64
	// endUnixNanos is zero for the runtime's clock.
	endUnixNanos uint64
}

type packedEvent struct {
	name          string
	timeUnixNanos uint64
	attrs         []attribute.KeyValue
}

type eventRec struct {
	name          string
	timeUnixNanos uint64
	first, count  int
}

type linkRec struct {
	ctx          [ctxLen]byte
	tracestate   string
	first, count int
}

// packedWriter builds one packed buffer: span attributes first, then events
// and links in any order, then finish.
type packedWriter struct {
	attrs         []attribute.KeyValue
	spanAttrCount int
	events        []eventRec
	links         []linkRec
}

func (w *packedWriter) spanAttrs(attrs []attribute.KeyValue) {
	w.pushAttrs(attrs)
	w.spanAttrCount = len(w.attrs)
}

func (w *packedWriter) event(name string, timeUnixNanos uint64, attrs []attribute.KeyValue) {
	if len(w.events) >= maxCount {
		return
	}
	first, count := w.pushAttrs(attrs)
	w.events = append(w.events, eventRec{name, timeUnixNanos, first, count})
}

func (w *packedWriter) link(ctx [ctxLen]byte, tracestate string, attrs []attribute.KeyValue) {
	if len(w.links) >= maxCount {
		return
	}
	first, count := w.pushAttrs(attrs)
	w.links = append(w.links, linkRec{ctx, tracestate, first, count})
}

// pushAttrs appends the supported attributes, at most maxCount.
func (w *packedWriter) pushAttrs(attrs []attribute.KeyValue) (first, count int) {
	first = len(w.attrs)
	for _, a := range attrs {
		if len(w.attrs)-first >= maxCount {
			break
		}
		if _, ok := valueType(a.Value); !ok || !a.Valid() {
			continue
		}
		w.attrs = append(w.attrs, a)
	}
	return first, len(w.attrs) - first
}

// valueType is the packed type of v; false for types the layout lacks
// (empty, bytes, heterogeneous slices, maps).
func valueType(v attribute.Value) (uint8, bool) {
	switch v.Type() {
	case attribute.STRING:
		return typeStr, true
	case attribute.BOOL:
		return typeBool, true
	case attribute.INT64:
		return typeI64, true
	case attribute.FLOAT64:
		return typeF64, true
	case attribute.STRINGSLICE:
		return typeStrArray, true
	case attribute.BOOLSLICE:
		return typeBoolArray, true
	case attribute.INT64SLICE:
		return typeI64Array, true
	case attribute.FLOAT64SLICE:
		return typeF64Array, true
	default:
		return 0, false
	}
}

func itemCount(v attribute.Value) int {
	switch v.Type() {
	case attribute.STRINGSLICE:
		return len(v.AsStringSlice())
	case attribute.BOOLSLICE:
		return len(v.AsBoolSlice())
	case attribute.INT64SLICE:
		return len(v.AsInt64Slice())
	case attribute.FLOAT64SLICE:
		return len(v.AsFloat64Slice())
	default:
		return 0
	}
}

func (w *packedWriter) finish(h *packedHeader) []byte {
	items := 0
	for _, a := range w.attrs {
		items += itemCount(a.Value)
	}
	attrsOff := headerLen
	itemsOff := attrsOff + len(w.attrs)*attrLen
	eventsOff := itemsOff + items*itemLen
	linksOff := eventsOff + len(w.events)*eventLen
	tableOff := linksOff + len(w.links)*linkLen

	e := &encoder{buf: make([]byte, tableOff, tableOff+64), tableOff: tableOff}
	// Fixed fields go first: refs grow the buffer.
	buf := e.buf
	le := binary.LittleEndian
	buf[0] = packedVersion
	buf[1] = h.kind
	buf[2] = h.statusCode
	buf[3] = h.ctx[24]
	le.PutUint32(buf[4:], uint32(w.spanAttrCount))
	le.PutUint32(buf[8:], uint32(len(w.attrs)))
	le.PutUint32(buf[12:], uint32(items))
	le.PutUint32(buf[16:], uint32(len(w.events)))
	le.PutUint32(buf[20:], uint32(len(w.links)))
	copy(buf[48:72], h.ctx[:24])
	copy(buf[72:80], h.parentSpanID[:])
	le.PutUint64(buf[80:], h.startUnixNanos)
	le.PutUint64(buf[88:], h.startMonoNanos)
	le.PutUint64(buf[96:], h.endUnixNanos)
	e.ref(24, h.name)
	e.ref(32, h.statusMessage)
	e.ref(40, h.tracestate)
	e.ref(104, h.scope.name)
	e.ref(112, h.scope.version)
	e.attrs(w.attrs, attrsOff, itemsOff)

	for i, ev := range w.events {
		off := eventsOff + i*eventLen
		e.ref(off, ev.name)
		le.PutUint64(e.buf[off+8:], ev.timeUnixNanos)
		le.PutUint32(e.buf[off+16:], uint32(ev.first))
		le.PutUint32(e.buf[off+20:], uint32(ev.count))
	}

	for i, l := range w.links {
		off := linksOff + i*linkLen
		copy(e.buf[off:off+ctxLen], l.ctx[:])
		e.ref(off+28, l.tracestate)
		le.PutUint32(e.buf[off+36:], uint32(l.first))
		le.PutUint32(e.buf[off+40:], uint32(l.count))
	}
	return e.buf
}

// encoder fills a packed buffer whose fixed part is allocated; strings
// append to the data table at tableOff.
type encoder struct {
	buf      []byte
	tableOff int
	// item is the next free array item.
	item int
}

// ref writes the str ref at off and appends data to the table.
func (e *encoder) ref(off int, data string) {
	le := binary.LittleEndian
	le.PutUint32(e.buf[off:], uint32(len(e.buf)-e.tableOff))
	le.PutUint32(e.buf[off+4:], uint32(len(data)))
	e.buf = append(e.buf, data...)
}

// attrs writes the attribute entries at attrsOff and their array items at
// itemsOff; every value has a packed type.
func (e *encoder) attrs(attrs []attribute.KeyValue, attrsOff, itemsOff int) {
	le := binary.LittleEndian
	// next reserves the array items of an attribute value at v.
	next := func(v, n int) int {
		le.PutUint32(e.buf[v:], uint32(e.item))
		le.PutUint32(e.buf[v+4:], uint32(n))
		off := itemsOff + e.item*itemLen
		e.item += n
		return off
	}
	for i, a := range attrs {
		off := attrsOff + i*attrLen
		e.ref(off, string(a.Key))
		t, _ := valueType(a.Value)
		e.buf[off+8] = t
		v := off + 16
		switch t {
		case typeStr:
			e.ref(v, a.Value.AsString())
		case typeBool:
			e.buf[v] = boolByte(a.Value.AsBool())
		case typeI64:
			le.PutUint64(e.buf[v:], uint64(a.Value.AsInt64()))
		case typeF64:
			le.PutUint64(e.buf[v:], math.Float64bits(a.Value.AsFloat64()))
		case typeStrArray:
			xs := a.Value.AsStringSlice()
			o := next(v, len(xs))
			for j, x := range xs {
				e.ref(o+j*itemLen, x)
			}
		case typeBoolArray:
			xs := a.Value.AsBoolSlice()
			o := next(v, len(xs))
			for j, x := range xs {
				e.buf[o+j*itemLen] = boolByte(x)
			}
		case typeI64Array:
			xs := a.Value.AsInt64Slice()
			o := next(v, len(xs))
			for j, x := range xs {
				le.PutUint64(e.buf[o+j*itemLen:], uint64(x))
			}
		case typeF64Array:
			xs := a.Value.AsFloat64Slice()
			o := next(v, len(xs))
			for j, x := range xs {
				le.PutUint64(e.buf[o+j*itemLen:], math.Float64bits(x))
			}
		}
	}
}

func boolByte(b bool) byte {
	if b {
		return 1
	}
	return 0
}

// ctxBytes is the wire form of sc.
func ctxBytes(sc trace.SpanContext) [ctxLen]byte {
	var b [ctxLen]byte
	tid, sid := sc.TraceID(), sc.SpanID()
	copy(b[:16], tid[:])
	copy(b[16:24], sid[:])
	b[24] = byte(sc.TraceFlags())
	return b
}

func (w *packedWriter) writeLinks(links []trace.Link) {
	for _, l := range links {
		w.link(ctxBytes(l.SpanContext), l.SpanContext.TraceState().String(), l.Attributes)
	}
}

// encodeStart is the start buffer: scope, attributes, and links; other
// fields zero.
func encodeStart(sc scope, attrs []attribute.KeyValue, links []trace.Link) []byte {
	var w packedWriter
	w.spanAttrs(attrs)
	w.writeLinks(links)
	return w.finish(&packedHeader{scope: sc})
}

// encodeEnd is the end buffer of a finished span.
func encodeEnd(h *packedHeader, attrs []attribute.KeyValue, events []packedEvent, links []trace.Link) []byte {
	var w packedWriter
	w.spanAttrs(attrs)
	for _, e := range events {
		w.event(e.name, e.timeUnixNanos, e.attrs)
	}
	w.writeLinks(links)
	return w.finish(h)
}
