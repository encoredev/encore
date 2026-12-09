package metrics

import (
	"context"
	"math"
	"slices"
	"testing"

	"go.opentelemetry.io/otel/metric"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// ctx is what the tests record in.
var ctx = context.Background()

type outcome struct {
	Method     string
	HTTPStatus int
	Cached     bool
	region     string
}

func installFake(t *testing.T) *fakeMeters {
	t.Helper()
	m := &fakeMeters{}
	useProvider(t, newProvider(m))
	hostIn(t, "svc")
	return m
}

// hostIn makes this process host the service svc until tb ends.
func hostIn(tb testing.TB, svc string) {
	prev := hostedService
	hostedService = func() string { return svc }
	tb.Cleanup(func() { hostedService = prev })
}

// useProvider makes Encore metrics record through p until tb ends.
func useProvider(tb testing.TB, p *Provider) {
	prev := metricsProvider
	metricsProvider = func() metric.MeterProvider { return p }
	tb.Cleanup(func() { metricsProvider = prev })
}

// A service's own metric is exported as "<service>.<name>"; a shared or
// global one as named.
func TestEncoreMetricsRecordInTheMeterEncore(t *testing.T) {
	m := installFake(t)
	orders := NewCounter[uint64]("orders", CounterConfig{Unit: "{order}", Description: "Orders."})
	revenue := NewCounter[float64]("revenue", CounterConfig{Scope: Shared})
	queued := NewUpDownCounter[int64]("queued", UpDownCounterConfig{Scope: Global})
	temp := NewGauge[float64]("temp", GaugeConfig{Unit: "Cel"})
	big := NewGauge[uint64]("big")
	latency := NewHistogramGroup[outcome]("latency", HistogramConfig{Unit: "s", Buckets: []float64{0.1, 1}})
	// Without a config, the defaults: no unit, the OpenTelemetry buckets.
	plain := NewHistogram("plain")

	if len(m.descs) != 0 {
		t.Fatal("declaring a metric registered an instrument")
	}
	orders.Increment(ctx)
	orders.Add(ctx, 2)
	orders.Add(ctx, 1<<63+1<<11)
	revenue.Add(ctx, 1.5)
	revenue.Add(ctx, -1)
	queued.Increment(ctx)
	queued.Decrement(ctx)
	queued.Add(ctx, -3)
	temp.Set(ctx, 21.5)
	big.Set(ctx, math.MaxUint64)
	ok := latency.With(outcome{Method: "GET", HTTPStatus: 200, Cached: true, region: "eu"})
	ok.Record(ctx, 0.05)
	ok.Record(ctx, 0.5)
	plain.Record(ctx, 3)

	want := []sdkcore.InstrumentDesc{
		{Kind: sdkcore.InstrumentCounter, Number: sdkcore.NumberU64, Name: "svc.orders", Unit: "{order}", Description: "Orders."},
		{Kind: sdkcore.InstrumentCounter, Number: sdkcore.NumberF64, Name: "revenue"},
		{Kind: sdkcore.InstrumentUpDownCounter, Number: sdkcore.NumberI64, Name: "queued"},
		{Kind: sdkcore.InstrumentGauge, Number: sdkcore.NumberF64, Name: "svc.temp", Unit: "Cel"},
		{Kind: sdkcore.InstrumentGauge, Number: sdkcore.NumberU64, Name: "svc.big"},
		{Kind: sdkcore.InstrumentHistogram, Number: sdkcore.NumberF64, Name: "svc.latency", Unit: "s", Boundaries: []float64{0.1, 1}},
		{Kind: sdkcore.InstrumentHistogram, Number: sdkcore.NumberF64, Name: "svc.plain"},
	}
	if len(m.descs) != len(want) {
		t.Fatalf("registered %+v", m.descs)
	}
	for i, d := range m.descs {
		w := want[i]
		if d.ScopeName != "encore.sdk" || d.Kind != w.Kind || d.Number != w.Number || d.Name != w.Name ||
			d.Unit != w.Unit || d.Description != w.Description || !slices.Equal(d.Boundaries, w.Boundaries) {
			t.Errorf("instrument %d = %+v, want %+v", i, d, w)
		}
	}

	labels := `{"cached":true,"http_status":200,"method":"GET","region":"eu"}`
	wantRecords := []record{
		{"svc.orders", 1, "", nil},
		{"svc.orders", 2, "", nil},
		{"svc.orders", 1<<63 + 1<<11, "", nil},
		{"revenue", 1.5, "", nil},
		{"queued", 1, "", nil},
		{"queued", -1, "", nil},
		{"queued", -3, "", nil},
		{"svc.temp", 21.5, "", nil},
		{"svc.big", math.MaxUint64, "", nil},
		{"svc.latency", 0.05, labels, nil},
		{"svc.latency", 0.5, labels, nil},
		{"svc.plain", 3, "", nil},
	}
	got := m.take()
	if !slices.EqualFunc(got, wantRecords, func(a, b record) bool {
		return a.inst == b.inst && a.value == b.value && a.attrs == b.attrs && a.span == nil
	}) {
		t.Errorf("recorded %+v,\nwant %+v", got, wantRecords)
	}
}

func TestGroupsShareTheirInstrument(t *testing.T) {
	m := installFake(t)
	type region struct{ Region string }
	g := NewGaugeGroup[region, int64]("pool", GaugeConfig{Scope: Shared})
	g.With(region{"eu"}).Set(ctx, 1)
	g.With(region{"us"}).Set(ctx, 2)
	if len(m.descs) != 1 {
		t.Fatalf("registered %d instruments", len(m.descs))
	}
	got := m.take()
	if len(got) != 2 || got[0].attrs != `{"region":"eu"}` || got[1].attrs != `{"region":"us"}` {
		t.Errorf("recorded %+v", got)
	}
}

// With is the same handle for the same labels, without allocating, up to
// maxCachedLabels label values per group.
func TestWithIsCached(t *testing.T) {
	m := installFake(t)
	prev := maxCachedLabels
	maxCachedLabels = 2
	t.Cleanup(func() { maxCachedLabels = prev })
	type region struct{ Region string }
	c := NewCounterGroup[region, uint64]("c")
	u := NewUpDownCounterGroup[region, int64]("u")
	g := NewGaugeGroup[region, float64]("g")
	h := NewHistogramGroup[region]("h")
	eu := region{"eu"}
	if c.With(eu) != c.With(eu) || u.With(eu) != u.With(eu) || g.With(eu) != g.With(eu) || h.With(eu) != h.With(eu) {
		t.Error("With is another handle for the same labels")
	}
	if n := testing.AllocsPerRun(100, func() { c.With(eu) }); n != 0 {
		t.Errorf("With allocates %v times", n)
	}
	for _, r := range []string{"us", "ap", "sa"} {
		c.With(region{r}).Increment(ctx)
	}
	if c.With(region{"sa"}) == c.With(region{"sa"}) {
		t.Error("cached past maxCachedLabels")
	}
	got := m.take()
	if len(got) != 3 || got[0].attrs != `{"region":"us"}` || got[2].attrs != `{"region":"sa"}` {
		t.Errorf("recorded %+v", got)
	}
}

// A named metric records under its name, with no unit or buckets of its
// own: the runtime gives it the declaration's.
func TestNamedMetricsRecordUnderTheirName(t *testing.T) {
	m := installFake(t)
	type source struct{ Source string }
	NamedCounterGroup[source, uint64]("served").With(source{"db"}).Increment(ctx)
	NamedHistogram("latency").Record(ctx, 0.5)
	want := []sdkcore.InstrumentDesc{
		{Kind: sdkcore.InstrumentCounter, Number: sdkcore.NumberU64, Name: "served"},
		{Kind: sdkcore.InstrumentHistogram, Number: sdkcore.NumberF64, Name: "latency"},
	}
	if len(m.descs) != len(want) {
		t.Fatalf("registered %+v", m.descs)
	}
	for i, d := range m.descs {
		w := want[i]
		if d.Kind != w.Kind || d.Number != w.Number || d.Name != w.Name || d.Unit != "" ||
			d.Description != "" || d.Boundaries != nil {
			t.Errorf("instrument %d = %+v, want %+v", i, d, w)
		}
	}
	got := m.take()
	if len(got) != 2 || got[0].attrs != `{"source":"db"}` || got[1].value != 0.5 {
		t.Errorf("recorded %+v", got)
	}
}

func TestLabelTypesAreChecked(t *testing.T) {
	for name, declare := range map[string]func(){
		"not a struct": func() { NewCounterGroup[string, uint64]("x") },
		"a float":      func() { NewCounterGroup[struct{ F float64 }, uint64]("x") },
		"one key twice": func() {
			NewCounterGroup[struct {
				UserID  string
				User_ID string
			}, uint64]("x")
		},
	} {
		func() {
			defer func() {
				if recover() == nil {
					t.Errorf("%s: no panic", name)
				}
			}()
			declare()
		}()
	}
}

func TestSnakeCase(t *testing.T) {
	for in, want := range map[string]string{
		"Method":     "method",
		"HTTPStatus": "http_status",
		"UserID":     "user_id",
		"ID":         "id",
		"region":     "region",
		"Tier2Plan":  "tier2_plan",
		"already_ok": "already_ok",
	} {
		if got := snakeCase(in); got != want {
			t.Errorf("snakeCase(%q) = %q, want %q", in, got, want)
		}
	}
}

// BenchmarkEncoreCounter is a group's counter, its handle kept.
func BenchmarkEncoreCounter(b *testing.B) {
	useProvider(b, newProvider(discard{}))
	type route struct {
		Route, Method string
		Status        int
	}
	c := NewCounterGroup[route, uint64]("c").With(route{"/users/:id", "GET", 200})
	b.ReportAllocs()
	for b.Loop() {
		c.Increment(ctx)
	}
}
