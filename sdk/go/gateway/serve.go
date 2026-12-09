package gateway

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"runtime/debug"
	"slices"
	"sync"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/appconf"
	"sdk.encore.dev/v2/appruntime/shared/drain"
	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/shutdown"
)

// Serve starts the gateway hosted by this service, executing mw on incoming
// requests in order until Encore completes graceful shutdown. Call Serve at
// the end of main instead of starting an HTTP server:
//
//	func main() {
//		if err := gateway.Serve(authenticate, limit); err != nil {
//			log.Fatal(err)
//		}
//	}
//
// Serve initializes the Encore runtime (just like encore.Start) so Pub/Sub
// subscriptions in this service also run. During graceful shutdown, the
// gateway stops accepting new requests, drains in-flight requests, and runs
// pending OnComplete hooks before infrastructure connections close. Serve
// returns once shutdown completes: nil if it finished within the deadline, or
// [shutdown.ErrTimeout] or [shutdown.ErrFailed] otherwise, leaving process
// exit to main.
//
// Serve returns immediately with an error if the gateway fails to start, such
// as when:
//
//   - the service does not host a gateway (its encore.service.json is missing
//     a "gateway" section);
//   - the binary was not built with the encore_gateway build tag (Encore adds
//     this tag automatically when encore.service.json includes "gateway");
//   - any middleware is invalid (duplicate or non-kebab-case Name, no hooks
//     defined, negative Timeout, or an invalid [Matcher] such as a bad [Regexp]);
//   - the process is not running under Encore, or Serve was called more than once.
func Serve(mw ...*Middleware) error {
	if _, err := start(mw); err != nil {
		return err
	}
	return shutdown.Wait().Err()
}

// start initializes and starts the gateway dispatcher with mw.
func start(mw []*Middleware) (*dispatcher, error) {
	if !appconf.UnderEncore() {
		return nil, errors.New("gateway: Serve serves the gateway of a service Encore runs, as under encore run; this process is not one")
	}
	if !sdkcore.GatewayRuntime {
		return nil, errors.New("gateway: this program is not built with the gateway runtime (the encore_gateway " +
			"build tag): Encore builds a service with it when its encore.service.json has a \"gateway\" section; " +
			"add one, or build the program with -tags encore_gateway")
	}
	if err := check(mw); err != nil {
		return nil, err
	}
	serving.Lock()
	defer serving.Unlock()
	if serving.started {
		return nil, errors.New("gateway: Serve is called once")
	}

	// Before anything can begin the shutdown: Serve returns once it is
	// complete, and Encore must not exit the process first.
	sdkcore.LeaveExitToApp()
	sdkcore.InitLogging()
	sdkcore.Start()
	d := newDispatcher(coreBinding{}, len(mw))
	for _, m := range mw {
		spec, err := m.spec()
		if err != nil {
			return nil, err
		}
		id, err := sdkcore.GatewayRegister(spec)
		if err != nil {
			return nil, fmt.Errorf("gateway: middleware %q: %w", m.Name, err)
		}
		d.add(id, m)
	}
	if err := sdkcore.GatewayServe(); err != nil {
		return nil, fmt.Errorf("gateway: %w", err)
	}
	serving.started = true

	// Keep infrastructure open until the gateway stops and all active hooks
	// return.
	drain.Register(func(ctx context.Context) error {
		select {
		case <-d.done:
			return nil
		case <-ctx.Done():
			return errors.New("gateway: middleware hooks were still running when the time to drain was over")
		}
	})
	d.start(pullers)
	return d, nil
}

var serving struct {
	sync.Mutex
	started bool
}

// pullers is the number of goroutines pulling event batches from the core.
const pullers = 4

// check validates middleware definitions on the Go side before registration.
func check(mw []*Middleware) error {
	seen := map[string]bool{}
	for i, m := range mw {
		if m == nil {
			return fmt.Errorf("gateway: middleware %d is nil", i)
		}
		if m.hooks() == 0 {
			return fmt.Errorf("gateway: middleware %q sets no hook", m.Name)
		}
		if seen[m.Name] {
			return fmt.Errorf("gateway: two middleware are named %q", m.Name)
		}
		seen[m.Name] = true
		if m.Timeout < 0 {
			return fmt.Errorf("gateway: middleware %q has a negative Timeout", m.Name)
		}
	}
	return nil
}

// binding abstracts the gateway core calls so tests can substitute a fake.
type binding interface {
	next(max uint32, timeout time.Duration) (batch []byte, closed bool, err error)
	reply(id uint64, reply []byte) (expired bool, err error)
}

type coreBinding struct{}

func (coreBinding) next(max uint32, timeout time.Duration) ([]byte, bool, error) {
	return sdkcore.GatewayNext(max, timeout)
}

func (coreBinding) reply(id uint64, reply []byte) (bool, error) {
	return sdkcore.GatewayReply(id, reply)
}

// registered wraps a Middleware registered with the dispatcher.
type registered struct {
	mw *Middleware
}

// dispatcher pulls events from the core and dispatches them to middleware hooks.
//
// Events for a given (middleware, request) pair run sequentially in a lane in
// the order queued by the core. Because multiple pullers fetch batches
// concurrently, batches are reordered by sequence number before enqueueing.
type dispatcher struct {
	core binding
	mws  map[uint32]*registered

	seqMu   sync.Mutex
	nextSeq uint64
	pending map[uint64][]event
	// lost counts unreadable batches whose sequence numbers are unknown, so
	// advance can skip over the resulting gaps rather than stalling.
	lost int

	lanesMu sync.Mutex
	lanes   map[laneKey]*lane
	running sync.WaitGroup

	// done is closed once the core closes and every lane has drained.
	done chan struct{}
}

type laneKey struct {
	middleware uint32
	request    uint64
}

// lane queues events and per-request state for a single (middleware, request) pair.
type lane struct {
	key     laneKey
	events  []event
	running bool
	// req holds the Request once its request event has been processed.
	req *Request
	// state holds per-request state for the middleware.
	state any
}

func newDispatcher(core binding, n int) *dispatcher {
	return &dispatcher{
		core:    core,
		mws:     make(map[uint32]*registered, n),
		pending: map[uint64][]event{},
		lanes:   map[laneKey]*lane{},
		done:    make(chan struct{}),
	}
}

func (d *dispatcher) add(id uint32, mw *Middleware) {
	d.mws[id] = &registered{mw: mw}
}

// start launches n puller goroutines and closes d.done once all lanes finish.
func (d *dispatcher) start(n int) {
	var pulling sync.WaitGroup
	for range n {
		pulling.Go(d.pull)
	}
	go func() {
		pulling.Wait()
		d.running.Wait()
		close(d.done)
	}()
}

// pull fetches and delivers batches until the core closes.
func (d *dispatcher) pull() {
	backoff := 10 * time.Millisecond
	for {
		batch, closed, err := d.core.next(64, time.Second)
		switch {
		case closed:
			return
		case err != nil:
			sdkcore.Log(sdkcore.LogError, logger, "cannot take the gateway's middleware events", map[string]any{"exception.message": err.Error()})
			time.Sleep(backoff)
			backoff = min(2*backoff, time.Second)
			continue
		case batch == nil:
			continue
		}
		backoff = 10 * time.Millisecond
		seq, known, events, err := decodeBatch(batch)
		if err != nil {
			// Protocol mismatch between SDK and core. Drop the batch's events
			// (pending hooks will time out) without blocking later batches.
			sdkcore.Log(sdkcore.LogError, logger, "cannot read the gateway's middleware events; they are lost", map[string]any{"exception.message": err.Error()})
			if known {
				d.deliver(seq, nil)
			} else {
				d.lose()
			}
			continue
		}
		d.deliver(seq, events)
	}
}

// deliver enqueues batch seq once all preceding batches have been delivered.
func (d *dispatcher) deliver(seq uint64, events []event) {
	d.seqMu.Lock()
	defer d.seqMu.Unlock()
	if seq < d.nextSeq {
		// Arrived after a gap was skipped for a lost batch; deliver immediately.
		for _, e := range events {
			d.enqueue(e)
		}
		return
	}
	d.pending[seq] = events
	d.advance()
}

// lose records an unreadable batch whose sequence number could not be decoded.
func (d *dispatcher) lose() {
	d.seqMu.Lock()
	defer d.seqMu.Unlock()
	d.lost++
	d.advance()
}

// advance delivers consecutive pending batches, skipping gaps accounted for by
// lost batches. Must be called with seqMu held.
func (d *dispatcher) advance() {
	for {
		events, ok := d.pending[d.nextSeq]
		if !ok {
			if d.lost == 0 || len(d.pending) == 0 {
				return
			}
			d.lost--
			d.nextSeq = slices.Min(slices.Collect(maps.Keys(d.pending)))
			continue
		}
		delete(d.pending, d.nextSeq)
		d.nextSeq++
		for _, e := range events {
			d.enqueue(e)
		}
	}
}

// enqueue appends e to its lane and starts the lane goroutine if idle.
func (d *dispatcher) enqueue(e event) {
	key := laneKey{e.middleware, e.request}
	d.lanesMu.Lock()
	defer d.lanesMu.Unlock()
	l := d.lanes[key]
	if l == nil {
		l = &lane{key: key}
		d.lanes[key] = l
	}
	l.events = append(l.events, e)
	if !l.running {
		l.running = true
		d.running.Add(1)
		go d.run(l)
	}
}

// run processes all queued events in l and removes l on kindFinish.
func (d *dispatcher) run(l *lane) {
	defer d.running.Done()
	for {
		d.lanesMu.Lock()
		if len(l.events) == 0 {
			l.running = false
			d.lanesMu.Unlock()
			return
		}
		e := l.events[0]
		l.events = l.events[1:]
		if e.kind == kindFinish {
			delete(d.lanes, l.key)
		}
		d.lanesMu.Unlock()
		d.handle(l, e)
	}
}

const logger = "sdk.encore.dev/v2/gateway"

// handle invokes the hook for e and sends a reply when expected by the core.
func (d *dispatcher) handle(l *lane, e event) {
	reg := d.mws[e.middleware]
	if reg == nil {
		if e.id != 0 {
			d.reply(e, encodeFail(false, fmt.Sprintf("no middleware is registered as %d", e.middleware)))
		}
		return
	}
	mw := reg.mw
	switch e.kind {
	case kindRequest:
		req := newRequest(reg, l, e.request, e.view)
		l.req = req
		if e.id == 0 {
			// Request metadata delivered for downstream hooks; no OnRequest hook.
			return
		}
		d.reply(e, d.onRequest(mw, req))
	case kindRequestBody, kindResponseBody:
		hook, name := mw.OnRequestBody, "OnRequestBody"
		if e.kind == kindResponseBody {
			hook, name = mw.OnResponseBody, "OnResponseBody"
		}
		if hook == nil {
			return
		}
		req := d.request(reg, l, e.request)
		end := e.flags&flagEnd != 0
		guard(mw, name, func() { hook(req.trace, req, e.chunk, end) })
	case kindResponse:
		d.reply(e, d.onResponse(reg, d.request(reg, l, e.request), e))
	case kindComplete:
		if mw.OnComplete == nil {
			return
		}
		req := newRequest(reg, l, e.request, e.view)
		done := &Completed{
			Request:          req,
			Status:           e.status,
			RejectedBy:       e.done.rejectedBy,
			Err:              e.done.err,
			Received:         e.done.received,
			Duration:         e.done.duration,
			UpstreamDuration: e.done.upstream,
			RequestBodySize:  e.done.requestBodySize,
			ResponseBodySize: e.done.responseBodySize,
		}
		guard(mw, "OnComplete", func() { mw.OnComplete(req.trace, done) })
	case kindFinish:
		l.req, l.state = nil, nil
	}
}

// request returns l's Request, creating a minimal fallback if the initial
// request event was not received.
func (d *dispatcher) request(reg *registered, l *lane, id uint64) *Request {
	if l.req == nil {
		l.req = newRequest(reg, l, id, &view{})
	}
	return l.req
}

// onRequest invokes mw.OnRequest and encodes the decision reply.
func (d *dispatcher) onRequest(mw *Middleware, req *Request) (reply []byte) {
	if mw.OnRequest == nil {
		return encodeContinue(&decision{})
	}
	ctx, cancel := context.WithTimeout(req.trace, mw.timeout())
	defer cancel()
	req.deciding.Store(true)
	defer req.deciding.Store(false)
	defer func() {
		if r := recover(); r != nil {
			logPanic(mw, "OnRequest", r)
			reply = encodeFail(true, fmt.Sprint(r))
		}
	}()
	err := mw.OnRequest(ctx, req)
	if err == nil {
		return encodeContinue(&req.decision)
	}
	if rej := rejection(err); rej != nil {
		return encodeRespond(rej)
	}
	return encodeFail(false, err.Error())
}

// onResponse invokes mw.OnResponse and encodes any response header edits.
func (d *dispatcher) onResponse(reg *registered, req *Request, e event) (reply []byte) {
	mw := reg.mw
	if mw.OnResponse == nil {
		return encodeResponseEdits(nil)
	}
	resp := &Response{
		Status:     e.status,
		middleware: mw.Name,
		headers:    e.headers,
	}
	ctx, cancel := context.WithTimeout(req.trace, mw.timeout())
	defer cancel()
	resp.editing.Store(true)
	defer resp.editing.Store(false)
	defer func() {
		if r := recover(); r != nil {
			logPanic(mw, "OnResponse", r)
			reply = encodeFail(true, fmt.Sprint(r))
		}
	}()
	mw.OnResponse(ctx, req, resp)
	return encodeResponseEdits(resp.edits)
}

func (d *dispatcher) reply(e event, reply []byte) {
	if _, err := d.core.reply(e.id, reply); err != nil {
		sdkcore.Log(sdkcore.LogError, logger, "cannot answer a middleware hook", map[string]any{"exception.message": err.Error()})
	}
}

// newRequest constructs a Request for reg from v, sharing l's state slot.
func newRequest(reg *registered, l *lane, id uint64, v *view) *Request {
	ctx := traceContext(v.traceparent, v.tracestate, v.fields)
	trace, live := reqfields.WithLive(ctx)
	return &Request{
		ID:         id,
		Method:     v.method,
		Host:       v.host,
		Path:       v.path,
		Service:    v.service,
		Route:      v.route,
		middleware: reg.mw.Name,
		clientIP:   v.clientIP,
		params:     v.params,
		headers:    v.headers,
		query:      v.query,
		trace:      trace,
		fields:     ctx,
		live:       live,
		state:      &l.state,
	}
}

// guard calls fn, recovering and logging any panic.
func guard(mw *Middleware, hook string, fn func()) {
	defer func() {
		if r := recover(); r != nil {
			logPanic(mw, hook, r)
		}
	}()
	fn()
}

func logPanic(mw *Middleware, hook string, r any) {
	sdkcore.Log(sdkcore.LogError, logger, "middleware hook panicked", map[string]any{
		"middleware":           mw.Name,
		"hook":                 hook,
		"exception.message":    fmt.Sprint(r),
		"exception.stacktrace": string(debug.Stack()),
	})
}
