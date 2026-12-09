package gateway

import (
	"context"
	"errors"
	"fmt"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

// fakeCore is the core as a dispatcher pulls from it: batches the test
// queues, and the replies the dispatcher sends.
type fakeCore struct {
	batches chan []byte
	closed  atomic.Bool
	mu      sync.Mutex
	replies map[uint64][]byte
	replied chan uint64
}

func newFakeCore() *fakeCore {
	return &fakeCore{
		batches: make(chan []byte, 64),
		replies: map[uint64][]byte{},
		replied: make(chan uint64, 64),
	}
}

func (f *fakeCore) next(uint32, time.Duration) ([]byte, bool, error) {
	select {
	case b := <-f.batches:
		return b, false, nil
	case <-time.After(5 * time.Millisecond):
		if f.closed.Load() && len(f.batches) == 0 {
			return nil, true, nil
		}
		return nil, false, nil
	}
}

func (f *fakeCore) reply(id uint64, reply []byte) (bool, error) {
	f.mu.Lock()
	f.replies[id] = reply
	f.mu.Unlock()
	f.replied <- id
	return false, nil
}

// await is the reply to the event id.
func (f *fakeCore) await(t *testing.T, id uint64) *replyReader {
	t.Helper()
	timeout := time.After(5 * time.Second)
	for {
		f.mu.Lock()
		r, ok := f.replies[id]
		f.mu.Unlock()
		if ok {
			return &replyReader{reader{b: r}}
		}
		select {
		case <-f.replied:
		case <-timeout:
			t.Fatalf("no reply to %d", id)
		}
	}
}

// log records the hooks called, in order.
type log struct {
	mu    sync.Mutex
	calls []string
}

func (l *log) add(s string) {
	l.mu.Lock()
	l.calls = append(l.calls, s)
	l.mu.Unlock()
}

func (l *log) get() []string {
	l.mu.Lock()
	defer l.mu.Unlock()
	return append([]string(nil), l.calls...)
}

func dispatching(t *testing.T, mws ...*Middleware) (*dispatcher, *fakeCore) {
	t.Helper()
	core := newFakeCore()
	d := newDispatcher(core, len(mws))
	for i, mw := range mws {
		d.add(uint32(i), mw)
	}
	return d, core
}

func TestALanesEventsRunInOrderWhateverOrderBatchesArriveIn(t *testing.T) {
	var calls log
	mw := &Middleware{
		Name: "audit",
		OnRequest: func(ctx context.Context, req *Request) error {
			// Slow, so the events behind it wait.
			time.Sleep(20 * time.Millisecond)
			calls.add("request")
			req.SetState("seen")
			return nil
		},
		OnRequestBody: func(ctx context.Context, req *Request, chunk []byte, end bool) {
			calls.add("body " + string(chunk))
		},
		OnComplete: func(ctx context.Context, done *Completed) {
			calls.add("complete " + done.Request.State().(string))
		},
	}
	d, core := dispatching(t, mw)
	done := &completedFacts{received: time.Now()}
	// The second batch arrives first: it waits for the first.
	d.deliver(1, mustEvents(t, encodeBatch(1,
		testEvent{kind: kindRequestBody, request: 7, chunk: []byte("b")},
		testEvent{kind: kindComplete, request: 7, view: testView(), status: 200, done: done},
		testEvent{kind: kindFinish, request: 7},
	)))
	if len(d.lanes) != 0 {
		t.Fatal("a later batch ran before an earlier one")
	}
	d.deliver(0, mustEvents(t, encodeBatch(0,
		testEvent{kind: kindRequest, flags: flagReply, request: 7, id: 1, view: testView()},
		testEvent{kind: kindRequestBody, request: 7, chunk: []byte("a")},
	)))
	core.await(t, 1)
	d.running.Wait()
	if got := calls.get(); !reflect.DeepEqual(got, []string{"request", "body a", "body b", "complete seen"}) {
		t.Errorf("calls %v", got)
	}
	// The finish dropped the lane, and the state with it.
	if len(d.lanes) != 0 {
		t.Errorf("%d lanes left", len(d.lanes))
	}
}

func TestLanesOfDifferentRequestsRunConcurrently(t *testing.T) {
	release := make(chan struct{})
	var started sync.WaitGroup
	started.Add(2)
	mw := &Middleware{Name: "slow", OnRequest: func(ctx context.Context, req *Request) error {
		started.Done()
		<-release
		return nil
	}}
	d, core := dispatching(t, mw)
	d.deliver(0, mustEvents(t, encodeBatch(0,
		testEvent{kind: kindRequest, flags: flagReply, request: 1, id: 1, view: testView()},
		testEvent{kind: kindRequest, flags: flagReply, request: 2, id: 2, view: testView()},
	)))
	started.Wait()
	close(release)
	core.await(t, 1)
	core.await(t, 2)
}

func mustEvents(t *testing.T, buf []byte) []event {
	t.Helper()
	_, _, events, err := decodeBatch(buf)
	if err != nil {
		t.Fatal(err)
	}
	return events
}

// onRequest is the reply to a request event for a Middleware with hook.
func onRequest(t *testing.T, hook func(ctx context.Context, req *Request) error) *replyReader {
	t.Helper()
	d, core := dispatching(t, &Middleware{Name: "m", OnRequest: hook})
	d.deliver(0, mustEvents(t, encodeBatch(0, testEvent{kind: kindRequest, flags: flagReply, request: 1, id: 5, view: testView()})))
	return core.await(t, 5)
}

func TestWhatOnRequestReturnsIsItsReply(t *testing.T) {
	r := onRequest(t, func(ctx context.Context, req *Request) error {
		req.SetHeader("x-user", "42")
		req.SetAttributes(attribute.String("user.id", "42"))
		req.Skip(ResponseHook)
		return Set(req, testTenant, "acme")
	})
	if r.u8() != replyContinue || !reflect.DeepEqual(r.edits(), []headerEdit{{editSet, "x-user", "42"}}) {
		t.Fatal("continue")
	}
	if r.u32() != 1 || r.str() != "tenant" || r.u8() != 1 || r.str() != "ImFjbWUi" {
		t.Error("field")
	}
	if r.u32() != 1 || r.str() != "user.id" || r.u8() != 0 || r.str() != "42" || Hooks(r.u8()) != ResponseHook {
		t.Error("attribute or skip")
	}

	r = onRequest(t, func(context.Context, *Request) error {
		return Reject(Unauthenticated, "no token")
	})
	if r.u8() != replyRespond || r.u16() != 401 || r.str() != "unauthenticated" || r.str() != "no token" {
		t.Error("a Rejection")
	}
	r = onRequest(t, func(context.Context, *Request) error {
		return fmt.Errorf("checking access: %w", Reject(PermissionDenied, "not yours"))
	})
	if r.u8() != replyRespond || r.u16() != 403 || r.str() != "permission_denied" || r.str() != "not yours" {
		t.Error("a wrapped Rejection")
	}
	r = onRequest(t, func(context.Context, *Request) error { return errors.New("db down") })
	if r.u8() != replyFail || r.u8() != 0 || r.str() != "db down" {
		t.Error("an error")
	}
	r = onRequest(t, func(context.Context, *Request) error { panic("nil map") })
	if r.u8() != replyFail || r.u8() != 1 || r.str() != "nil map" {
		t.Error("a panic")
	}
	// What a request kept is useless once OnRequest returns.
	var kept *Request
	onRequest(t, func(ctx context.Context, req *Request) error { kept = req; return nil })
	if msg := panics(func() { kept.SetHeader("x", "y") }); !strings.Contains(msg, "only for OnRequest") {
		t.Errorf("panicked with %q", msg)
	}
}

func TestAHooksContextCarriesItsRequestsTraceFieldsAndDeadline(t *testing.T) {
	var sc trace.SpanContext
	var user testUser
	var deadline time.Time
	onRequest(t, func(ctx context.Context, req *Request) error {
		sc = trace.SpanContextFromContext(ctx)
		user, _ = testCurrentUser.Get(ctx)
		deadline, _ = ctx.Deadline()
		return nil
	})
	if sc.TraceID().String() != "0af7651916cd43dd8448eb211c80319c" || sc.SpanID().String() != "b7ad6b7169203331" {
		t.Errorf("trace %v", sc)
	}
	if user.ID != "42" {
		t.Error("fields")
	}
	if until := time.Until(deadline); until <= 0 || until > defaultTimeout {
		t.Errorf("deadline in %v", until)
	}
}

func TestAMiddlewareWithoutOnRequestIsToldOfTheRequestForItsLaterHooks(t *testing.T) {
	var path string
	mw := &Middleware{
		Name: "headers",
		OnResponse: func(ctx context.Context, req *Request, resp *Response) {
			path = req.Path
			if resp.Status == 200 && resp.Header("content-type") == "text/plain" {
				resp.SetHeader("x-checked", "yes")
			}
		},
	}
	d, core := dispatching(t, mw)
	d.deliver(0, mustEvents(t, encodeBatch(0,
		// Awaiting no reply.
		testEvent{kind: kindRequest, request: 3, view: testView()},
		testEvent{kind: kindResponse, flags: flagReply, request: 3, id: 8, status: 200, headers: []pair{{"content-type", "text/plain"}}},
	)))
	r := core.await(t, 8)
	if r.u8() != replyContinue || !reflect.DeepEqual(r.edits(), []headerEdit{{editSet, "x-checked", "yes"}}) {
		t.Error("response edits")
	}
	d.running.Wait()
	if path != "/users/42" {
		t.Errorf("path %q", path)
	}
	core.mu.Lock()
	defer core.mu.Unlock()
	if len(core.replies) != 1 {
		t.Errorf("replies %v", core.replies)
	}
}

func TestABodyOrCompleteHookThatPanicsIsLogged(t *testing.T) {
	var completed atomic.Bool
	mw := &Middleware{
		Name:          "m",
		OnRequestBody: func(context.Context, *Request, []byte, bool) { panic("body") },
		OnComplete:    func(context.Context, *Completed) { completed.Store(true); panic("complete") },
	}
	d, _ := dispatching(t, mw)
	d.deliver(0, mustEvents(t, encodeBatch(0,
		testEvent{kind: kindRequestBody, request: 1, chunk: []byte("x")},
		testEvent{kind: kindComplete, request: 1, view: testView(), done: &completedFacts{}},
		testEvent{kind: kindFinish, request: 1},
	)))
	d.running.Wait()
	if !completed.Load() {
		t.Error("the panic in OnRequestBody stopped the lane")
	}
}

func TestPullingEndsOnceTheCoreClosesAndTheLanesDrain(t *testing.T) {
	var completes atomic.Int32
	mw := &Middleware{Name: "m", OnComplete: func(context.Context, *Completed) {
		time.Sleep(10 * time.Millisecond)
		completes.Add(1)
	}}
	d, core := dispatching(t, mw)
	d.start(3)
	for seq := range uint64(10) {
		core.batches <- encodeBatch(seq,
			testEvent{kind: kindComplete, request: seq, view: testView(), done: &completedFacts{}},
			testEvent{kind: kindFinish, request: seq},
		)
	}
	core.closed.Store(true)
	select {
	case <-d.done:
	case <-time.After(5 * time.Second):
		t.Fatal("never done")
	}
	if completes.Load() != 10 {
		t.Errorf("%d completes", completes.Load())
	}
}

// An unreadable batch loses its events, never the order: the batches after
// it are handed on, whether its sequence number could be read or not.
func TestAnUnreadableBatchDoesNotStallTheOnesAfterIt(t *testing.T) {
	d, _ := dispatching(t, &Middleware{Name: "audit", OnComplete: func(context.Context, *Completed) {}})
	state := func() (uint64, int) {
		d.seqMu.Lock()
		defer d.seqMu.Unlock()
		return d.nextSeq, len(d.pending)
	}

	// Batch 0's events were unreadable, but its header was.
	d.deliver(0, nil)
	if next, pending := state(); next != 1 || pending != 0 {
		t.Fatalf("after an unreadable batch 0: next %d, %d pending", next, pending)
	}

	// Batch 2 arrives; batch 1 is lost, header and all.
	d.deliver(2, mustEvents(t, encodeBatch(2, testEvent{kind: kindFinish, request: 2})))
	if next, pending := state(); next != 1 || pending != 1 {
		t.Fatalf("batch 2 should wait for 1: next %d, %d pending", next, pending)
	}
	d.lose()
	if next, pending := state(); next != 3 || pending != 0 {
		t.Fatalf("a lost batch should be skipped: next %d, %d pending", next, pending)
	}

	// A batch behind the skipped gap is handed on late, not kept forever.
	d.deliver(1, mustEvents(t, encodeBatch(1, testEvent{kind: kindFinish, request: 1})))
	if next, pending := state(); next != 3 || pending != 0 {
		t.Fatalf("a late batch should not be kept: next %d, %d pending", next, pending)
	}
}
