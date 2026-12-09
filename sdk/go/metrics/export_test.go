package metrics_test

// An app's metrics reach its metrics destination: Encore metrics under the
// meter encore, a service's own named "<service>.<name>", the OTel API's
// under their own, observable ones included.
// The test re-runs its binary as the app, exporting over OTLP/HTTP to a
// receiver here, and stops it with SIGTERM, which exports what it recorded.

import (
	"bufio"
	"bytes"
	"context"
	"fmt"
	"io"
	"math"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/metric"
	"go.opentelemetry.io/otel/trace"
	"google.golang.org/protobuf/encoding/protowire"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/internal/teststop"
	"sdk.encore.dev/v2/metrics"
)

// appEnv is set in the app process.
const appEnv = "ENCORE_METRICS_TEST_APP"

type outcome struct {
	Method string
	Status int
}

var (
	orders   = metrics.NewCounter[uint64]("orders_placed", metrics.CounterConfig{Unit: "{order}"})
	inFlight = metrics.NewUpDownCounter[int64]("requests_in_flight", metrics.UpDownCounterConfig{Scope: metrics.Shared})
	jobs     = metrics.NewGauge[int64]("jobs_queued", metrics.GaugeConfig{Scope: metrics.Global})
	latency  = metrics.NewHistogramGroup[outcome]("request_latency", metrics.HistogramConfig{
		Unit:    "s",
		Buckets: []float64{0.1, 1},
	})
)

// TestApp is the app: it records, then serves until it is stopped.
func TestApp(t *testing.T) {
	if os.Getenv(appEnv) == "" {
		return
	}
	// Created before Encore's meter provider is the global: the global
	// provider delegates once it is.
	meter := otel.Meter("app")
	calls, _ := meter.Int64Counter("calls")
	_, _ = meter.Float64ObservableGauge("load", metric.WithFloat64Callback(func(_ context.Context, o metric.Float64Observer) error {
		o.Observe(0.75, metric.WithAttributes(attribute.String("cpu", "0")))
		return nil
	}))
	otel.SetMeterProvider(metrics.MeterProvider())

	ctx := context.Background()
	orders.Increment(ctx)
	orders.Add(sampled(), 2)
	inFlight.Increment(ctx)
	inFlight.Increment(ctx)
	inFlight.Decrement(ctx)
	jobs.Set(ctx, 7)
	ok := latency.With(outcome{Method: "GET", Status: 200})
	ok.Record(ctx, 0.05)
	ok.Record(sampled(), 0.5)
	calls.Add(context.Background(), 4, metric.WithAttributes(attribute.String("route", "/users")))

	// Before it says it is ready: the stop signal begins Encore's shutdown,
	// which exports what was recorded and exits.
	sdkcore.WatchShutdownSignals()
	fmt.Println("\nready")
	select {}
}

// The span the app records in, sampled.
const (
	sampledTraceID = "0102030405060708090a0b0c0d0e0f10"
	sampledSpanID  = "1112131415161718"
)

func sampled() context.Context {
	tid, _ := trace.TraceIDFromHex(sampledTraceID)
	sid, _ := trace.SpanIDFromHex(sampledSpanID)
	return trace.ContextWithSpanContext(context.Background(), trace.NewSpanContext(trace.SpanContextConfig{
		TraceID: tid, SpanID: sid, TraceFlags: trace.FlagsSampled,
	}))
}

func runtimeConfig(t testing.TB, endpoint string) string {
	t.Helper()
	return testruntime.Encode(testruntime.Object{
		"environment": testruntime.Object{"app_id": "app", "env_name": "test", "cloud": "local"},
		"deployment": testruntime.Object{
			"hosted_services": []testruntime.Object{{"name": "svc"}},
			"observability": testruntime.Object{
				"metrics": []testruntime.Object{{
					"rid":      "metrics",
					"provider": testruntime.Object{"otlp_http": testruntime.Object{"endpoint": endpoint}},
				}},
			},
			"graceful_shutdown": testruntime.Object{"total": "5s"},
		},
	})
}

func TestMetricsReachTheMetricsDestinations(t *testing.T) {
	if os.Getenv(appEnv) != "" {
		return
	}
	var mu sync.Mutex
	var bodies [][]byte
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		if r.URL.Path == "/v1/metrics" {
			mu.Lock()
			bodies = append(bodies, body)
			mu.Unlock()
		}
	}))
	defer srv.Close()

	cmd := teststop.Command(os.Args[0], "-test.run=^TestApp$", "-test.v")
	cmd.Env = append(os.Environ(), appEnv+"=1", "ENCORE_RUNTIME_CONFIG="+runtimeConfig(t, srv.URL))
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	t.Cleanup(func() {
		if t.Failed() {
			t.Logf("app stderr:\n%s", stderr.String())
		}
	})
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	lines := bufio.NewScanner(stdout)
	for {
		if !lines.Scan() {
			t.Fatalf("app exited before it was ready: %v", cmd.Wait())
		}
		if strings.TrimSpace(lines.Text()) == "ready" {
			break
		}
	}
	go func() {
		for lines.Scan() {
		}
	}()
	if err := teststop.Signal(cmd.Process); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("app exited with %v", err)
		}
	case <-time.After(20 * time.Second):
		_ = cmd.Process.Kill()
		t.Fatal("app did not exit after the stop signal")
	}

	mu.Lock()
	defer mu.Unlock()
	if len(bodies) == 0 {
		t.Fatal("nothing exported")
	}
	got := map[string]point{}
	for _, b := range bodies {
		for _, p := range decodeRequest(t, b) {
			got[p.scope+"/"+p.metric+p.attrs] = p
		}
	}
	for key, want := range map[string]point{
		"encore.sdk/svc.orders_placed":                          {value: 3, unit: "{order}", exemplar: sampledTraceID + "/" + sampledSpanID},
		"encore.sdk/requests_in_flight":                         {value: 1},
		"encore.sdk/jobs_queued":                                {value: 7},
		"encore.sdk/svc.request_latency{method=GET,status=200}": {count: 2, bounds: "[0.1 1]", unit: "s", exemplar: sampledTraceID + "/" + sampledSpanID},
		"app/calls{route=/users}":                               {value: 4},
		"app/load{cpu=0}":                                       {value: 0.75},
	} {
		p, ok := got[key]
		if !ok {
			t.Errorf("%s not exported; got %v", key, keys(got))
			continue
		}
		if p.value != want.value || p.count != want.count || p.bounds != want.bounds || p.unit != want.unit ||
			p.exemplar != want.exemplar {
			t.Errorf("%s = %+v, want %+v", key, p, want)
		}
	}
}

// logChildEnv is set in the process of TestRecordingMayLog.
const logChildEnv = "ENCORE_METRICS_TEST_LOG_CHILD"

// TestRecordingMayLog records a measurement the runtime warns about: the
// record call returns, and the core prints the warning.
func TestRecordingMayLog(t *testing.T) {
	if os.Getenv(appEnv) != "" {
		return
	}
	if os.Getenv(logChildEnv) != "" {
		inst, err := sdkcore.CoreMeters{}.Instrument(sdkcore.InstrumentDesc{
			ScopeName: "test", Kind: sdkcore.InstrumentCounter, Number: sdkcore.NumberI64, Name: "c",
		})
		if err != nil {
			t.Fatal(err)
		}
		inst.RecordI64(1, []byte("not json"), nil)
		fmt.Println("recorded")
		return
	}
	srv := httptest.NewServer(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}))
	defer srv.Close()
	cmd := exec.Command(os.Args[0], "-test.run=^TestRecordingMayLog$", "-test.v")
	cmd.Env = append(os.Environ(), logChildEnv+"=1", "ENCORE_RUNTIME_CONFIG="+runtimeConfig(t, srv.URL))
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("child failed: %v\n%s", err, out)
	}
	if !strings.Contains(string(out), "metrics: instrument") || !strings.Contains(string(out), "recorded") {
		t.Fatalf("child output:\n%s", out)
	}
}

// collectorChildEnv is set in the process of TestASecondCollectorFails.
const collectorChildEnv = "ENCORE_METRICS_TEST_COLLECTOR_CHILD"

// TestASecondCollectorFails sets the runtime's collector twice: the second
// fails, and the runtime keeps nothing of it.
func TestASecondCollectorFails(t *testing.T) {
	if os.Getenv(appEnv) != "" {
		return
	}
	if os.Getenv(collectorChildEnv) != "" {
		if err := (sdkcore.CoreMeters{}).SetCollector(func(sdkcore.Observer) {}); err != nil {
			t.Fatal(err)
		}
		released := make(chan struct{})
		if err := setReleasedCollector(released); err == nil {
			t.Fatal("a second collector was set")
		}
		// Cleanups run on a goroutine of their own, which a loaded machine
		// may be slow to schedule.
		for range 1000 {
			runtime.GC()
			select {
			case <-released:
				fmt.Println("released")
				return
			case <-time.After(10 * time.Millisecond):
			}
		}
		t.Fatal("the second collector was kept")
	}
	srv := httptest.NewServer(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}))
	defer srv.Close()
	cmd := exec.Command(os.Args[0], "-test.run=^TestASecondCollectorFails$", "-test.v")
	cmd.Env = append(os.Environ(), collectorChildEnv+"=1", "ENCORE_RUNTIME_CONFIG="+runtimeConfig(t, srv.URL))
	out, err := cmd.CombinedOutput()
	if err != nil || !strings.Contains(string(out), "released") {
		t.Fatalf("child: %v\n%s", err, out)
	}
}

// setReleasedCollector sets a collector, closing released once it is
// garbage.
func setReleasedCollector(released chan struct{}) error {
	// The state is 16 bytes so that it has a block of its own: a smaller
	// one shares a tiny block, which is garbage only once all of it is.
	state := new([2]int)
	runtime.AddCleanup(state, func(c chan struct{}) { close(c) }, released)
	return sdkcore.CoreMeters{}.SetCollector(func(sdkcore.Observer) { state[0]++ })
}

// BenchmarkCoreCounter is one measurement through the runtime, exporting
// to a receiver that discards: a counter with three attributes, outside a
// span and in a sampled one.
func BenchmarkCoreCounter(b *testing.B) {
	srv := httptest.NewServer(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}))
	defer srv.Close()
	b.Setenv("ENCORE_RUNTIME_CONFIG", runtimeConfig(b, srv.URL))
	c, err := metrics.MeterProvider().Meter("bench").Int64Counter("c")
	if err != nil {
		b.Fatal(err)
	}
	attrs := metric.WithAttributeSet(attribute.NewSet(
		attribute.String("http.route", "/users/:id"),
		attribute.String("http.request.method", "GET"),
		attribute.Int("http.response.status_code", 200),
	))
	tid, _ := trace.TraceIDFromHex("0102030405060708090a0b0c0d0e0f10")
	sid, _ := trace.SpanIDFromHex("1112131415161718")
	sampled := trace.ContextWithSpanContext(context.Background(), trace.NewSpanContext(trace.SpanContextConfig{
		TraceID: tid, SpanID: sid, TraceFlags: trace.FlagsSampled,
	}))
	for name, ctx := range map[string]context.Context{"no span": context.Background(), "sampled span": sampled} {
		b.Run(name, func(b *testing.B) {
			b.ReportAllocs()
			for b.Loop() {
				c.Add(ctx, 1, attrs)
			}
		})
	}
}

func keys(m map[string]point) []string {
	var ks []string
	for k := range m {
		ks = append(ks, k)
	}
	return ks
}

// point is an exported data point, as much of it as the test reads.
type point struct {
	scope, metric, unit string
	// attrs is "{k=v,...}" in the order exported; empty for none.
	attrs  string
	value  float64
	count  uint64
	bounds string
	// exemplar is the first exemplar's "<trace id>/<span id>"; empty for
	// none.
	exemplar string
}

// decodeRequest reads an ExportMetricsServiceRequest's points.
func decodeRequest(t *testing.T, b []byte) []point {
	t.Helper()
	var points []point
	for _, rm := range messages(t, b, 1) { // resource_metrics
		for _, sm := range messages(t, rm, 2) { // scope_metrics
			var scope string
			for _, s := range messages(t, sm, 1) {
				scope = strings.Join(stringsOf(t, s, 1), "")
			}
			for _, m := range messages(t, sm, 2) { // metrics
				base := point{
					scope:  scope,
					metric: strings.Join(stringsOf(t, m, 1), ""),
					unit:   strings.Join(stringsOf(t, m, 3), ""),
				}
				for _, data := range append(messages(t, m, 5), messages(t, m, 7)...) { // gauge, sum
					for _, dp := range messages(t, data, 1) {
						p := base
						p.attrs = attrsOf(t, dp, 7)
						p.exemplar = exemplarOf(t, dp, 5)
						for _, f := range fields(t, dp) {
							switch {
							case f.num == 4 && f.typ == protowire.Fixed64Type:
								p.value = math.Float64frombits(f.u)
							case f.num == 6 && f.typ == protowire.Fixed64Type:
								p.value = float64(int64(f.u))
							}
						}
						points = append(points, p)
					}
				}
				for _, data := range messages(t, m, 9) { // histogram
					for _, dp := range messages(t, data, 1) {
						p := base
						p.attrs = attrsOf(t, dp, 9)
						p.exemplar = exemplarOf(t, dp, 8)
						var bounds []float64
						for _, f := range fields(t, dp) {
							switch f.num {
							case 4:
								p.count = f.u
							case 7:
								for b := f.b; len(b) >= 8; b = b[8:] {
									v, _ := protowire.ConsumeFixed64(b)
									bounds = append(bounds, math.Float64frombits(v))
								}
							}
						}
						p.bounds = fmt.Sprint(bounds)
						points = append(points, p)
					}
				}
			}
		}
	}
	return points
}

// exemplarOf is a data point's first exemplar (field num) as
// "<trace id>/<span id>"; empty for none.
func exemplarOf(t *testing.T, b []byte, num protowire.Number) string {
	for _, e := range messages(t, b, num) {
		var traceID, spanID []byte
		for _, f := range fields(t, e) {
			switch f.num {
			case 4:
				spanID = f.b
			case 5:
				traceID = f.b
			}
		}
		return fmt.Sprintf("%x/%x", traceID, spanID)
	}
	return ""
}

func attrsOf(t *testing.T, b []byte, num protowire.Number) string {
	var kvs []string
	for _, kv := range messages(t, b, num) {
		key := strings.Join(stringsOf(t, kv, 1), "")
		for _, v := range messages(t, kv, 2) {
			for _, f := range fields(t, v) {
				switch f.num {
				case 1:
					kvs = append(kvs, key+"="+string(f.b))
				case 2, 3:
					kvs = append(kvs, fmt.Sprintf("%s=%d", key, int64(f.u)))
				case 4:
					kvs = append(kvs, fmt.Sprintf("%s=%v", key, math.Float64frombits(f.u)))
				}
			}
		}
	}
	if len(kvs) == 0 {
		return ""
	}
	return "{" + strings.Join(kvs, ",") + "}"
}

type field struct {
	num protowire.Number
	typ protowire.Type
	u   uint64
	b   []byte
}

func fields(t *testing.T, b []byte) []field {
	t.Helper()
	var out []field
	for len(b) > 0 {
		num, typ, n := protowire.ConsumeTag(b)
		if n < 0 {
			t.Fatalf("bad tag: %v", protowire.ParseError(n))
		}
		b = b[n:]
		f := field{num: num, typ: typ}
		switch typ {
		case protowire.VarintType:
			f.u, n = protowire.ConsumeVarint(b)
		case protowire.Fixed64Type:
			f.u, n = protowire.ConsumeFixed64(b)
		case protowire.Fixed32Type:
			var v uint32
			v, n = protowire.ConsumeFixed32(b)
			f.u = uint64(v)
		case protowire.BytesType:
			f.b, n = protowire.ConsumeBytes(b)
		default:
			t.Fatalf("unexpected wire type %v", typ)
		}
		if n < 0 {
			t.Fatalf("bad field %d: %v", num, protowire.ParseError(n))
		}
		b = b[n:]
		out = append(out, f)
	}
	return out
}

func messages(t *testing.T, b []byte, num protowire.Number) [][]byte {
	var out [][]byte
	for _, f := range fields(t, b) {
		if f.num == num && f.typ == protowire.BytesType {
			out = append(out, f.b)
		}
	}
	return out
}

func stringsOf(t *testing.T, b []byte, num protowire.Number) []string {
	var out []string
	for _, m := range messages(t, b, num) {
		out = append(out, string(m))
	}
	return out
}
