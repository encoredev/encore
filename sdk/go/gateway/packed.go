package gateway

// The packed buffers hook events and replies cross the core's C ABI in. The
// layout is documented by the core, in
// crates/encore_sdk_core_gateway/src/packed.rs; this file reads batches and
// writes replies as it says.

import (
	"encoding/binary"
	"errors"
	"fmt"
	"math"
	"net/netip"
	"time"

	"go.opentelemetry.io/otel/attribute"
)

const packedVersion = 1

// Event kinds.
const (
	kindRequest      = 1
	kindRequestBody  = 2
	kindResponse     = 3
	kindResponseBody = 4
	kindComplete     = 5
	kindFinish       = 6
)

// Event flags.
const (
	flagReply = 1
	flagEnd   = 2
)

// Complete flags.
const (
	completeRejectedBy = 1
	completeError      = 2
	completeUpstream   = 4
)

// Reply kinds.
const (
	replyContinue = 0
	replyRespond  = 1
	replyFail     = 2
)

// event is a hook event, decoded.
type event struct {
	kind       uint8
	flags      uint8
	middleware uint32
	request    uint64
	// id is what a reply answers; 0 when none is awaited.
	id uint64
	// view is the request, for request and complete events.
	view *view
	// chunk is a body event's.
	chunk []byte
	// status and headers are a response event's, status a complete's too.
	status  int
	headers []pair
	done    *completedFacts
}

// view is a request as the core shows a Middleware it.
type view struct {
	gateway, service, route, method, path string
	host                                  string
	clientIP                              netip.Addr
	params, headers, query                []pair
	traceparent, tracestate               string
	fields                                map[string]string
	hooks                                 Hooks
}

// completedFacts are a complete event's, besides its view.
type completedFacts struct {
	rejectedBy       string
	err              error
	received         time.Time
	duration         time.Duration
	upstream         time.Duration
	requestBodySize  int64
	responseBodySize int64
}

var errTruncated = errors.New("truncated")

// reader reads a packed buffer in order.
type reader struct {
	b   []byte
	err error
}

func (r *reader) take(n int) []byte {
	if r.err != nil {
		return nil
	}
	if n < 0 || len(r.b) < n {
		r.err = errTruncated
		r.b = nil
		return nil
	}
	v := r.b[:n:n]
	r.b = r.b[n:]
	return v
}

func (r *reader) u8() uint8 {
	if b := r.take(1); b != nil {
		return b[0]
	}
	return 0
}

func (r *reader) u16() uint16 {
	if b := r.take(2); b != nil {
		return binary.LittleEndian.Uint16(b)
	}
	return 0
}

func (r *reader) u32() uint32 {
	if b := r.take(4); b != nil {
		return binary.LittleEndian.Uint32(b)
	}
	return 0
}

func (r *reader) u64() uint64 {
	if b := r.take(8); b != nil {
		return binary.LittleEndian.Uint64(b)
	}
	return 0
}

func (r *reader) bytes() []byte { return r.take(int(r.u32())) }

func (r *reader) str() string { return string(r.bytes()) }

func (r *reader) pairs() []pair {
	n := r.u32()
	if r.err != nil {
		return nil
	}
	// Each pair takes at least 8 bytes: never trust a count past them.
	if uint64(n)*8 > uint64(len(r.b)) {
		r.err = errTruncated
		return nil
	}
	ps := make([]pair, 0, n)
	for range n {
		ps = append(ps, pair{r.str(), r.str()})
	}
	return ps
}

func (r *reader) view() *view {
	v := &view{
		gateway: r.str(),
		service: r.str(),
		route:   r.str(),
		method:  r.str(),
		path:    r.str(),
		host:    r.str(),
	}
	if ip := r.str(); ip != "" {
		v.clientIP, _ = netip.ParseAddr(ip)
	}
	v.params = r.pairs()
	v.headers = r.pairs()
	v.query = r.pairs()
	// The cookies, which the core sends none of: a Request parses them from
	// its headers.
	r.pairs()
	v.traceparent = r.str()
	v.tracestate = r.str()
	if fields := r.pairs(); len(fields) > 0 {
		v.fields = make(map[string]string, len(fields))
		for _, f := range fields {
			v.fields[f.name] = f.value
		}
	}
	v.hooks = Hooks(r.u8())
	return v
}

// decodeBatch is a batch's sequence number and events. The events alias
// buf. When the batch cannot be read, known says whether its sequence number
// could be, so its place in the order is not waited for forever.
func decodeBatch(buf []byte) (seq uint64, known bool, events []event, err error) {
	r := &reader{b: buf}
	if v := r.u8(); r.err == nil && v != packedVersion {
		return 0, false, nil, fmt.Errorf("gateway: unsupported batch version %d", v)
	}
	r.take(3)
	n := r.u32()
	seq = r.u64()
	if r.err != nil {
		return 0, false, nil, fmt.Errorf("gateway: batch: %w", r.err)
	}
	events = make([]event, 0, n)
	for range n {
		e := event{kind: r.u8(), flags: r.u8()}
		r.take(2)
		e.middleware = r.u32()
		e.request = r.u64()
		e.id = r.u64()
		payload := &reader{b: r.bytes()}
		if r.err != nil {
			break
		}
		switch e.kind {
		case kindRequest:
			e.view = payload.view()
		case kindRequestBody, kindResponseBody:
			e.chunk = payload.b
			payload.b = nil
		case kindResponse:
			e.status = int(payload.u16())
			e.headers = payload.pairs()
		case kindComplete:
			e.view = payload.view()
			e.status = int(payload.u16())
			flags := payload.u8()
			done := &completedFacts{}
			rejectedBy, errMsg := payload.str(), payload.str()
			if flags&completeRejectedBy != 0 {
				done.rejectedBy = rejectedBy
			}
			if flags&completeError != 0 {
				done.err = errors.New(errMsg)
			}
			done.received = time.Unix(0, int64(payload.u64()))
			done.duration = time.Duration(payload.u64())
			if upstream := time.Duration(payload.u64()); flags&completeUpstream != 0 {
				done.upstream = upstream
			}
			done.requestBodySize = int64(payload.u64())
			done.responseBodySize = int64(payload.u64())
			e.done = done
		case kindFinish:
		default:
			// A kind this SDK does not know: skipped, as the length allows.
			continue
		}
		if payload.err != nil {
			return seq, true, nil, fmt.Errorf("gateway: event of kind %d: %w", e.kind, payload.err)
		}
		events = append(events, e)
	}
	if r.err != nil {
		return seq, true, nil, fmt.Errorf("gateway: batch: %w", r.err)
	}
	return seq, true, events, nil
}

// writer writes a packed reply.
type writer struct{ b []byte }

func (w *writer) u8(v uint8)   { w.b = append(w.b, v) }
func (w *writer) u16(v uint16) { w.b = binary.LittleEndian.AppendUint16(w.b, v) }
func (w *writer) u32(v uint32) { w.b = binary.LittleEndian.AppendUint32(w.b, v) }
func (w *writer) u64(v uint64) { w.b = binary.LittleEndian.AppendUint64(w.b, v) }

func (w *writer) str(s string) {
	w.u32(uint32(len(s)))
	w.b = append(w.b, s...)
}

func (w *writer) edits(edits []headerEdit) {
	w.u32(uint32(len(edits)))
	for _, e := range edits {
		w.u8(uint8(e.op))
		w.str(e.name)
		w.str(e.value)
	}
}

// encodeContinue is the reply letting a request through as d says.
func encodeContinue(d *decision) []byte {
	w := &writer{}
	w.u8(replyContinue)
	w.edits(d.edits)
	w.u32(uint32(len(d.fields)))
	for _, f := range d.fields {
		w.str(f.name)
		w.u8(1)
		w.str(f.value)
	}
	w.u32(uint32(len(d.attrs)))
	for _, a := range d.attrs {
		w.str(string(a.Key))
		switch a.Value.Type() {
		case attribute.BOOL:
			w.u8(1)
			if a.Value.AsBool() {
				w.u8(1)
			} else {
				w.u8(0)
			}
		case attribute.INT64:
			w.u8(2)
			w.u64(uint64(a.Value.AsInt64()))
		case attribute.FLOAT64:
			w.u8(3)
			w.u64(math.Float64bits(a.Value.AsFloat64()))
		default:
			w.u8(0)
			w.str(a.Value.Emit())
		}
	}
	w.u8(uint8(d.skip))
	return w.b
}

// encodeRespond is the reply answering a request with rej.
func encodeRespond(rej *Rejection) []byte {
	w := &writer{}
	w.u8(replyRespond)
	w.u16(uint16(rej.status))
	if rej.hasCode {
		w.str(rej.code.String())
	} else {
		w.str("")
	}
	w.str(rej.message)
	var n uint32
	for _, vs := range rej.header {
		n += uint32(len(vs))
	}
	w.u32(n)
	for name, vs := range rej.header {
		for _, v := range vs {
			w.str(name)
			w.str(v)
		}
	}
	if rej.hasCode {
		w.u8(0)
		w.u32(0)
	} else {
		w.u8(1)
		w.u32(uint32(len(rej.body)))
		w.b = append(w.b, rej.body...)
	}
	return w.b
}

// encodeFail is the reply failing a hook with message; panicked says it
// panicked rather than returned an error.
func encodeFail(panicked bool, message string) []byte {
	w := &writer{}
	w.u8(replyFail)
	if panicked {
		w.u8(1)
	} else {
		w.u8(0)
	}
	w.str(message)
	return w.b
}

// encodeResponseEdits is the reply editing a response's headers.
func encodeResponseEdits(edits []headerEdit) []byte {
	w := &writer{}
	w.u8(replyContinue)
	w.edits(edits)
	return w.b
}
