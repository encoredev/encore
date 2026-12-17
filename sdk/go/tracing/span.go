package tracing

import (
	"context"
	"fmt"
	"reflect"
	"sync"
	"time"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"
	"go.opentelemetry.io/otel/trace/embedded"
	"go.opentelemetry.io/otel/trace/noop"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/reqfields"
)

// A nonRecordingSpan propagates the identity the runtime assigned. The
// runtime keeps no state between start and end and discards unsampled ends.
type nonRecordingSpan struct {
	noop.Span
	sc       trace.SpanContext
	provider *Provider
}

func (s *nonRecordingSpan) SpanContext() trace.SpanContext       { return s.sc }
func (s *nonRecordingSpan) TracerProvider() trace.TracerProvider { return s.provider }

// span is a recording span: identity plus accumulated data. End crosses to
// the runtime once.
type span struct {
	embedded.Span

	provider *Provider
	scope    scope
	ctx      [ctxLen]byte
	sc       trace.SpanContext
	kind     uint8
	// parentSpanID is zero for a root.
	parentSpanID   trace.SpanID
	startUnixNanos uint64
	startMonoNanos uint64

	mu            sync.Mutex
	name          string
	attrs         []attribute.KeyValue
	attrIndex     map[attribute.Key]int
	events        []packedEvent
	links         []trace.Link
	statusCode    codes.Code
	statusMessage string
	ended         bool
}

var _ trace.Span = (*span)(nil)

func newSpan(ctx context.Context, p *Provider, sc scope, start sdkcore.SpanStart, name string, kind uint8, parentSpanID trace.SpanID, attrs []attribute.KeyValue, links []trace.Link) trace.Span {
	var tid trace.TraceID
	var sid trace.SpanID
	copy(tid[:], start.Ctx[:16])
	copy(sid[:], start.Ctx[16:24])
	// An invalid tracestate from the runtime is dropped, as the spec requires.
	ts, _ := trace.ParseTraceState(start.Tracestate)
	identity := trace.NewSpanContext(trace.SpanContextConfig{
		TraceID:    tid,
		SpanID:     sid,
		TraceFlags: trace.TraceFlags(start.Ctx[24]),
		TraceState: ts,
	})
	if !identity.IsSampled() && !p.recordUnsampled {
		return &nonRecordingSpan{sc: identity, provider: p}
	}
	// Request Context attributes cannot affect sampling. The span's own
	// attributes still take precedence over them.
	if recorded := reqfields.SpanAttributes(ctx); len(recorded) > 0 {
		attrs = append(recorded, attrs...)
	}
	s := &span{
		provider:       p,
		scope:          sc,
		ctx:            start.Ctx,
		sc:             identity,
		kind:           kind,
		parentSpanID:   parentSpanID,
		startUnixNanos: start.StartUnixNanos,
		startMonoNanos: start.StartMonoNanos,
		name:           name,
	}
	s.setAttributes(attrs)
	if len(links) > maxCount {
		links = links[:maxCount]
	}
	s.links = append([]trace.Link(nil), links...)
	return s
}

func (s *span) SpanContext() trace.SpanContext { return s.sc }

// IsRecording is false once ended, and for a span of an unsampled trace,
// which the runtime does not record.
func (s *span) IsRecording() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return !s.ended && s.sc.IsSampled()
}

func (s *span) SetAttributes(kv ...attribute.KeyValue) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended {
		return
	}
	s.setAttributes(kv)
}

// setAttributes sets each valid attribute, replacing one with the same key
// in place. New keys past maxCount are dropped.
func (s *span) setAttributes(kv []attribute.KeyValue) {
	for _, a := range kv {
		if !a.Valid() {
			continue
		}
		if i, ok := s.attrIndex[a.Key]; ok {
			s.attrs[i] = a
			continue
		}
		if len(s.attrs) >= maxCount {
			continue
		}
		if s.attrIndex == nil {
			s.attrIndex = make(map[attribute.Key]int)
		}
		s.attrIndex[a.Key] = len(s.attrs)
		s.attrs = append(s.attrs, a)
	}
}

func (s *span) AddEvent(name string, options ...trace.EventOption) {
	cfg := trace.NewEventConfig(options...)
	s.addEvent(name, cfg.Timestamp(), cfg.Attributes())
}

func (s *span) addEvent(name string, t time.Time, attrs []attribute.KeyValue) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended || len(s.events) >= maxCount {
		return
	}
	if t.IsZero() {
		t = time.Now()
	}
	s.events = append(s.events, packedEvent{name: name, timeUnixNanos: unixNanos(t), attrs: attrs})
}

func (s *span) AddLink(link trace.Link) {
	if !link.SpanContext.IsValid() {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended || len(s.links) >= maxCount {
		return
	}
	s.links = append(s.links, link)
}

// SetStatus sets the status. Ok is final; Unset never overrides; the
// description is kept for Error only.
func (s *span) SetStatus(code codes.Code, description string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended || code == codes.Unset || s.statusCode == codes.Ok {
		return
	}
	s.statusCode = code
	s.statusMessage = ""
	if code == codes.Error {
		s.statusMessage = description
	}
}

// hasErrorStatus reports whether s is an Encore span set to an error status.
func hasErrorStatus(s trace.Span) bool {
	sp, ok := s.(*span)
	if !ok {
		return false
	}
	sp.mu.Lock()
	defer sp.mu.Unlock()
	return sp.statusCode == codes.Error
}

func (s *span) SetName(name string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if !s.ended {
		s.name = name
	}
}

// RecordError adds an exception event for err; the status is left alone.
func (s *span) RecordError(err error, options ...trace.EventOption) {
	if err == nil {
		return
	}
	cfg := trace.NewEventConfig(options...)
	attrs := append([]attribute.KeyValue{
		attribute.String("exception.type", errorTypeName(err)),
		attribute.String("exception.message", err.Error()),
	}, cfg.Attributes()...)
	s.addEvent("exception", cfg.Timestamp(), attrs)
}

// errorTypeName is the exception.type of err, as the OTel Go SDK records it.
func errorTypeName(err error) string {
	t := reflect.TypeOf(err)
	if t.PkgPath() == "" && t.Name() == "" {
		return t.String()
	}
	return t.PkgPath() + "." + t.Name()
}

func (s *span) TracerProvider() trace.TracerProvider { return s.provider }

// End packs the span and hands it to the runtime. Later calls are no-ops.
func (s *span) End(options ...trace.SpanEndOption) {
	s.mu.Lock()
	if s.ended {
		s.mu.Unlock()
		return
	}
	s.ended = true
	cfg := trace.NewSpanEndConfig(options...)
	var end uint64
	if t := cfg.Timestamp(); !t.IsZero() {
		end = unixNanos(t)
	}
	h := &packedHeader{
		scope:          s.scope,
		name:           s.name,
		kind:           s.kind,
		statusCode:     statusCodeOf(s.statusCode),
		statusMessage:  s.statusMessage,
		tracestate:     s.sc.TraceState().String(),
		ctx:            s.ctx,
		parentSpanID:   s.parentSpanID,
		startUnixNanos: s.startUnixNanos,
		startMonoNanos: s.startMonoNanos,
		endUnixNanos:   end,
	}
	buf := encodeEnd(h, s.attrs, s.events, s.links)
	s.mu.Unlock()

	if err := s.provider.backend.SpanEnd(buf); err != nil {
		otel.Handle(fmt.Errorf("encore: end span %q: %w", h.name, err))
	}
}

func statusCodeOf(c codes.Code) uint8 {
	switch c {
	case codes.Ok:
		return statusOK
	case codes.Error:
		return statusError
	default:
		return statusUnset
	}
}

func unixNanos(t time.Time) uint64 {
	n := t.UnixNano()
	if n < 0 {
		return 0
	}
	return uint64(n)
}
