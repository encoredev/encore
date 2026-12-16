package metrics

import (
	"context"
	"errors"
	"fmt"
	"math"
	"slices"
	"sync"
	"testing"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/metric"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// fakeMeters records what the provider hands the runtime.
type fakeMeters struct {
	mu        sync.Mutex
	descs     []sdkcore.InstrumentDesc
	records   []record
	collector func(sdkcore.Observer)
	fail      bool
	disabled  bool
}

type record struct {
	inst  string
	value float64
	attrs string
	span  []byte
}

type fakeInstrument struct {
	m    *fakeMeters
	id   uint32
	name string
}

func (m *fakeMeters) Enabled() bool { return !m.disabled }

func (m *fakeMeters) Instrument(d sdkcore.InstrumentDesc) (sdkcore.Instrument, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.fail {
		return nil, errors.New("refused")
	}
	m.descs = append(m.descs, d)
	return &fakeInstrument{m: m, id: uint32(len(m.descs) - 1), name: d.Name}, nil
}

func (m *fakeMeters) SetCollector(collect func(sdkcore.Observer)) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.collector = collect
	return nil
}

func (m *fakeMeters) add(r record) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.records = append(m.records, r)
}

func (m *fakeMeters) take() []record {
	m.mu.Lock()
	defer m.mu.Unlock()
	r := m.records
	m.records = nil
	return r
}

// collect runs the provider's collector, returning its observations.
func (m *fakeMeters) collect(t *testing.T) []record {
	t.Helper()
	m.mu.Lock()
	collect := m.collector
	m.mu.Unlock()
	if collect == nil {
		t.Fatal("no collector set")
	}
	obs := &fakeObserver{m: m}
	collect(obs)
	return obs.got
}

func (i *fakeInstrument) ID() uint32 { return i.id }

func (i *fakeInstrument) RecordI64(v int64, attrs, span []byte) {
	i.m.add(record{i.name, float64(v), string(attrs), slices.Clone(span)})
}

func (i *fakeInstrument) RecordU64(v uint64, attrs, span []byte) {
	i.m.add(record{i.name, float64(v), string(attrs), slices.Clone(span)})
}

func (i *fakeInstrument) RecordF64(v float64, attrs, span []byte) {
	i.m.add(record{i.name, v, string(attrs), slices.Clone(span)})
}

type fakeObserver struct {
	m   *fakeMeters
	got []record
}

func (o *fakeObserver) name(id uint32) string {
	o.m.mu.Lock()
	defer o.m.mu.Unlock()
	return o.m.descs[id].Name
}

func (o *fakeObserver) ObserveI64(id uint32, v int64, attrs []byte) {
	o.got = append(o.got, record{o.name(id), float64(v), string(attrs), nil})
}

func (o *fakeObserver) ObserveF64(id uint32, v float64, attrs []byte) {
	o.got = append(o.got, record{o.name(id), v, string(attrs), nil})
}

func TestInstrumentsRegisterInTheirScope(t *testing.T) {
	m := &fakeMeters{}
	p := newProvider(m)
	meter := p.Meter("lib", metric.WithInstrumentationVersion("1.2"),
		metric.WithSchemaURL("https://x"), metric.WithInstrumentationAttributes(attribute.String("k", "v")))
	if p.Meter("lib", metric.WithInstrumentationVersion("1.2"),
		metric.WithSchemaURL("https://x"), metric.WithInstrumentationAttributes(attribute.String("k", "v"))) != meter {
		t.Error("equal scopes have different meters")
	}
	if p.Meter("lib") == meter {
		t.Error("different scopes share a meter")
	}
	if _, err := meter.Float64Histogram("h", metric.WithUnit("s"), metric.WithDescription("d"),
		metric.WithExplicitBucketBoundaries(0.1, 1)); err != nil {
		t.Fatal(err)
	}
	_, _ = meter.Int64Counter("c")
	_, _ = meter.Int64UpDownCounter("u")
	_, _ = meter.Float64Gauge("g")
	_, _ = meter.Int64ObservableGauge("og")

	want := []sdkcore.InstrumentDesc{
		{Kind: sdkcore.InstrumentHistogram, Number: sdkcore.NumberF64, Name: "h", Unit: "s", Description: "d", Boundaries: []float64{0.1, 1}},
		{Kind: sdkcore.InstrumentCounter, Number: sdkcore.NumberI64, Name: "c"},
		{Kind: sdkcore.InstrumentUpDownCounter, Number: sdkcore.NumberI64, Name: "u"},
		{Kind: sdkcore.InstrumentGauge, Number: sdkcore.NumberF64, Name: "g"},
		{Kind: sdkcore.InstrumentObservableGauge, Number: sdkcore.NumberI64, Name: "og"},
	}
	if len(m.descs) != len(want) {
		t.Fatalf("registered %d instruments, want %d", len(m.descs), len(want))
	}
	for i, d := range m.descs {
		if d.ScopeName != "lib" || d.ScopeVersion != "1.2" || d.ScopeSchemaURL != "https://x" || string(d.ScopeAttrs) != `{"k":"v"}` {
			t.Errorf("instrument %d scope %+v", i, d)
		}
		w := want[i]
		if d.Kind != w.Kind || d.Number != w.Number || d.Name != w.Name || d.Unit != w.Unit ||
			d.Description != w.Description || !slices.Equal(d.Boundaries, w.Boundaries) {
			t.Errorf("instrument %d = %+v, want %+v", i, d, w)
		}
	}
}

// A synchronous instrument created again is the one created before, with no
// registration of its own.
func TestSyncInstrumentsAreCached(t *testing.T) {
	m := &fakeMeters{}
	meter := newProvider(m).Meter("test")
	c, _ := meter.Int64Counter("c", metric.WithUnit("1"))
	if again, _ := meter.Int64Counter("C", metric.WithUnit("1")); again != c {
		t.Error("an identical counter is another instrument")
	}
	h, _ := meter.Float64Histogram("h", metric.WithExplicitBucketBoundaries(1, 2))
	if again, _ := meter.Float64Histogram("h", metric.WithExplicitBucketBoundaries(1, 2)); again != h {
		t.Error("an identical histogram is another instrument")
	}
	if len(m.descs) != 2 {
		t.Fatalf("registered %d instruments, want 2", len(m.descs))
	}
	_, _ = meter.Int64Counter("c", metric.WithUnit("2"))
	_, _ = meter.Int64Counter("c", metric.WithUnit("1"), metric.WithDescription("d"))
	_, _ = meter.Float64Counter("c", metric.WithUnit("1"))
	_, _ = meter.Int64UpDownCounter("c", metric.WithUnit("1"))
	_, _ = meter.Float64Histogram("h")
	_, _ = meter.Float64Histogram("h", metric.WithExplicitBucketBoundaries(1, 3))
	if len(m.descs) != 8 {
		t.Errorf("registered %d instruments, want 8", len(m.descs))
	}
}

func TestMeasurementsCarryAttributesAndSampledSpans(t *testing.T) {
	m := &fakeMeters{}
	meter := newProvider(m).Meter("test")
	c, _ := meter.Int64Counter("c")
	h, _ := meter.Float64Histogram("h")

	tid, _ := trace.TraceIDFromHex("0102030405060708090a0b0c0d0e0f10")
	sid, _ := trace.SpanIDFromHex("1112131415161718")
	sampled := trace.ContextWithSpanContext(context.Background(), trace.NewSpanContext(trace.SpanContextConfig{
		TraceID: tid, SpanID: sid, TraceFlags: trace.FlagsSampled,
	}))
	unsampled := trace.ContextWithSpanContext(context.Background(), trace.NewSpanContext(trace.SpanContextConfig{
		TraceID: tid, SpanID: sid,
	}))

	c.Add(sampled, 2, metric.WithAttributes(attribute.String("route", "/a"), attribute.Int("code", 200)))
	c.Add(unsampled, 1, metric.WithAttributeSet(attribute.NewSet(attribute.Bool("ok", true))))
	h.Record(context.Background(), 0.5)

	got := m.take()
	if len(got) != 3 {
		t.Fatalf("got %d records", len(got))
	}
	if got[0].value != 2 || got[0].attrs != `{"code":200,"route":"/a"}` {
		t.Errorf("record 0 = %+v", got[0])
	}
	wantSpan := append(append(tid[:], sid[:]...), byte(trace.FlagsSampled))
	if !slices.Equal(got[0].span, wantSpan) {
		t.Errorf("span %x, want %x", got[0].span, wantSpan)
	}
	if got[1].attrs != `{"ok":true}` || got[1].span != nil {
		t.Errorf("record 1 = %+v", got[1])
	}
	if got[2].inst != "h" || got[2].value != 0.5 || got[2].attrs != "" || got[2].span != nil {
		t.Errorf("record 2 = %+v", got[2])
	}
}

func TestSynchronousInstrumentsWithoutDestination(t *testing.T) {
	backend := &fakeMeters{disabled: true}
	p := newProvider(backend)
	meter := p.Meter("test")
	c, err := meter.Int64Counter("calls")
	if err != nil {
		t.Fatal(err)
	}
	h, err := meter.Float64Histogram("latency")
	if err != nil {
		t.Fatal(err)
	}
	if c.Enabled(ctx) || h.Enabled(ctx) {
		t.Fatal("instrument enabled without a destination")
	}
	c.Add(ctx, 1)
	h.Record(ctx, 0.1)
	useProvider(t, p)
	NewCounter[uint64]("orders", CounterConfig{Scope: Global}).Increment(ctx)
	if got := backend.take(); len(got) != 0 {
		t.Errorf("recorded without a destination: %v", got)
	}
	if again, err := meter.Int64Counter("calls"); err != nil || again != c || len(backend.descs) != 3 {
		t.Errorf("disabled instrument not cached: %v, registered %d times", err, len(backend.descs))
	}
}

func TestAFailedRegistrationRecordsNothing(t *testing.T) {
	var handled []error
	otel.SetErrorHandler(otel.ErrorHandlerFunc(func(err error) { handled = append(handled, err) }))
	t.Cleanup(func() { otel.SetErrorHandler(otel.ErrorHandlerFunc(func(error) {})) })

	m := &fakeMeters{fail: true, disabled: true}
	c, err := newProvider(m).Meter("test").Int64Counter("c")
	if err == nil || len(handled) != 1 {
		t.Fatalf("err %v, handled %v", err, handled)
	}
	if c.Enabled(context.Background()) {
		t.Error("a failed instrument is enabled")
	}
	c.Add(context.Background(), 1)
	if len(m.take()) != 0 {
		t.Error("a failed instrument recorded")
	}
}

func TestCallbacksObserveOncePerCollection(t *testing.T) {
	m := &fakeMeters{}
	meter := newProvider(m).Meter("test")
	_, _ = meter.Int64ObservableCounter("own", metric.WithInt64Callback(func(_ context.Context, o metric.Int64Observer) error {
		o.Observe(3, metric.WithAttributes(attribute.String("a", "x")))
		return nil
	}))
	g, _ := meter.Float64ObservableGauge("g")
	u, _ := meter.Int64ObservableUpDownCounter("u")
	other, _ := meter.Int64ObservableGauge("other")
	reg, err := meter.RegisterCallback(func(_ context.Context, o metric.Observer) error {
		o.ObserveFloat64(g, 0.25)
		o.ObserveInt64(u, -1)
		o.ObserveInt64(other, 9) // not registered: dropped
		return nil
	}, g, u)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = meter.Int64ObservableGauge("fails", metric.WithInt64Callback(func(context.Context, metric.Int64Observer) error {
		return errors.New("boom")
	}))
	_, _ = meter.Int64ObservableGauge("panics", metric.WithInt64Callback(func(context.Context, metric.Int64Observer) error {
		panic("boom")
	}))
	var handled []error
	otel.SetErrorHandler(otel.ErrorHandlerFunc(func(err error) { handled = append(handled, err) }))
	t.Cleanup(func() { otel.SetErrorHandler(otel.ErrorHandlerFunc(func(error) {})) })

	got := m.collect(t)
	want := []record{
		{"own", 3, `{"a":"x"}`, nil},
		{"g", 0.25, "", nil},
		{"u", -1, "", nil},
	}
	if !slices.EqualFunc(got, want, func(a, b record) bool {
		return a.inst == b.inst && a.value == b.value && a.attrs == b.attrs
	}) {
		t.Errorf("observed %+v, want %+v", got, want)
	}
	if len(handled) != 2 {
		t.Errorf("handled %v", handled)
	}

	if err := reg.Unregister(); err != nil {
		t.Fatal(err)
	}
	if got := m.collect(t); len(got) != 1 || got[0].inst != "own" {
		t.Errorf("after unregistering: %+v", got)
	}
}

func TestObservationsAfterTheCollectionAreDropped(t *testing.T) {
	m := &fakeMeters{}
	meter := newProvider(m).Meter("test")
	var late metric.Int64Observer
	_, _ = meter.Int64ObservableGauge("g", metric.WithInt64Callback(func(_ context.Context, o metric.Int64Observer) error {
		late = o
		return nil
	}))
	m.collect(t)
	late.Observe(1) // must not reach a finished collection
}

func TestAttributeEncoding(t *testing.T) {
	for _, tc := range []struct {
		attrs []attribute.KeyValue
		want  string
	}{
		{nil, ""},
		{[]attribute.KeyValue{attribute.Float64("f", 1)}, `{"f":1.0}`},
		{[]attribute.KeyValue{attribute.Float64("f", 0.5)}, `{"f":0.5}`},
		{[]attribute.KeyValue{attribute.Float64("f", 1e21)}, `{"f":1e+21}`},
		{[]attribute.KeyValue{attribute.Float64("f", math.NaN())}, `{}`},
		{[]attribute.KeyValue{attribute.Float64("f", math.Inf(1)), attribute.Int("i", -3)}, `{"i":-3}`},
		{[]attribute.KeyValue{attribute.String("s", "a\"b\\c\n\x01é\xff")}, `{"s":"a\"b\\c\n\u0001é` + "�" + `"}`},
		{[]attribute.KeyValue{attribute.String("b", "2"), attribute.String("a", "1"), attribute.String("b", "3")}, `{"a":"1","b":"3"}`},
		{[]attribute.KeyValue{
			attribute.BoolSlice("bs", []bool{true, false}),
			attribute.Int64Slice("is", []int64{1, 2}),
			attribute.Float64Slice("fs", []float64{1, 2.5}),
			attribute.StringSlice("ss", []string{"x"}),
		}, `{"bs":[true,false],"fs":[1.0,2.5],"is":[1,2],"ss":["x"]}`},
	} {
		set := attribute.NewSet(tc.attrs...)
		if got := string(appendAttrs(nil, &set)); got != tc.want {
			t.Errorf("%v: got %s, want %s", tc.attrs, got, tc.want)
		}
	}
}

func TestEncodingsAreCachedBySet(t *testing.T) {
	// More sets than the cache has slots: each still encodes as itself.
	for round := range 2 {
		for i := range 3000 {
			set := attribute.NewSet(attribute.Int("i", i), attribute.Bool("odd", i%2 == 1))
			want := fmt.Sprintf(`{"i":%d,"odd":%t}`, i, i%2 == 1)
			if got := string(encodeAttrs(&set)); got != want {
				t.Fatalf("round %d: got %s, want %s", round, got, want)
			}
		}
	}
	nan := attribute.NewSet(attribute.Float64("f", math.NaN()), attribute.Int("i", 1))
	for range 2 {
		if got := string(encodeAttrs(&nan)); got != `{"i":1}` {
			t.Fatalf("got %s", got)
		}
	}
	if got := encodeAttrs(attribute.EmptySet()); got != nil {
		t.Fatalf("empty set encoded as %q", got)
	}
}

// BenchmarkCounterAdd is one measurement with three attributes, as in an
// HTTP server's request counter.
func BenchmarkCounterAdd(b *testing.B) {
	c, _ := newProvider(discard{}).Meter("bench").Int64Counter("c")
	attrs := metric.WithAttributeSet(attribute.NewSet(
		attribute.String("http.route", "/users/:id"),
		attribute.String("http.request.method", "GET"),
		attribute.Int("http.response.status_code", 200),
	))
	ctx := context.Background()
	b.ReportAllocs()
	for b.Loop() {
		c.Add(ctx, 1, attrs)
	}
}

type discard struct{}

func (discard) Enabled() bool                                                 { return true }
func (discard) Instrument(sdkcore.InstrumentDesc) (sdkcore.Instrument, error) { return discard{}, nil }
func (discard) SetCollector(func(sdkcore.Observer)) error                     { return nil }
func (discard) ID() uint32                                                    { return 0 }
func (discard) RecordI64(int64, []byte, []byte)                               {}
func (discard) RecordU64(uint64, []byte, []byte)                              {}
func (discard) RecordF64(float64, []byte, []byte)                             {}
