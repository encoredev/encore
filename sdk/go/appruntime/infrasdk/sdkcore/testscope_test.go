package sdkcore

import (
	"testing"
	"time"
)

// What the core says a system test carries: its field, the headers of a
// call made for it, and its span, which is the parent of what is done for
// the test where there is no span.
func TestWhatATestCarriesIsReadFromTheCore(t *testing.T) {
	const wire = `{
		"field": "ImFiYyI",
		"headers": [
			["x-encore-meta-ctx-encore-test", "ImFiYyI"],
			["traceparent", "00-0102030405060708090a0b0c0d0e0f10-1112131415161718-01"],
			["tracestate", "encore=rc"]
		],
		"context": "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYAQ==",
		"tracestate": "encore=rc"
	}`
	c, err := decodeTestCarried([]byte(wire))
	if err != nil {
		t.Fatal(err)
	}
	if c.Field != "ImFiYyI" || len(c.Headers) != 3 || c.Headers[1][0] != "traceparent" {
		t.Errorf("carried %+v", c)
	}
	if !c.Span.IsValid() || !c.Span.IsRemote() || !c.Span.IsSampled() {
		t.Fatalf("the test's span is %v", c.Span)
	}
	if got := c.Span.TraceID().String() + "-" + c.Span.SpanID().String(); got != "0102030405060708090a0b0c0d0e0f10-1112131415161718" {
		t.Errorf("the test's span is %s", got)
	}
	if got := c.Span.TraceState().Get("encore"); got != "rc" {
		t.Errorf("the span's mark is %q, want rc", got)
	}

	// A process that records no spans has a field to carry, and no span.
	c, err = decodeTestCarried([]byte(`{"field":"ImFiYyI","headers":[["x-encore-meta-ctx-encore-test","ImFiYyI"]]}`))
	if err != nil {
		t.Fatal(err)
	}
	if c.Field != "ImFiYyI" || c.Span.IsValid() {
		t.Errorf("carried %+v", c)
	}

	if _, err := decodeTestCarried([]byte("nope")); err == nil {
		t.Error("what is no JSON was read")
	}
}

// A wait's limit crosses in milliseconds: none for the core's own, and
// never none for one that is set.
func TestAWaitsLimitInMilliseconds(t *testing.T) {
	for timeout, want := range map[time.Duration]uint64{
		0:                       0,
		-time.Second:            0,
		time.Microsecond:        1,
		1500 * time.Millisecond: 1500,
	} {
		if got := uint64(timeoutMillis(timeout)); got != want {
			t.Errorf("timeoutMillis(%v) = %d, want %d", timeout, got, want)
		}
	}
}
