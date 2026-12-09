package system

import (
	"encoding/json/jsontext"
	"encoding/json/v2"
	"errors"
	"fmt"
	"reflect"
	"slices"
	"strconv"
	"time"
)

// Recorded holds the telemetry captured by the application for a single system
// test. See [Telemetry].
type Recorded struct {
	// TestID is the test's unique ID, propagated across its calls and
	// messages and attached to spans as the encore.test.id attribute.
	TestID string
	// Spans contains all spans from traces triggered by the test, ordered by
	// start time, including the test's own trace and any Pub/Sub delivery
	// traces.
	Spans []*Span
	// Logs contains log entries emitted in those traces and request events
	// captured by Encore, ordered by timestamp.
	Logs []Log

	rendered string
	shape    string
	errors   []string
	lost     []LostContext
}

// LostContext describes an inter-service call that failed to propagate its
// request context and therefore lost the test ID, causing the downstream
// service to operate on shared data instead of the test's isolated data.
type LostContext struct {
	// Caller is the service that made the call, when known (from its parent
	// span).
	Caller string `json:"caller"`
	// Service is the target service that was called.
	Service string `json:"service"`
	Method  string `json:"method"`
	Path    string `json:"path"`
	// Verdict describes how context was lost: "context_dropped" (in the
	// request's trace without Request Context), "detached" (started a new
	// trace), or "untraced" (no trace context).
	Verdict string `json:"verdict"`
	// OfTest reports whether the call definitely belonged to this test (part
	// of its trace), as opposed to merely occurring while the test was
	// running (which could belong to a concurrent test).
	OfTest bool `json:"of_test"`
}

// Span represents a single recorded trace span.
type Span struct {
	TraceID string
	SpanID  string
	// ParentSpanID is the parent span's ID, or empty for a root span.
	ParentSpanID string
	Name         string
	Kind         SpanKind
	// Service is the service that recorded the span (or the app name for the
	// test's own spans).
	Service string
	// Scope is the instrumentation scope that produced the span.
	Scope string
	Start time.Time
	End   time.Time
	// Status indicates whether the span succeeded or failed, with details in
	// StatusMessage.
	Status        SpanStatus
	StatusMessage string
	// Attributes holds span attributes (strings, bools, int64s, float64s, and
	// slices or maps thereof).
	Attributes map[string]any
	Events     []SpanEvent
	// Links holds references to related spans (for example, a delivery span
	// linked to the publish span of its message).
	Links []SpanLink
	// What classifies the operation this span represents.
	What What
}

// Duration returns the elapsed duration of the span, or 0 if End precedes
// Start.
func (s *Span) Duration() time.Duration {
	if s.End.Before(s.Start) {
		return 0
	}
	return s.End.Sub(s.Start)
}

// SpanKind classifies a span's role in a trace.
type SpanKind string

const (
	SpanInternal SpanKind = "internal"
	SpanServer   SpanKind = "server"
	SpanClient   SpanKind = "client"
	SpanProducer SpanKind = "producer"
	SpanConsumer SpanKind = "consumer"
)

// SpanStatus indicates the outcome of a span.
type SpanStatus string

const (
	StatusUnset SpanStatus = "unset"
	StatusOK    SpanStatus = "ok"
	StatusError SpanStatus = "error"
)

// SpanEvent represents a timestamped event recorded on a span.
type SpanEvent struct {
	Name       string
	Time       time.Time
	Attributes map[string]any
}

// SpanLink references another span in the same or another trace.
type SpanLink struct {
	TraceID string
	SpanID  string
}

// WhatType classifies the kind of operation a [Span] represents.
type WhatType string

const (
	// WhatTest is the root span representing the test itself.
	WhatTest WhatType = "test"
	// WhatRequest is a request handled by a service or received by a gateway,
	// recorded by Encore even if the service does not emit its own spans.
	WhatRequest WhatType = "request"
	// WhatQuery is a database query executed by a service or the test.
	WhatQuery WhatType = "query"
	// WhatPublish is a message published to a Pub/Sub topic.
	WhatPublish WhatType = "publish"
	// WhatDelivery is a single delivery attempt of a message to a subscription.
	WhatDelivery WhatType = "delivery"
	// WhatHop is an internal Encore proxy hop, such as forwarding a request
	// or holding it while a service starts up.
	WhatHop WhatType = "hop"
	// WhatOther is any other span, such as custom application spans, Redis
	// commands, or connection setup.
	WhatOther WhatType = "other"
)

// What classifies a [Span] and holds structured fields for matching in test
// assertions. Type determines which fields are populated; all other fields are
// zero.
type What struct {
	Type WhatType

	// Name is the test name (for [WhatTest]).
	Name string

	// Fields for [WhatRequest]:

	// Service is the target service or receiving gateway name.
	Service string
	Method  string
	Path    string
	// Route is the matched route pattern from the service's API spec, if known.
	Route string
	// Endpoint is the matched endpoint name, if known.
	Endpoint string
	// Status is the HTTP response status code, or 0 if no response was sent.
	Status int
	// Caller is the initiator of the request: the calling service name,
	// "test" for the test itself, or empty if the parent span is absent.
	Caller string
	// ColdStart is how long the request waited for the target service to start.
	ColdStart time.Duration
	// Propagation reports Encore's context-propagation verdict for an
	// inter-service call (for example, "propagated").
	Propagation string

	// Fields for [WhatQuery]:

	// Database is the database name the query ran against.
	Database string
	// Summary is a short description of the query (for example, "INSERT charges").
	Summary   string
	Statement string

	// Fields for [WhatPublish] and [WhatDelivery]:

	Topic     string
	MessageID string

	// Fields for [WhatDelivery]:

	Subscription string
	// Attempt is the 1-based delivery attempt number.
	Attempt int
	// Handled reports whether the subscription handler succeeded.
	Handled bool
}

// Log represents a log line emitted by a service or a request event captured
// by Encore.
type Log struct {
	Time time.Time
	// Level is "error", "warn", "info", "debug", "trace", or empty if unknown.
	Level   string
	Body    string
	Service string
	// TraceID and SpanID identify the span in which the log was emitted, if any.
	TraceID string
	SpanID  string
	// EventName is set for structured events rather than plain log lines.
	EventName  string
	Attributes map[string]any
}

// Requests returns all service and gateway request spans in chronological
// order. If matches are provided, only spans matching at least one [What]
// filter (see [What.Matches]) are returned.
//
//	recorded.Requests(system.What{Service: "catalog", Caller: "test"})
func (r *Recorded) Requests(matches ...What) []*Span {
	return r.of(WhatRequest, matches)
}

// Queries returns all database query spans in chronological order. If matches
// are provided, only spans matching at least one filter (for example,
// What{Database: "orders"}) are returned.
func (r *Recorded) Queries(matches ...What) []*Span {
	return r.of(WhatQuery, matches)
}

// Publishes returns all Pub/Sub publish spans in chronological order. If
// matches are provided, only spans matching at least one filter (for example,
// What{Topic: "signups"}) are returned.
func (r *Recorded) Publishes(matches ...What) []*Span {
	return r.of(WhatPublish, matches)
}

// Deliveries returns all Pub/Sub delivery-attempt spans in chronological
// order. If matches are provided, only spans matching at least one filter (for
// example, What{Topic: "signups", Subscription: "welcome"}) are returned.
func (r *Recorded) Deliveries(matches ...What) []*Span {
	return r.of(WhatDelivery, matches)
}

// of returns spans of type what in order, optionally filtered by matches.
func (r *Recorded) of(what WhatType, matches []What) []*Span {
	var spans []*Span
	for _, span := range r.Spans {
		if span.What.Type != what {
			continue
		}
		if len(matches) == 0 || slices.ContainsFunc(matches, span.What.Matches) {
			spans = append(spans, span)
		}
	}
	return spans
}

// Matches reports whether w equals every non-zero field of match (including
// Type, if set). Zero-valued fields in match act as wildcards, so Matches
// cannot filter specifically for Handled == false or Status == 0.
func (w What) Matches(match What) bool {
	have, want := reflect.ValueOf(w), reflect.ValueOf(match)
	for i := range want.NumField() {
		if f := want.Field(i); !f.IsZero() && !f.Equal(have.Field(i)) {
			return false
		}
	}
	return true
}

// Errors returns human-readable descriptions of every error observed during
// the test: 5xx responses, failed spans, failed Pub/Sub deliveries, calls that
// lost request context, and error-level log lines.
func (r *Recorded) Errors() []string {
	return slices.Clone(r.errors)
}

// LostContext returns deduplicated inter-service calls that lost their request
// context (and thus the test ID), ordered with calls definitively from this
// test first, followed by concurrent calls observed while the test ran. Check
// this if a test does not see expected changes in its isolated data.
// [Recorded.String] also lists these calls below the trace tree.
func (r *Recorded) LostContext() []LostContext {
	return slices.Clone(r.lost)
}

// String formats the recorded activity as an indented tree of requests and
// deliveries with statuses, durations, and any [Recorded.LostContext] calls.
// This is the summary automatically logged when a system test fails.
func (r *Recorded) String() string {
	return r.rendered
}

// Shape returns a normalized version of [Recorded.String] with run-specific
// values (IDs, timestamps, durations, cold starts) stripped out, suitable for
// snapshot testing. Overlapping sibling spans are sorted by name so concurrent
// calls produce a deterministic shape.
func (r *Recorded) Shape() string {
	return r.shape
}

// Wire types for the JSON telemetry payload produced by the runtime core
// (crates/encore_sdk_core/src/system_test/telemetry.rs).

type wireRecorded struct {
	TestID   string        `json:"test_id"`
	Spans    []wireSpan    `json:"spans"`
	Logs     []wireLog     `json:"logs"`
	Rendered string        `json:"rendered"`
	Shape    string        `json:"shape"`
	Errors   []string      `json:"errors"`
	Lost     []LostContext `json:"lost_context"`
}

type wireSpan struct {
	TraceID        string         `json:"trace_id"`
	SpanID         string         `json:"span_id"`
	ParentSpanID   string         `json:"parent_span_id"`
	Name           string         `json:"name"`
	Kind           SpanKind       `json:"kind"`
	Service        string         `json:"service"`
	Scope          string         `json:"scope"`
	StartUnixNanos uint64         `json:"start_unix_nanos"`
	EndUnixNanos   uint64         `json:"end_unix_nanos"`
	Status         SpanStatus     `json:"status"`
	StatusMessage  string         `json:"status_message"`
	Attributes     map[string]any `json:"attributes"`
	Events         []wireEvent    `json:"events"`
	Links          []wireLink     `json:"links"`
	What           wireWhat       `json:"what"`
}

type wireEvent struct {
	Name          string         `json:"name"`
	TimeUnixNanos uint64         `json:"time_unix_nanos"`
	Attributes    map[string]any `json:"attributes"`
}

type wireLink struct {
	TraceID string `json:"trace_id"`
	SpanID  string `json:"span_id"`
}

type wireWhat struct {
	Type           WhatType `json:"type"`
	Name           string   `json:"name"`
	Service        string   `json:"service"`
	Method         string   `json:"method"`
	Path           string   `json:"path"`
	Route          string   `json:"route"`
	Endpoint       string   `json:"endpoint"`
	Status         int      `json:"status"`
	Caller         string   `json:"caller"`
	ColdStartNanos uint64   `json:"cold_start_nanos"`
	Propagation    string   `json:"propagation"`
	Database       string   `json:"database"`
	Summary        string   `json:"summary"`
	Statement      string   `json:"statement"`
	Topic          string   `json:"topic"`
	MessageID      string   `json:"message_id"`
	Subscription   string   `json:"subscription"`
	Attempt        int      `json:"attempt"`
	Handled        bool     `json:"handled"`
}

type wireLog struct {
	TimeUnixNanos uint64         `json:"time_unix_nanos"`
	Level         string         `json:"level"`
	Body          string         `json:"body"`
	Service       string         `json:"service"`
	TraceID       string         `json:"trace_id"`
	SpanID        string         `json:"span_id"`
	EventName     string         `json:"event_name"`
	Attributes    map[string]any `json:"attributes"`
}

// parseRecorded decodes the JSON telemetry payload from the runtime.
func parseRecorded(data []byte) (*Recorded, error) {
	var wire wireRecorded
	if err := json.Unmarshal(data, &wire, intAttributes); err != nil {
		return nil, fmt.Errorf("failed to parse test telemetry from runtime: %w", err)
	}
	r := &Recorded{
		TestID:   wire.TestID,
		Spans:    make([]*Span, len(wire.Spans)),
		Logs:     make([]Log, len(wire.Logs)),
		rendered: wire.Rendered,
		shape:    wire.Shape,
		errors:   wire.Errors,
		lost:     wire.Lost,
	}
	for i, s := range wire.Spans {
		span := &Span{
			TraceID:       s.TraceID,
			SpanID:        s.SpanID,
			ParentSpanID:  s.ParentSpanID,
			Name:          s.Name,
			Kind:          s.Kind,
			Service:       s.Service,
			Scope:         s.Scope,
			Start:         unixNanos(s.StartUnixNanos),
			End:           unixNanos(s.EndUnixNanos),
			Status:        s.Status,
			StatusMessage: s.StatusMessage,
			Attributes:    s.Attributes,
			What: What{
				Type:         s.What.Type,
				Name:         s.What.Name,
				Service:      s.What.Service,
				Method:       s.What.Method,
				Path:         s.What.Path,
				Route:        s.What.Route,
				Endpoint:     s.What.Endpoint,
				Status:       s.What.Status,
				Caller:       s.What.Caller,
				ColdStart:    time.Duration(s.What.ColdStartNanos),
				Propagation:  s.What.Propagation,
				Database:     s.What.Database,
				Summary:      s.What.Summary,
				Statement:    s.What.Statement,
				Topic:        s.What.Topic,
				MessageID:    s.What.MessageID,
				Subscription: s.What.Subscription,
				Attempt:      s.What.Attempt,
				Handled:      s.What.Handled,
			},
		}
		for _, e := range s.Events {
			span.Events = append(span.Events, SpanEvent{
				Name:       e.Name,
				Time:       unixNanos(e.TimeUnixNanos),
				Attributes: e.Attributes,
			})
		}
		for _, l := range s.Links {
			span.Links = append(span.Links, SpanLink(l))
		}
		r.Spans[i] = span
	}
	for i, l := range wire.Logs {
		r.Logs[i] = Log{
			Time:       unixNanos(l.TimeUnixNanos),
			Level:      l.Level,
			Body:       l.Body,
			Service:    l.Service,
			TraceID:    l.TraceID,
			SpanID:     l.SpanID,
			EventName:  l.EventName,
			Attributes: l.Attributes,
		}
	}
	return r, nil
}

// unixNanos converts nanoseconds since the Unix epoch to time.Time, returning
// the zero time for 0 (unrecorded).
func unixNanos(nanos uint64) time.Time {
	if nanos == 0 {
		return time.Time{}
	}
	return time.Unix(0, int64(nanos))
}

// intAttributes decodes JSON integer attributes as int64 and non-integers as
// float64.
var intAttributes = json.WithUnmarshalers(json.UnmarshalFromFunc(func(dec *jsontext.Decoder, v *any) error {
	if dec.PeekKind() != '0' {
		return errors.ErrUnsupported
	}
	num, err := dec.ReadValue()
	if err != nil {
		return err
	}
	if n, err := strconv.ParseInt(string(num), 10, 64); err == nil {
		*v = n
	} else {
		*v, _ = strconv.ParseFloat(string(num), 64)
	}
	return nil
}))
