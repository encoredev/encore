// Package tracingtest provides an in-memory span recorder for testing traced
// code without the Encore runtime.
package tracingtest

import (
	"crypto/rand"
	"encoding/binary"
	"errors"
	"math"
	"sync"
	"testing"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/tracing"
	"sdk.encore.dev/v2/tracing/internal/testhook"
)

// Span represents a completed span recorded by a [Recorder].
type Span struct {
	// ScopeName and ScopeVersion identify the instrumentation scope;
	// ScopeVersion is empty when unset.
	ScopeName      string
	ScopeVersion   string
	Name           string
	Kind           trace.SpanKind
	TraceID        trace.TraceID
	SpanID         trace.SpanID
	ParentSpanID   trace.SpanID
	Tracestate     string
	StatusCode     codes.Code
	StatusMessage  string
	Attrs          []attribute.KeyValue
	Events         []Event
	Links          []Link
	StartUnixNanos uint64
	// EndUnixNanos is zero when the runtime's clock was used.
	EndUnixNanos uint64
}

// Attr returns the value of attribute key and reports whether it was set.
func (s Span) Attr(key attribute.Key) (attribute.Value, bool) {
	for _, a := range s.Attrs {
		if a.Key == key {
			return a.Value, true
		}
	}
	return attribute.Value{}, false
}

// Event represents a recorded span event.
type Event struct {
	Name          string
	TimeUnixNanos uint64
	Attrs         []attribute.KeyValue
}

// Link represents a recorded span link.
type Link struct {
	TraceID    trace.TraceID
	SpanID     trace.SpanID
	Tracestate string
	Attrs      []attribute.KeyValue
}

// Started records the initial metadata sent when a span started.
type Started struct {
	ScopeName    string
	ScopeVersion string
	Name         string
	Kind         uint8
	Parent       []byte
	Tracestate   string
	// Attrs and Links are the attributes and links supplied at span start.
	Attrs []attribute.KeyValue
	Links []Link
}

// Recorder captures started and ended spans in memory, assigning random IDs
// and propagating parent trace IDs and flags. Root spans are sampled by
// default unless configured via [Recorder.SetRootFlags].
type Recorder struct {
	mu        sync.Mutex
	rootFlags *trace.TraceFlags
	started   []Started
	spans     []Span
}

var _ sdkcore.Telemetry = (*Recorder)(nil)

func (r *Recorder) SpanStart(name string, kind uint8, parent []byte, tracestate string, startUnixNanos uint64, packed []byte) (sdkcore.SpanStart, error) {
	start, err := decode(packed)
	if err != nil {
		return sdkcore.SpanStart{}, err
	}
	var out sdkcore.SpanStart
	_, _ = rand.Read(out.Ctx[:24])
	r.mu.Lock()
	out.Ctx[24] = byte(trace.FlagsSampled)
	if r.rootFlags != nil {
		out.Ctx[24] = byte(*r.rootFlags)
	}
	r.mu.Unlock()
	if len(parent) == sdkcore.SpanContextLen {
		copy(out.Ctx[:16], parent[:16])
		out.Tracestate = tracestate
		out.Ctx[24] = parent[24]
	}
	out.StartUnixNanos = startUnixNanos
	if out.StartUnixNanos == 0 {
		out.StartUnixNanos = 1
	}
	r.mu.Lock()
	r.started = append(r.started, Started{ScopeName: start.ScopeName, ScopeVersion: start.ScopeVersion, Name: name, Kind: kind, Parent: append([]byte(nil), parent...), Tracestate: tracestate, Attrs: start.Attrs, Links: start.Links})
	r.mu.Unlock()
	return out, nil
}

func (r *Recorder) SpanEnd(packed []byte) error {
	s, err := decode(packed)
	if err != nil {
		return err
	}
	r.mu.Lock()
	r.spans = append(r.spans, s)
	r.mu.Unlock()
	return nil
}

func (r *Recorder) Dropped() uint64 { return 0 }

// SetRootFlags overrides the trace flags (head-sampling decision) assigned to
// new root spans started on r.
func (r *Recorder) SetRootFlags(f trace.TraceFlags) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.rootFlags = &f
}

// Started returns a copy of all span starts recorded so far.
func (r *Recorder) Started() []Started {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]Started(nil), r.started...)
}

// Spans returns a copy of all completed spans recorded so far, in end order.
func (r *Recorder) Spans() []Span {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]Span(nil), r.spans...)
}

// Find returns the first completed span named name, failing t if none exists.
func (r *Recorder) Find(t testing.TB, name string) Span {
	t.Helper()
	for _, s := range r.Spans() {
		if s.Name == name {
			return s
		}
	}
	var names []string
	for _, s := range r.Spans() {
		names = append(names, s.Name)
	}
	t.Fatalf("no span named %q found; recorded spans: %q", name, names)
	return Span{}
}

// Install creates a new [Recorder], installs it as both Encore's tracer
// provider and the global OpenTelemetry TracerProvider (with
// [tracing.Propagator]), and restores the previous providers when t finishes.
func Install(t testing.TB) *Recorder {
	r := &Recorder{}
	p := testhook.NewProvider(r).(*tracing.Provider)
	prevTP, prevProp := otel.GetTracerProvider(), otel.GetTextMapPropagator()
	prevEncore, _ := testhook.Provider.Load().(*tracing.Provider)
	testhook.Provider.Store(p)
	otel.SetTracerProvider(p)
	otel.SetTextMapPropagator(tracing.Propagator())
	t.Cleanup(func() {
		testhook.Provider.Store(prevEncore)
		otel.SetTracerProvider(prevTP)
		otel.SetTextMapPropagator(prevProp)
	})
	return r
}

// The packed layout, as documented by
// crates/encore_telemetry/src/packed.rs.
const (
	headerLen = 120
	attrLen   = 24
	itemLen   = 8
	eventLen  = 24
	linkLen   = 48
)

var errTruncated = errors.New("tracingtest: packed buffer truncated")

type reader struct {
	buf      []byte
	tableOff int
	err      error
}

func (r *reader) u32(off int) int {
	if off+4 > len(r.buf) {
		r.err = errTruncated
		return 0
	}
	return int(binary.LittleEndian.Uint32(r.buf[off:]))
}

func (r *reader) u64(off int) uint64 {
	if off+8 > len(r.buf) {
		r.err = errTruncated
		return 0
	}
	return binary.LittleEndian.Uint64(r.buf[off:])
}

func (r *reader) str(off int) string {
	start, n := r.tableOff+r.u32(off), r.u32(off+4)
	if r.err != nil || start+n > len(r.buf) {
		r.err = errTruncated
		return ""
	}
	return string(r.buf[start : start+n])
}

func decode(buf []byte) (Span, error) {
	if len(buf) < headerLen {
		return Span{}, errTruncated
	}
	if buf[0] != 1 {
		return Span{}, errors.New("tracingtest: unsupported packed version")
	}
	r := &reader{buf: buf}
	spanAttrs, nAttrs, nItems := r.u32(4), r.u32(8), r.u32(12)
	nEvents, nLinks := r.u32(16), r.u32(20)
	attrsOff := headerLen
	itemsOff := attrsOff + nAttrs*attrLen
	eventsOff := itemsOff + nItems*itemLen
	linksOff := eventsOff + nEvents*eventLen
	r.tableOff = linksOff + nLinks*linkLen
	if r.tableOff > len(buf) {
		return Span{}, errTruncated
	}

	attrs := make([]attribute.KeyValue, nAttrs)
	for i := range attrs {
		attrs[i] = r.attr(attrsOff+i*attrLen, itemsOff)
	}
	slice := func(first, n int) []attribute.KeyValue {
		if first+n > len(attrs) {
			r.err = errTruncated
			return nil
		}
		return attrs[first : first+n]
	}

	s := Span{
		ScopeName:      r.str(104),
		ScopeVersion:   r.str(112),
		Name:           r.str(24),
		Kind:           goKind(buf[1]),
		Tracestate:     r.str(40),
		StartUnixNanos: r.u64(80),
		EndUnixNanos:   r.u64(96),
		Attrs:          slice(0, spanAttrs),
	}
	// Packed status codes are UNSET=0 OK=1 ERROR=2; codes.Code is
	// Unset=0 Error=1 Ok=2.
	switch buf[2] {
	case 1:
		s.StatusCode = codes.Ok
	case 2:
		s.StatusCode = codes.Error
		s.StatusMessage = r.str(32)
	}
	copy(s.TraceID[:], buf[48:64])
	copy(s.SpanID[:], buf[64:72])
	copy(s.ParentSpanID[:], buf[72:80])
	for i := range nEvents {
		off := eventsOff + i*eventLen
		s.Events = append(s.Events, Event{
			Name:          r.str(off),
			TimeUnixNanos: r.u64(off + 8),
			Attrs:         slice(r.u32(off+16), r.u32(off+20)),
		})
	}
	for i := range nLinks {
		off := linksOff + i*linkLen
		var l Link
		copy(l.TraceID[:], buf[off:off+16])
		copy(l.SpanID[:], buf[off+16:off+24])
		l.Tracestate = r.str(off + 28)
		l.Attrs = slice(r.u32(off+36), r.u32(off+40))
		s.Links = append(s.Links, l)
	}
	if r.err != nil {
		return Span{}, r.err
	}
	return s, nil
}

func (r *reader) attr(off, itemsOff int) attribute.KeyValue {
	key := attribute.Key(r.str(off))
	v := off + 16
	first, n := r.u32(v), r.u32(v+4)
	item := func(j int) int { return itemsOff + (first+j)*itemLen }
	if t := r.buf[off+8]; t >= 4 && item(n) > len(r.buf) {
		r.err = errTruncated
		return attribute.KeyValue{}
	}
	switch r.buf[off+8] {
	case 0:
		return key.String(r.str(v))
	case 1:
		return key.Bool(r.buf[v] != 0)
	case 2:
		return key.Int64(int64(r.u64(v)))
	case 3:
		return key.Float64(math.Float64frombits(r.u64(v)))
	case 4:
		xs := make([]string, n)
		for j := range xs {
			xs[j] = r.str(item(j))
		}
		return key.StringSlice(xs)
	case 5:
		xs := make([]bool, n)
		for j := range xs {
			xs[j] = r.buf[item(j)] != 0
		}
		return key.BoolSlice(xs)
	case 6:
		xs := make([]int64, n)
		for j := range xs {
			xs[j] = int64(r.u64(item(j)))
		}
		return key.Int64Slice(xs)
	case 7:
		xs := make([]float64, n)
		for j := range xs {
			xs[j] = math.Float64frombits(r.u64(item(j)))
		}
		return key.Float64Slice(xs)
	default:
		r.err = errors.New("tracingtest: invalid attribute type")
		return attribute.KeyValue{}
	}
}

func goKind(k uint8) trace.SpanKind {
	switch k {
	case 1:
		return trace.SpanKindServer
	case 2:
		return trace.SpanKindClient
	case 3:
		return trace.SpanKindProducer
	case 4:
		return trace.SpanKindConsumer
	default:
		return trace.SpanKindInternal
	}
}
