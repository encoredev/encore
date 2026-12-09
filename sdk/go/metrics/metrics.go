package metrics

import (
	"context"
	"encoding/json/v2"
	"runtime/debug"
	"sync"

	"go.opentelemetry.io/otel/metric"
	"go.opentelemetry.io/otel/metric/noop"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/appconf"
)

// CounterValue constrains the numeric value types supported by [Counter]:
// uint64 for whole counts or float64 for fractional amounts.
type CounterValue interface {
	uint64 | float64
}

// UpDownCounterValue constrains the numeric value types supported by
// [UpDownCounter]: int64 for whole counts or float64 for fractional amounts.
type UpDownCounterValue interface {
	int64 | float64
}

// GaugeValue constrains the numeric value types supported by [Gauge].
type GaugeValue interface {
	int64 | uint64 | float64
}

// Labels constrains the label struct type for metric groups. Each field must
// be a string, bool, or integer, and is exported as a snake_case attribute
// name (for example, UserTier becomes "user_tier").
type Labels interface {
	comparable
}

// CounterConfig configures a [Counter] or [CounterGroup].
type CounterConfig struct {
	// Unit is the UCUM unit exported with the metric (for example, "By" or
	// "{request}"). See https://ucum.org.
	Unit string
	// Description describes what the counter measures, used when the variable
	// has no doc comment.
	Description string
	// Scope controls which services may record to this counter: [Service]
	// (default), [Shared], or [Global]. Must be written as a constant literal
	// so Encore can read it statically.
	Scope Scope

	// Tags attaches key/value metadata for policy evaluation (for example,
	// {"data": "pci"}). Up to 32 tags may be specified. Keys and values may
	// contain lowercase letters, digits, "_", and "-" (up to 63 characters),
	// and keys must start with a letter; keys starting with "encore" are
	// reserved. Must be a map literal of string literals; tags are not visible
	// at runtime.
	Tags map[string]string
}

// UpDownCounterConfig configures an [UpDownCounter] or [UpDownCounterGroup].
type UpDownCounterConfig struct {
	// Unit is the UCUM unit exported with the metric (for example, "By" or
	// "{request}").
	Unit string
	// Description describes what the counter measures, used when the variable
	// has no doc comment.
	Description string
	// Scope controls which services may record to this counter: [Service]
	// (default), [Shared], or [Global]. Must be written as a constant literal
	// so Encore can read it statically.
	Scope Scope

	// Tags attaches key/value metadata for policy evaluation (for example,
	// {"data": "pci"}). Up to 32 tags may be specified. Keys and values may
	// contain lowercase letters, digits, "_", and "-" (up to 63 characters),
	// and keys must start with a letter; keys starting with "encore" are
	// reserved. Must be a map literal of string literals; tags are not visible
	// at runtime.
	Tags map[string]string
}

// GaugeConfig configures a [Gauge] or [GaugeGroup].
type GaugeConfig struct {
	// Unit is the UCUM unit exported with the metric (for example, "By" or
	// "Cel").
	Unit string
	// Description describes what the gauge measures, used when the variable
	// has no doc comment.
	Description string
	// Scope controls which services may record to this gauge: [Service]
	// (default), [Shared], or [Global]. Must be written as a constant literal
	// so Encore can read it statically.
	Scope Scope

	// Tags attaches key/value metadata for policy evaluation (for example,
	// {"data": "pci"}). Up to 32 tags may be specified. Keys and values may
	// contain lowercase letters, digits, "_", and "-" (up to 63 characters),
	// and keys must start with a letter; keys starting with "encore" are
	// reserved. Must be a map literal of string literals; tags are not visible
	// at runtime.
	Tags map[string]string
}

// HistogramConfig configures a [Histogram] or [HistogramGroup].
type HistogramConfig struct {
	// Unit is the UCUM unit exported with the metric (for example, "s" or "By").
	Unit string
	// Description describes what the histogram records, used when the variable
	// has no doc comment.
	Description string
	// Buckets specifies explicit ascending upper bounds for histogram buckets.
	// If nil, OpenTelemetry's default bucket boundaries are used.
	Buckets []float64
	// Scope controls which services may record to this histogram: [Service]
	// (default), [Shared], or [Global]. Must be written as a constant literal
	// so Encore can read it statically.
	Scope Scope

	// Tags attaches key/value metadata for policy evaluation (for example,
	// {"data": "pci"}). Up to 32 tags may be specified. Keys and values may
	// contain lowercase letters, digits, "_", and "-" (up to 63 characters),
	// and keys must start with a letter; keys starting with "encore" are
	// reserved. Must be a map literal of string literals; tags are not visible
	// at runtime.
	Tags map[string]string
}

// first returns the first config element, or the zero value if cfg is empty.
func first[C any](cfg []C) C {
	var c C
	if len(cfg) > 0 {
		c = cfg[0]
	}
	return c
}

// declaredMeter returns the OpenTelemetry meter used for declared Encore metrics.
func declaredMeter() metric.Meter {
	return metricsProvider().Meter(sdkcore.SDKScope, metric.WithInstrumentationVersion(sdkVersion()))
}

// metricsProvider returns Encore's meter provider when running under Encore,
// or a no-op provider otherwise.
var metricsProvider = func() metric.MeterProvider {
	if appconf.UnderEncore() {
		return MeterProvider()
	}
	return noop.NewMeterProvider()
}

// Scope specifies which services are allowed to record to a metric.
type Scope int

const (
	// Service scopes a metric to the declaring service, which is the only
	// service that may record to it. Its name is unique within the service and
	// exported as "<service>.<name>". This is the default (zero) value.
	Service Scope = iota
	// Shared makes a metric shared across services under a single app-wide
	// name. Each service that records to it is tracked as a user.
	Shared
	// Global makes a metric available app-wide so any code—including libraries
	// outside services—may record to it.
	Global
)

// exportedName returns the exported instrument name for a metric, prefixing
// service-scoped metrics with the hosted service name.
func exportedName(name string, sc Scope) string {
	if svc := hostedService(); sc == Service && svc != "" {
		return svc + "." + name
	}
	return name
}

// hostedService returns the name of the service hosted by this process, or
// empty if none or running outside Encore.
var hostedService = sync.OnceValue(func() string {
	if !appconf.UnderEncore() {
		return ""
	}
	data, err := sdkcore.AppMetaJSON()
	if err != nil {
		return ""
	}
	var meta struct {
		Deploy struct {
			HostedServices []struct {
				Name string `json:"name"`
			} `json:"hosted_services"`
		} `json:"deploy"`
	}
	if json.Unmarshal(data, &meta) != nil || len(meta.Deploy.HostedServices) == 0 {
		return ""
	}
	return meta.Deploy.HostedServices[0].Name
})

// sdkVersion returns the build version of sdk.encore.dev/v2, or empty if unknown.
var sdkVersion = sync.OnceValue(func() string {
	info, ok := debug.ReadBuildInfo()
	if !ok {
		return ""
	}
	mods := append([]*debug.Module{&info.Main}, info.Deps...)
	for _, m := range mods {
		if m.Path != "sdk.encore.dev/v2" {
			continue
		}
		if m.Replace != nil && m.Replace.Version != "" {
			return m.Replace.Version
		}
		if m.Version != "(devel)" {
			return m.Version
		}
	}
	return ""
})

// number identifies the numeric representation of an instrument's value type.
type number uint8

const (
	signed number = iota
	unsigned
	float
)

func numberOf[V int64 | uint64 | float64]() number {
	switch any(*new(V)).(type) {
	case uint64:
		return unsigned
	case float64:
		return float
	default:
		return signed
	}
}

// uint64Instrument creates a uint64 counter or gauge on Encore's meter, or a
// no-op instrument when m is not an Encore meter.
func uint64Instrument(m metric.Meter, kind sdkcore.InstrumentKind, name, unit, description string) *uint64Inst {
	if em, ok := m.(*meter); ok {
		return em.uint64Instrument(kind, name, unit, description)
	}
	return &uint64Inst{}
}

// counter holds the lazily initialized OpenTelemetry instrument for a Counter.
type counter struct {
	once   sync.Once
	name   string
	cfg    CounterConfig
	number number
	u      *uint64Inst
	f      metric.Float64Counter
}

func (c *counter) init() {
	m := declaredMeter()
	if c.number == unsigned {
		c.u = uint64Instrument(m, sdkcore.InstrumentCounter, exportedName(c.name, c.cfg.Scope), c.cfg.Unit, c.cfg.Description)
		return
	}
	unit, desc := metric.WithUnit(c.cfg.Unit), metric.WithDescription(c.cfg.Description)
	if c.f, _ = m.Float64Counter(exportedName(c.name, c.cfg.Scope), unit, desc); c.f == nil {
		c.f = noop.Float64Counter{}
	}
}

// Counter tracks a monotonically increasing sum, such as requests handled or
// bytes sent.
type Counter[V CounterValue] struct {
	c *counter
	// opts holds a group's label attributes.
	opts []metric.AddOption
}

// Increment adds 1 to the counter.
func (c *Counter[V]) Increment(ctx context.Context) { c.Add(ctx, 1) }

// Ref returns the counter for passing to helper functions or libraries. Encore
// attributes metric usage to the service that calls Ref.
func (c *Counter[V]) Ref() *Counter[V] { return c }

// Add adds delta to the counter. Negative values are ignored.
func (c *Counter[V]) Add(ctx context.Context, delta V) {
	if delta < 0 {
		return
	}
	in := c.c
	in.once.Do(in.init)
	if in.number == float {
		in.f.Add(ctx, float64(delta), c.opts...)
	} else {
		in.u.Add(ctx, uint64(delta), c.opts...)
	}
}

// CounterGroup tracks a [Counter] partitioned by label struct L.
type CounterGroup[L Labels, V CounterValue] struct {
	c       *counter
	labels  *labels[L]
	handles handles[L, *Counter[V]]
}

// With returns the [Counter] bound to the given label values.
func (g *CounterGroup[L, V]) With(labels L) *Counter[V] {
	return g.handles.get(labels, func(l *L) *Counter[V] {
		return &Counter[V]{c: g.c, opts: []metric.AddOption{g.labels.option(l)}}
	})
}

// Ref returns the counter group for passing to helper functions or libraries.
// Encore attributes metric usage to the service that calls Ref.
func (g *CounterGroup[L, V]) Ref() *CounterGroup[L, V] { return g }

func newCounter[V CounterValue](name string, cfg CounterConfig) *counter {
	return &counter{name: name, cfg: cfg, number: numberOf[V]()}
}

// NewCounter declares a [Counter] with the given name and optional
// [CounterConfig] (at most one). By default, the counter is scoped to the
// declaring service. Both name and config fields must be literals so Encore
// can read them statically.
func NewCounter[V CounterValue](name string, cfg ...CounterConfig) *Counter[V] {
	return &Counter[V]{c: newCounter[V](name, first(cfg))}
}

// NewCounterGroup declares a [CounterGroup] with the given name, label type L,
// and optional [CounterConfig].
func NewCounterGroup[L Labels, V CounterValue](name string, cfg ...CounterConfig) *CounterGroup[L, V] {
	return &CounterGroup[L, V]{c: newCounter[V](name, first(cfg)), labels: newLabels[L]()}
}

// NamedCounter binds an existing [Shared] or [Global] counter declared
// elsewhere (including in another service or language). It inherits the
// original declaration's unit and description. The name must be a string
// literal.
func NamedCounter[V CounterValue](name string) *Counter[V] {
	return &Counter[V]{c: newCounter[V](name, CounterConfig{Scope: Shared})}
}

// NamedCounterGroup binds an existing [Shared] or [Global] counter group
// declared elsewhere, with label type L. The name must be a string literal.
func NamedCounterGroup[L Labels, V CounterValue](name string) *CounterGroup[L, V] {
	return &CounterGroup[L, V]{c: newCounter[V](name, CounterConfig{Scope: Shared}), labels: newLabels[L]()}
}

// upDownCounter holds the lazily initialized OpenTelemetry instrument for an
// UpDownCounter.
type upDownCounter struct {
	once   sync.Once
	name   string
	cfg    UpDownCounterConfig
	number number
	i      metric.Int64UpDownCounter
	f      metric.Float64UpDownCounter
}

func (c *upDownCounter) init() {
	m := declaredMeter()
	unit, desc := metric.WithUnit(c.cfg.Unit), metric.WithDescription(c.cfg.Description)
	if c.number == float {
		if c.f, _ = m.Float64UpDownCounter(exportedName(c.name, c.cfg.Scope), unit, desc); c.f == nil {
			c.f = noop.Float64UpDownCounter{}
		}
		return
	}
	if c.i, _ = m.Int64UpDownCounter(exportedName(c.name, c.cfg.Scope), unit, desc); c.i == nil {
		c.i = noop.Int64UpDownCounter{}
	}
}

// UpDownCounter tracks a sum that can both increase and decrease, such as
// queued jobs or open connections.
type UpDownCounter[V UpDownCounterValue] struct {
	c    *upDownCounter
	opts []metric.AddOption
}

// Increment adds 1 to the counter.
func (c *UpDownCounter[V]) Increment(ctx context.Context) { c.Add(ctx, 1) }

// Decrement subtracts 1 from the counter.
func (c *UpDownCounter[V]) Decrement(ctx context.Context) { c.Add(ctx, -1) }

// Ref returns the counter for passing to helper functions or libraries. Encore
// attributes metric usage to the service that calls Ref.
func (c *UpDownCounter[V]) Ref() *UpDownCounter[V] { return c }

// Add adds delta (which may be negative) to the counter.
func (c *UpDownCounter[V]) Add(ctx context.Context, delta V) {
	in := c.c
	in.once.Do(in.init)
	if in.number == float {
		in.f.Add(ctx, float64(delta), c.opts...)
	} else {
		in.i.Add(ctx, int64(delta), c.opts...)
	}
}

// UpDownCounterGroup tracks an [UpDownCounter] partitioned by label struct L.
type UpDownCounterGroup[L Labels, V UpDownCounterValue] struct {
	c       *upDownCounter
	labels  *labels[L]
	handles handles[L, *UpDownCounter[V]]
}

// With returns the [UpDownCounter] bound to the given label values.
func (g *UpDownCounterGroup[L, V]) With(labels L) *UpDownCounter[V] {
	return g.handles.get(labels, func(l *L) *UpDownCounter[V] {
		return &UpDownCounter[V]{c: g.c, opts: []metric.AddOption{g.labels.option(l)}}
	})
}

// Ref returns the counter group for passing to helper functions or libraries.
// Encore attributes metric usage to the service that calls Ref.
func (g *UpDownCounterGroup[L, V]) Ref() *UpDownCounterGroup[L, V] { return g }

func newUpDownCounter[V UpDownCounterValue](name string, cfg UpDownCounterConfig) *upDownCounter {
	return &upDownCounter{name: name, cfg: cfg, number: numberOf[V]()}
}

// NewUpDownCounter declares an [UpDownCounter] with the given name and
// optional [UpDownCounterConfig] (at most one). By default, the counter is
// scoped to the declaring service.
func NewUpDownCounter[V UpDownCounterValue](name string, cfg ...UpDownCounterConfig) *UpDownCounter[V] {
	return &UpDownCounter[V]{c: newUpDownCounter[V](name, first(cfg))}
}

// NewUpDownCounterGroup declares an [UpDownCounterGroup] with the given name,
// label type L, and optional [UpDownCounterConfig].
func NewUpDownCounterGroup[L Labels, V UpDownCounterValue](name string, cfg ...UpDownCounterConfig) *UpDownCounterGroup[L, V] {
	return &UpDownCounterGroup[L, V]{c: newUpDownCounter[V](name, first(cfg)), labels: newLabels[L]()}
}

// NamedUpDownCounter binds an existing [Shared] or [Global] up-down counter
// declared elsewhere. The name must be a string literal.
func NamedUpDownCounter[V UpDownCounterValue](name string) *UpDownCounter[V] {
	return &UpDownCounter[V]{c: newUpDownCounter[V](name, UpDownCounterConfig{Scope: Shared})}
}

// NamedUpDownCounterGroup binds an existing [Shared] or [Global] up-down
// counter group declared elsewhere, with label type L. The name must be a
// string literal.
func NamedUpDownCounterGroup[L Labels, V UpDownCounterValue](name string) *UpDownCounterGroup[L, V] {
	return &UpDownCounterGroup[L, V]{c: newUpDownCounter[V](name, UpDownCounterConfig{Scope: Shared}), labels: newLabels[L]()}
}

// gauge holds the lazily initialized OpenTelemetry instrument for a Gauge.
type gauge struct {
	once   sync.Once
	name   string
	cfg    GaugeConfig
	number number
	i      metric.Int64Gauge
	u      *uint64Inst
	f      metric.Float64Gauge
}

func (g *gauge) init() {
	m := declaredMeter()
	if g.number == unsigned {
		g.u = uint64Instrument(m, sdkcore.InstrumentGauge, exportedName(g.name, g.cfg.Scope), g.cfg.Unit, g.cfg.Description)
		return
	}
	unit, desc := metric.WithUnit(g.cfg.Unit), metric.WithDescription(g.cfg.Description)
	if g.number == float {
		if g.f, _ = m.Float64Gauge(exportedName(g.name, g.cfg.Scope), unit, desc); g.f == nil {
			g.f = noop.Float64Gauge{}
		}
		return
	}
	if g.i, _ = m.Int64Gauge(exportedName(g.name, g.cfg.Scope), unit, desc); g.i == nil {
		g.i = noop.Int64Gauge{}
	}
}

// Gauge records a point-in-time value, such as a temperature or pool size.
type Gauge[V GaugeValue] struct {
	g    *gauge
	opts []metric.RecordOption
}

// Set records v as the gauge's current value.
func (g *Gauge[V]) Set(ctx context.Context, v V) {
	in := g.g
	in.once.Do(in.init)
	switch in.number {
	case float:
		in.f.Record(ctx, float64(v), g.opts...)
	case unsigned:
		in.u.Record(ctx, uint64(v), g.opts...)
	default:
		in.i.Record(ctx, int64(v), g.opts...)
	}
}

// Ref returns the gauge for passing to helper functions or libraries. Encore
// attributes metric usage to the service that calls Ref.
func (g *Gauge[V]) Ref() *Gauge[V] { return g }

// GaugeGroup tracks a [Gauge] partitioned by label struct L.
type GaugeGroup[L Labels, V GaugeValue] struct {
	g       *gauge
	labels  *labels[L]
	handles handles[L, *Gauge[V]]
}

// With returns the [Gauge] bound to the given label values.
func (g *GaugeGroup[L, V]) With(labels L) *Gauge[V] {
	return g.handles.get(labels, func(l *L) *Gauge[V] {
		return &Gauge[V]{g: g.g, opts: []metric.RecordOption{g.labels.option(l)}}
	})
}

// Ref returns the gauge group for passing to helper functions or libraries.
// Encore attributes metric usage to the service that calls Ref.
func (g *GaugeGroup[L, V]) Ref() *GaugeGroup[L, V] { return g }

func newGauge[V GaugeValue](name string, cfg GaugeConfig) *gauge {
	return &gauge{name: name, cfg: cfg, number: numberOf[V]()}
}

// NewGauge declares a [Gauge] with the given name and optional [GaugeConfig]
// (at most one). By default, the gauge is scoped to the declaring service.
func NewGauge[V GaugeValue](name string, cfg ...GaugeConfig) *Gauge[V] {
	return &Gauge[V]{g: newGauge[V](name, first(cfg))}
}

// NewGaugeGroup declares a [GaugeGroup] with the given name, label type L, and
// optional [GaugeConfig].
func NewGaugeGroup[L Labels, V GaugeValue](name string, cfg ...GaugeConfig) *GaugeGroup[L, V] {
	return &GaugeGroup[L, V]{g: newGauge[V](name, first(cfg)), labels: newLabels[L]()}
}

// NamedGauge binds an existing [Shared] or [Global] gauge declared elsewhere.
// The name must be a string literal.
func NamedGauge[V GaugeValue](name string) *Gauge[V] {
	return &Gauge[V]{g: newGauge[V](name, GaugeConfig{Scope: Shared})}
}

// NamedGaugeGroup binds an existing [Shared] or [Global] gauge group declared
// elsewhere, with label type L. The name must be a string literal.
func NamedGaugeGroup[L Labels, V GaugeValue](name string) *GaugeGroup[L, V] {
	return &GaugeGroup[L, V]{g: newGauge[V](name, GaugeConfig{Scope: Shared}), labels: newLabels[L]()}
}

// histogram holds the lazily initialized OpenTelemetry instrument for a Histogram.
type histogram struct {
	once sync.Once
	name string
	cfg  HistogramConfig
	h    metric.Float64Histogram
}

func (h *histogram) init() {
	opts := []metric.Float64HistogramOption{metric.WithUnit(h.cfg.Unit), metric.WithDescription(h.cfg.Description)}
	if h.cfg.Buckets != nil {
		opts = append(opts, metric.WithExplicitBucketBoundaries(h.cfg.Buckets...))
	}
	if h.h, _ = declaredMeter().Float64Histogram(exportedName(h.name, h.cfg.Scope), opts...); h.h == nil {
		h.h = noop.Float64Histogram{}
	}
}

// Histogram records a distribution of values across buckets, such as request
// latency percentiles.
type Histogram struct {
	h    *histogram
	opts []metric.RecordOption
}

// Record adds a measurement v to the histogram.
func (h *Histogram) Record(ctx context.Context, v float64) {
	in := h.h
	in.once.Do(in.init)
	in.h.Record(ctx, v, h.opts...)
}

// Ref returns the histogram for passing to helper functions or libraries.
// Encore attributes metric usage to the service that calls Ref.
func (h *Histogram) Ref() *Histogram { return h }

// HistogramGroup tracks a [Histogram] partitioned by label struct L.
type HistogramGroup[L Labels] struct {
	h       *histogram
	labels  *labels[L]
	handles handles[L, *Histogram]
}

// With returns the [Histogram] bound to the given label values.
func (g *HistogramGroup[L]) With(labels L) *Histogram {
	return g.handles.get(labels, func(l *L) *Histogram {
		return &Histogram{h: g.h, opts: []metric.RecordOption{g.labels.option(l)}}
	})
}

// Ref returns the histogram group for passing to helper functions or
// libraries. Encore attributes metric usage to the service that calls Ref.
func (g *HistogramGroup[L]) Ref() *HistogramGroup[L] { return g }

// NewHistogram declares a [Histogram] with the given name and optional
// [HistogramConfig] (at most one). By default, the histogram is scoped to the
// declaring service and uses OpenTelemetry's default bucket boundaries.
func NewHistogram(name string, cfg ...HistogramConfig) *Histogram {
	return &Histogram{h: &histogram{name: name, cfg: first(cfg)}}
}

// NewHistogramGroup declares a [HistogramGroup] with the given name, label
// type L, and optional [HistogramConfig].
func NewHistogramGroup[L Labels](name string, cfg ...HistogramConfig) *HistogramGroup[L] {
	return &HistogramGroup[L]{h: &histogram{name: name, cfg: first(cfg)}, labels: newLabels[L]()}
}

// NamedHistogram binds an existing [Shared] or [Global] histogram declared
// elsewhere, inheriting its bucket boundaries. The name must be a string
// literal.
func NamedHistogram(name string) *Histogram {
	return &Histogram{h: &histogram{name: name, cfg: HistogramConfig{Scope: Shared}}}
}

// NamedHistogramGroup binds an existing [Shared] or [Global] histogram group
// declared elsewhere, with label type L. The name must be a string literal.
func NamedHistogramGroup[L Labels](name string) *HistogramGroup[L] {
	return &HistogramGroup[L]{h: &histogram{name: name, cfg: HistogramConfig{Scope: Shared}}, labels: newLabels[L]()}
}
