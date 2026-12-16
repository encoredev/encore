package metrics

import (
	"fmt"
	"strings"
	"sync"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/metric"
	"go.opentelemetry.io/otel/metric/embedded"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// MeterProvider returns Encore's OpenTelemetry MeterProvider, which records
// metrics into the Encore runtime (initialized lazily on first instrument).
// Pass it to instrumentation libraries or register it globally with
// otel.SetMeterProvider so OpenTelemetry API instruments are exported
// alongside Encore metrics.
func MeterProvider() *Provider {
	return meterProvider()
}

var meterProvider = sync.OnceValue(func() *Provider {
	return newProvider(sdkcore.CoreMeters{})
})

// Provider implements [metric.MeterProvider] on top of the Encore runtime's
// telemetry pipeline, which aggregates and exports measurements. Each
// measurement carries its attributes and, when recorded inside a sampled span,
// its span context for exemplars.
type Provider struct {
	embedded.MeterProvider

	backend meterBackend
	meters  sync.Map // meterKey -> *meter

	collectorOnce sync.Once
	callbacks     callbacks
}

var _ metric.MeterProvider = (*Provider)(nil)

type meterBackend interface {
	sdkcore.Meters
	Enabled() bool
}

// newProvider creates a Provider backed by backend.
func newProvider(backend meterBackend) *Provider {
	return &Provider{backend: backend}
}

type meterKey struct {
	name, version, schemaURL string
	attrs                    attribute.Distinct
}

// Meter returns a [metric.Meter] for the given instrumentation scope and
// options, reusing the same instance for identical scopes.
func (p *Provider) Meter(name string, opts ...metric.MeterOption) metric.Meter {
	cfg := metric.NewMeterConfig(opts...)
	attrs := cfg.InstrumentationAttributes()
	key := meterKey{name, cfg.InstrumentationVersion(), cfg.SchemaURL(), attrs.Equivalent()}
	if m, ok := p.meters.Load(key); ok {
		return m.(*meter)
	}
	m, _ := p.meters.LoadOrStore(key, &meter{
		provider:  p,
		name:      name,
		version:   key.version,
		schemaURL: key.schemaURL,
		attrs:     appendAttrs(nil, &attrs),
	})
	return m.(*meter)
}

// meter creates instruments within a single instrumentation scope. Duplicate
// synchronous instruments return the existing instance.
type meter struct {
	embedded.Meter

	provider                 *Provider
	name, version, schemaURL string
	// attrs holds the encoded scope attributes.
	attrs []byte
	// syncs caches synchronous instruments keyed by instKey.
	syncs sync.Map
}

// instKey uniquely identifies a synchronous instrument within a meter
// (instrument names are matched case-insensitively).
type instKey struct {
	kind             sdkcore.InstrumentKind
	number           sdkcore.NumberKind
	name, unit, desc string
	bounds           string
	hasBounds        bool
}

// cachedSync returns an existing synchronous instrument or registers a new one
// and wraps it. Failed registrations are not cached.
func cachedSync[T any](m *meter, kind sdkcore.InstrumentKind, number sdkcore.NumberKind, name, unit, desc string, boundaries []float64, wrap func(sdkcore.Instrument) T) (T, error) {
	key := instKey{kind: kind, number: number, name: strings.ToLower(name), unit: unit, desc: desc}
	if boundaries != nil {
		key.bounds, key.hasBounds = fmt.Sprint(boundaries), true
	}
	if v, ok := m.syncs.Load(key); ok {
		return v.(T), nil
	}
	inst, err := m.instrument(kind, number, name, unit, desc, boundaries)
	if err != nil {
		return wrap(nil), err
	}
	// Register even without a destination so malformed descriptors still
	// report errors. Cache a no-op in that case to skip preparing attributes
	// and exemplars and calling the core on every measurement.
	if !m.provider.backend.Enabled() {
		inst = nil
	}
	v, _ := m.syncs.LoadOrStore(key, wrap(inst))
	return v.(T), nil
}

func newInt64Inst(inst sdkcore.Instrument) *int64Inst     { return &int64Inst{inst: inst} }
func newFloat64Inst(inst sdkcore.Instrument) *float64Inst { return &float64Inst{inst: inst} }
func newUint64Inst(inst sdkcore.Instrument) *uint64Inst   { return &uint64Inst{inst: inst} }

// uint64Instrument returns a uint64 counter or gauge instrument for Encore metrics.
func (m *meter) uint64Instrument(kind sdkcore.InstrumentKind, name, unit, description string) *uint64Inst {
	inst, _ := cachedSync(m, kind, sdkcore.NumberU64, name, unit, description, nil, newUint64Inst)
	return inst
}

// instrument registers an instrument in this meter's scope. On error, it
// notifies otel.Handle and returns a nil instrument (which acts as a no-op).
func (m *meter) instrument(kind sdkcore.InstrumentKind, number sdkcore.NumberKind, name, unit, description string, boundaries []float64) (sdkcore.Instrument, error) {
	inst, err := m.provider.backend.Instrument(sdkcore.InstrumentDesc{
		ScopeName:      m.name,
		ScopeVersion:   m.version,
		ScopeSchemaURL: m.schemaURL,
		ScopeAttrs:     m.attrs,
		Kind:           kind,
		Number:         number,
		Name:           name,
		Unit:           unit,
		Description:    description,
		Boundaries:     boundaries,
	})
	if err != nil {
		err = fmt.Errorf("encore: instrument %q: %w", name, err)
		otel.Handle(err)
		return nil, err
	}
	return inst, nil
}

func (m *meter) Int64Counter(name string, opts ...metric.Int64CounterOption) (metric.Int64Counter, error) {
	cfg := metric.NewInt64CounterConfig(opts...)
	return cachedSync(m, sdkcore.InstrumentCounter, sdkcore.NumberI64, name, cfg.Unit(), cfg.Description(), nil, newInt64Inst)
}

func (m *meter) Int64UpDownCounter(name string, opts ...metric.Int64UpDownCounterOption) (metric.Int64UpDownCounter, error) {
	cfg := metric.NewInt64UpDownCounterConfig(opts...)
	return cachedSync(m, sdkcore.InstrumentUpDownCounter, sdkcore.NumberI64, name, cfg.Unit(), cfg.Description(), nil, newInt64Inst)
}

func (m *meter) Int64Histogram(name string, opts ...metric.Int64HistogramOption) (metric.Int64Histogram, error) {
	cfg := metric.NewInt64HistogramConfig(opts...)
	return cachedSync(m, sdkcore.InstrumentHistogram, sdkcore.NumberI64, name, cfg.Unit(), cfg.Description(), cfg.ExplicitBucketBoundaries(), newInt64Inst)
}

func (m *meter) Int64Gauge(name string, opts ...metric.Int64GaugeOption) (metric.Int64Gauge, error) {
	cfg := metric.NewInt64GaugeConfig(opts...)
	return cachedSync(m, sdkcore.InstrumentGauge, sdkcore.NumberI64, name, cfg.Unit(), cfg.Description(), nil, newInt64Inst)
}

func (m *meter) Float64Counter(name string, opts ...metric.Float64CounterOption) (metric.Float64Counter, error) {
	cfg := metric.NewFloat64CounterConfig(opts...)
	return cachedSync(m, sdkcore.InstrumentCounter, sdkcore.NumberF64, name, cfg.Unit(), cfg.Description(), nil, newFloat64Inst)
}

func (m *meter) Float64UpDownCounter(name string, opts ...metric.Float64UpDownCounterOption) (metric.Float64UpDownCounter, error) {
	cfg := metric.NewFloat64UpDownCounterConfig(opts...)
	return cachedSync(m, sdkcore.InstrumentUpDownCounter, sdkcore.NumberF64, name, cfg.Unit(), cfg.Description(), nil, newFloat64Inst)
}

func (m *meter) Float64Histogram(name string, opts ...metric.Float64HistogramOption) (metric.Float64Histogram, error) {
	cfg := metric.NewFloat64HistogramConfig(opts...)
	return cachedSync(m, sdkcore.InstrumentHistogram, sdkcore.NumberF64, name, cfg.Unit(), cfg.Description(), cfg.ExplicitBucketBoundaries(), newFloat64Inst)
}

func (m *meter) Float64Gauge(name string, opts ...metric.Float64GaugeOption) (metric.Float64Gauge, error) {
	cfg := metric.NewFloat64GaugeConfig(opts...)
	return cachedSync(m, sdkcore.InstrumentGauge, sdkcore.NumberF64, name, cfg.Unit(), cfg.Description(), nil, newFloat64Inst)
}
