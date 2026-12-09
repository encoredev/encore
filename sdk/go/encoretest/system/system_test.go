package system

import (
	"reflect"
	"testing"
	"time"
)

// What a session recorded is read from the runtime's JSON of it into typed
// values, with the tree, the shape and the errors the runtime worked out.
func TestRecordedIsReadFromTheRuntimesJSON(t *testing.T) {
	const wire = `{
		"test_id": "0123456789abcdef",
		"spans": [
			{"trace_id": "t1", "span_id": "s0", "name": "TestOrder", "kind": "internal", "service": "shop",
			 "scope": "encore", "start_unix_nanos": 1000000000, "end_unix_nanos": 3000000000, "status": "unset",
			 "attributes": {"encore.test.id": "0123456789abcdef"}, "what": {"type": "test", "name": "TestOrder"}},
			{"trace_id": "t1", "span_id": "s1", "parent_span_id": "s0", "name": "POST /orders", "kind": "server",
			 "service": "encore", "scope": "encore-gateway", "start_unix_nanos": 1100000000,
			 "end_unix_nanos": 1600000000, "status": "ok",
			 "attributes": {"http.response.status_code": 200, "ratio": 0.5, "sampled": true, "tags": ["a", 2]},
			 "events": [{"name": "exception", "time_unix_nanos": 1200000000, "attributes": {"n": 1}}],
			 "what": {"type": "request", "service": "orders", "method": "POST", "path": "/orders", "route": "/orders",
			          "status": 200, "caller": "test", "cold_start_nanos": 20000000, "propagation": "propagated"}},
			{"trace_id": "t1", "span_id": "s2", "parent_span_id": "s1", "name": "INSERT orders", "kind": "client",
			 "service": "orders", "scope": "encore", "start_unix_nanos": 1200000000, "end_unix_nanos": 1300000000,
			 "status": "unset", "attributes": {},
			 "what": {"type": "query", "database": "orders", "summary": "INSERT orders", "statement": "INSERT INTO orders VALUES ($1)"}},
			{"trace_id": "t1", "span_id": "s3", "parent_span_id": "s1", "name": "publish order-placed", "kind": "producer",
			 "service": "orders", "scope": "encore", "start_unix_nanos": 1400000000, "end_unix_nanos": 1500000000,
			 "status": "unset", "attributes": {}, "what": {"type": "publish", "topic": "order-placed", "message_id": "m1"}},
			{"trace_id": "t2", "span_id": "s4", "name": "process charge", "kind": "consumer", "service": "billing",
			 "scope": "encore", "start_unix_nanos": 1700000000, "end_unix_nanos": 2000000000, "status": "error",
			 "status_message": "card declined", "attributes": {}, "links": [{"trace_id": "t1", "span_id": "s3"}],
			 "what": {"type": "delivery", "topic": "order-placed", "subscription": "charge", "message_id": "m1",
			          "attempt": 2, "handled": false}},
			{"trace_id": "t2", "span_id": "s5", "parent_span_id": "s4", "name": "connect billing", "kind": "client",
			 "service": "billing", "scope": "encore", "start_unix_nanos": 1800000000, "end_unix_nanos": 0,
			 "status": "unset", "attributes": {}, "what": {"type": "other"}}
		],
		"logs": [
			{"time_unix_nanos": 1900000000, "level": "error", "body": "card declined", "service": "billing",
			 "trace_id": "t2", "span_id": "s4", "attributes": {"order": 7}}
		],
		"rendered": "test TestOrder\n  POST orders /orders 200  500ms\n",
		"shape": "test TestOrder\n  POST orders /orders 200\n",
		"errors": ["billing: card declined"]
	}`
	r, err := parseRecorded([]byte(wire))
	if err != nil {
		t.Fatal(err)
	}
	if r.TestID != "0123456789abcdef" || len(r.Spans) != 6 || len(r.Logs) != 1 {
		t.Fatalf("recorded test %q, %d spans, %d logs", r.TestID, len(r.Spans), len(r.Logs))
	}
	if r.String() != "test TestOrder\n  POST orders /orders 200  500ms\n" || r.Shape() != "test TestOrder\n  POST orders /orders 200\n" {
		t.Errorf("the tree is %q and the shape %q", r.String(), r.Shape())
	}
	if errs := r.Errors(); !reflect.DeepEqual(errs, []string{"billing: card declined"}) {
		t.Errorf("the errors are %v", errs)
	}

	if what := r.Spans[0].What; what.Type != WhatTest || what.Name != "TestOrder" {
		t.Errorf("the test's span is of %+v", what)
	}
	requests := r.Requests()
	if len(requests) != 1 {
		t.Fatalf("%d requests, want 1", len(requests))
	}
	req := requests[0]
	if req.ParentSpanID != "s0" || req.Kind != SpanServer || req.Status != StatusOK || req.Scope != "encore-gateway" {
		t.Errorf("the request's span is %+v", req)
	}
	if !req.Start.Equal(time.Unix(1, 100000000)) || req.Duration() != 500*time.Millisecond {
		t.Errorf("the request began at %v and took %v", req.Start, req.Duration())
	}
	want := What{
		Type: WhatRequest, Service: "orders", Method: "POST", Path: "/orders", Route: "/orders",
		Status: 200, Caller: "test", ColdStart: 20 * time.Millisecond, Propagation: "propagated",
	}
	if req.What != want {
		t.Errorf("the request is %+v, want %+v", req.What, want)
	}
	// An attribute's integer stays one.
	attrs := map[string]any{"http.response.status_code": int64(200), "ratio": 0.5, "sampled": true, "tags": []any{"a", int64(2)}}
	if !reflect.DeepEqual(req.Attributes, attrs) {
		t.Errorf("the request's attributes are %#v, want %#v", req.Attributes, attrs)
	}
	if len(req.Events) != 1 || req.Events[0].Name != "exception" || req.Events[0].Attributes["n"] != int64(1) ||
		!req.Events[0].Time.Equal(time.Unix(1, 200000000)) {
		t.Errorf("the request's events are %+v", req.Events)
	}

	// Each accessor keeps what is like one of the matches given: every field
	// a match sets, the others any.
	orders, billing := What{Service: "orders"}, What{Service: "billing"}
	if got := len(r.Requests(orders)) + len(r.Requests(billing, orders)); got != 2 {
		t.Errorf("the requests to orders were found %d times, want 2", got)
	}
	if got := len(r.Requests(What{Service: "orders", Caller: "test", Status: 200})); got != 1 {
		t.Errorf("the test's request to orders was found %d times, want once", got)
	}
	if len(r.Requests(What{Service: "orders", Caller: "billing"})) != 0 || len(r.Requests(billing)) != 0 ||
		len(r.Queries(What{Database: "billing"})) != 0 || len(r.Publishes(What{Topic: "other"})) != 0 ||
		len(r.Deliveries(What{Subscription: "other"})) != 0 {
		t.Error("an accessor kept what is unlike its match")
	}
	if q := r.Queries(What{Database: "orders"}); len(q) != 1 || q[0].What.Summary != "INSERT orders" || q[0].What.Statement != "INSERT INTO orders VALUES ($1)" {
		t.Errorf("the queries on orders are %+v", q)
	}
	if p := r.Publishes(What{Topic: "order-placed"}); len(p) != 1 || p[0].What.MessageID != "m1" {
		t.Errorf("the publishes to order-placed are %+v", p)
	}
	// A match's Type is the accessor's or unset: a request's is no query's.
	if len(r.Queries(What{Type: WhatRequest})) != 0 {
		t.Error("a query matched a request's type")
	}
	deliveries := r.Deliveries(What{Topic: "order-placed", Subscription: "charge"})
	if len(deliveries) != 1 || len(r.Deliveries()) != 1 {
		t.Fatalf("%d deliveries to charge, want 1", len(deliveries))
	}
	d := deliveries[0]
	if d.What.Topic != "order-placed" || d.What.Attempt != 2 || d.What.Handled || d.Status != StatusError || d.StatusMessage != "card declined" {
		t.Errorf("the delivery is %+v", d)
	}
	if !reflect.DeepEqual(d.Links, []SpanLink{{TraceID: "t1", SpanID: "s3"}}) {
		t.Errorf("the delivery's links are %+v", d.Links)
	}

	// A span that has not ended took no time.
	if open := r.Spans[5]; !open.End.IsZero() || open.Duration() != 0 || open.What.Type != WhatOther {
		t.Errorf("the open span is %+v", open)
	}
	line := r.Logs[0]
	if line.Level != "error" || line.Body != "card declined" || line.Service != "billing" || line.SpanID != "s4" ||
		line.Attributes["order"] != int64(7) || !line.Time.Equal(time.Unix(1, 900000000)) {
		t.Errorf("the line is %+v", line)
	}

	if _, err := parseRecorded([]byte("nope")); err == nil {
		t.Error("what is no JSON was read")
	}
}

// How long to wait for the app is an option of both, and not waiting one of
// reading what it recorded.
func TestOptionsOfWaitingForTheApp(t *testing.T) {
	var settle settleOptions
	for _, opt := range []SettleOption{Within(2 * time.Second)} {
		opt.applySettle(&settle)
	}
	if settle.timeout != 2*time.Second {
		t.Errorf("Settled waits %v, want 2s", settle.timeout)
	}

	var read telemetryOptions
	for _, opt := range []TelemetryOption{Within(time.Second), WithoutSettling()} {
		opt.applyTelemetry(&read)
	}
	if read.timeout != time.Second || !read.now {
		t.Errorf("Telemetry's options are %+v", read)
	}
}
