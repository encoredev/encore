package gateway

import (
	"encoding/binary"
	"math"
	"net/http"
	"net/netip"
	"reflect"
	"testing"
	"time"

	"go.opentelemetry.io/otel/attribute"
)

// The batches the core writes, written here as its layout says, and the
// replies this SDK writes, read back the same way: the layout is the core's
// (crates/encore_sdk_core_gateway/src/packed.rs), and both sides follow it.

// testEvent is an event as a test queues it.
type testEvent struct {
	kind       uint8
	flags      uint8
	middleware uint32
	request    uint64
	id         uint64
	view       *view
	chunk      []byte
	status     int
	headers    []pair
	done       *completedFacts
}

// encodeBatch is events as the core packs them, the seq'th batch.
func encodeBatch(seq uint64, events ...testEvent) []byte {
	w := &writer{}
	w.u8(packedVersion)
	w.b = append(w.b, 0, 0, 0)
	w.u32(uint32(len(events)))
	w.u64(seq)
	for _, e := range events {
		w.u8(e.kind)
		w.u8(e.flags)
		w.b = append(w.b, 0, 0)
		w.u32(e.middleware)
		w.u64(e.request)
		w.u64(e.id)
		p := &writer{}
		switch e.kind {
		case kindRequest:
			writeView(p, e.view)
		case kindRequestBody, kindResponseBody:
			p.b = append(p.b, e.chunk...)
		case kindResponse:
			p.u16(uint16(e.status))
			writePairs(p, e.headers)
		case kindComplete:
			writeView(p, e.view)
			p.u16(uint16(e.status))
			var flags uint8
			errMsg := ""
			if e.done.rejectedBy != "" {
				flags |= completeRejectedBy
			}
			if e.done.err != nil {
				flags |= completeError
				errMsg = e.done.err.Error()
			}
			if e.done.upstream != 0 {
				flags |= completeUpstream
			}
			p.u8(flags)
			p.str(e.done.rejectedBy)
			p.str(errMsg)
			p.u64(uint64(e.done.received.UnixNano()))
			p.u64(uint64(e.done.duration))
			p.u64(uint64(e.done.upstream))
			p.u64(uint64(e.done.requestBodySize))
			p.u64(uint64(e.done.responseBodySize))
		}
		w.u32(uint32(len(p.b)))
		w.b = append(w.b, p.b...)
	}
	return w.b
}

func writePairs(w *writer, ps []pair) {
	w.u32(uint32(len(ps)))
	for _, p := range ps {
		w.str(p.name)
		w.str(p.value)
	}
}

func writeView(w *writer, v *view) {
	for _, s := range []string{v.gateway, v.service, v.route, v.method, v.path, v.host} {
		w.str(s)
	}
	if v.clientIP.IsValid() {
		w.str(v.clientIP.String())
	} else {
		w.str("")
	}
	// The cookies are empty: no Middleware declares any.
	for _, ps := range [][]pair{v.params, v.headers, v.query, nil} {
		writePairs(w, ps)
	}
	w.str(v.traceparent)
	w.str(v.tracestate)
	var fields []pair
	for name, value := range v.fields {
		fields = append(fields, pair{name, value})
	}
	writePairs(w, fields)
	w.u8(uint8(v.hooks))
}

func testView() *view {
	return &view{
		gateway: "edge", service: "users", route: "/users/{id}", method: "GET",
		path: "/users/42", host: "api.example.com",
		params:      []pair{{"id", "42"}},
		headers:     []pair{{"authorization", "Bearer t"}, {"x-many", "a"}, {"x-many", "b"}},
		query:       []pair{{"page", "2"}},
		traceparent: "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
		tracestate:  "encore=rc",
		fields:      map[string]string{"user": "eyJpZCI6IjQyIn0"},
		hooks:       requestHook | CompleteHook,
	}
}

func TestABatchReadsBackAsTheCoreWroteIt(t *testing.T) {
	v := testView()
	v.clientIP = netip.MustParseAddr("10.0.0.1")
	done := &completedFacts{
		rejectedBy:       "auth",
		received:         time.Unix(1_700_000_000, 123),
		duration:         12 * time.Millisecond,
		requestBodySize:  3,
		responseBodySize: 120,
	}
	buf := encodeBatch(7,
		testEvent{kind: kindRequest, flags: flagReply, middleware: 1, request: 9, id: 99, view: v},
		testEvent{kind: kindRequestBody, flags: flagEnd, middleware: 1, request: 9, chunk: []byte("a\x00b")},
		testEvent{kind: kindResponse, flags: flagReply, middleware: 0, request: 9, id: 100, status: 201, headers: []pair{{"content-type", "text/plain"}}},
		testEvent{kind: kindComplete, middleware: 1, request: 9, view: v, status: 403, done: done},
		testEvent{kind: kindFinish, middleware: 1, request: 9},
	)
	seq, _, events, err := decodeBatch(buf)
	if err != nil {
		t.Fatal(err)
	}
	if seq != 7 || len(events) != 5 {
		t.Fatalf("seq %d, %d events", seq, len(events))
	}
	if e := events[0]; e.kind != kindRequest || e.middleware != 1 || e.request != 9 || e.id != 99 || !reflect.DeepEqual(e.view, v) {
		t.Errorf("request event: %+v", e)
	}
	if e := events[1]; string(e.chunk) != "a\x00b" || e.flags&flagEnd == 0 {
		t.Errorf("body event: %+v", e)
	}
	if e := events[2]; e.status != 201 || !reflect.DeepEqual(e.headers, []pair{{"content-type", "text/plain"}}) {
		t.Errorf("response event: %+v", e)
	}
	if e := events[3]; e.status != 403 || !reflect.DeepEqual(e.done, done) || !reflect.DeepEqual(e.view, v) {
		t.Errorf("complete event: %+v %+v", e, e.done)
	}
	if e := events[4]; e.kind != kindFinish {
		t.Errorf("finish event: %+v", e)
	}
}

func TestABatchThatDoesNotDecodeIsAnError(t *testing.T) {
	good := encodeBatch(0, testEvent{kind: kindRequest, flags: flagReply, id: 1, view: testView()})
	for _, buf := range [][]byte{nil, good[:len(good)-1], {2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0}} {
		if _, _, _, err := decodeBatch(buf); err == nil {
			t.Errorf("%x decoded", buf)
		}
	}
	// A pair count past the payload is refused, not allocated.
	bad := encodeBatch(0, testEvent{kind: kindResponse, status: 200})
	binary.LittleEndian.PutUint32(bad[len(bad)-4:], math.MaxUint32)
	if _, _, _, err := decodeBatch(bad); err == nil {
		t.Error("a huge pair count decoded")
	}
	// An event of a kind this SDK does not know is skipped.
	unknown := encodeBatch(3, testEvent{kind: 42}, testEvent{kind: kindFinish, request: 5})
	_, _, events, err := decodeBatch(unknown)
	if err != nil || len(events) != 1 || events[0].request != 5 {
		t.Errorf("%v %+v", err, events)
	}
}

// replyReader reads a reply back.
type replyReader struct{ reader }

func (r *replyReader) edits() []headerEdit {
	n := r.u32()
	var edits []headerEdit
	for range n {
		edits = append(edits, headerEdit{editOp(r.u8()), r.str(), r.str()})
	}
	return edits
}

func TestAContinueReplyHoldsTheDecision(t *testing.T) {
	d := &decision{
		edits:  []headerEdit{{editSet, "X-User", "42"}, {editAdd, "x-tag", "a"}, {editDel, "x-drop", ""}},
		fields: []fieldSet{{"user", "eyJ9"}},
		attrs: []attribute.KeyValue{
			attribute.String("s", "v"), attribute.Bool("b", true), attribute.Int64("i", -3),
			attribute.Float64("f", 1.5), attribute.StringSlice("l", []string{"x", "y"}),
		},
		skip: ResponseHook | CompleteHook,
	}
	r := &replyReader{reader{b: encodeContinue(d)}}
	if k := r.u8(); k != replyContinue {
		t.Fatalf("kind %d", k)
	}
	if edits := r.edits(); !reflect.DeepEqual(edits, d.edits) {
		t.Errorf("edits %v", edits)
	}
	if n := r.u32(); n != 1 || r.str() != "user" || r.u8() != 1 || r.str() != "eyJ9" {
		t.Error("fields")
	}
	if n := r.u32(); n != 5 {
		t.Fatalf("%d attributes", n)
	}
	if r.str() != "s" || r.u8() != 0 || r.str() != "v" {
		t.Error("string attribute")
	}
	if r.str() != "b" || r.u8() != 1 || r.u8() != 1 {
		t.Error("bool attribute")
	}
	if r.str() != "i" || r.u8() != 2 || int64(r.u64()) != -3 {
		t.Error("int attribute")
	}
	if r.str() != "f" || r.u8() != 3 || math.Float64frombits(r.u64()) != 1.5 {
		t.Error("float attribute")
	}
	if r.str() != "l" || r.u8() != 0 || r.str() != `["x","y"]` {
		t.Error("slice attribute, as its string form")
	}
	if Hooks(r.u8()) != ResponseHook|CompleteHook || len(r.b) != 0 || r.err != nil {
		t.Error("skip, or trailing bytes")
	}
}

func TestARespondReplyHoldsTheRejection(t *testing.T) {
	r := &replyReader{reader{b: encodeRespond(Reject(ResourceExhausted, "slow down").WithHeader("Retry-After", "3"))}}
	if r.u8() != replyRespond || r.u16() != 429 || r.str() != "resource_exhausted" || r.str() != "slow down" {
		t.Fatal("head")
	}
	if r.u32() != 1 || r.str() != "Retry-After" || r.str() != "3" {
		t.Error("headers")
	}
	if r.u8() != 0 || r.u32() != 0 || len(r.b) != 0 {
		t.Error("an error has no body")
	}

	r = &replyReader{reader{b: encodeRespond(Respond(http.StatusFound, http.Header{"Location": {"/login"}}, []byte("go")))}}
	if r.u8() != replyRespond || r.u16() != 302 || r.str() != "" || r.str() != "" {
		t.Fatal("head")
	}
	if r.u32() != 1 || r.str() != "Location" || r.str() != "/login" {
		t.Error("headers")
	}
	if r.u8() != 1 || string(r.bytes()) != "go" || len(r.b) != 0 {
		t.Error("body")
	}
}

func TestFailAndResponseReplies(t *testing.T) {
	r := &replyReader{reader{b: encodeFail(true, "nil map")}}
	if r.u8() != replyFail || r.u8() != 1 || r.str() != "nil map" || len(r.b) != 0 {
		t.Error("fail")
	}
	r = &replyReader{reader{b: encodeResponseEdits([]headerEdit{{editSet, "x-limit", "10"}})}}
	if r.u8() != replyContinue || !reflect.DeepEqual(r.edits(), []headerEdit{{editSet, "x-limit", "10"}}) || len(r.b) != 0 {
		t.Error("response edits")
	}
}
