package metrics

import (
	"context"
	"fmt"
	"slices"
	"sync"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/metric"
	"go.opentelemetry.io/otel/metric/embedded"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// Observable instrument callbacks run via a single collector registered with
// the runtime. Once per collection cycle, the collector invokes each callback
// and pushes its observations synchronously.

// callback records observations during a single collection cycle.
type callback func(context.Context, *observation) error

// callbacks stores registered callbacks in registration order.
type callbacks struct {
	mu      sync.Mutex
	next    uint64
	entries []callbackEntry
}

type callbackEntry struct {
	key uint64
	fn  callback
}

func (c *callbacks) add(fn callback) uint64 {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.next++
	c.entries = append(c.entries, callbackEntry{c.next, fn})
	return c.next
}

func (c *callbacks) remove(key uint64) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.entries = slices.DeleteFunc(c.entries, func(e callbackEntry) bool { return e.key == key })
}

func (c *callbacks) snapshot() []callbackEntry {
	c.mu.Lock()
	defer c.mu.Unlock()
	return slices.Clone(c.entries)
}

// register adds fn to the provider's collection callbacks, registering the
// collector with the runtime on the first call.
func (p *Provider) register(fn callback) uint64 {
	p.collectorOnce.Do(func() {
		if err := p.backend.SetCollector(p.collect); err != nil {
			otel.Handle(fmt.Errorf("encore: failed to register metrics collector: %w", err))
		}
	})
	return p.callbacks.add(fn)
}

// collect runs all registered callbacks within the collection timeout. Any
// remaining callbacks are skipped once the deadline expires.
func (p *Provider) collect(out sdkcore.Observer) {
	ctx, cancel := context.WithTimeout(context.Background(), sdkcore.CollectTimeout)
	defer cancel()
	obs := &observation{out: out}
	defer obs.end()
	for _, e := range p.callbacks.snapshot() {
		if ctx.Err() != nil {
			otel.Handle(fmt.Errorf("encore: metric callbacks did not finish within %v", sdkcore.CollectTimeout))
			return
		}
		run(ctx, e.fn, obs)
	}
}

func run(ctx context.Context, fn callback, obs *observation) {
	defer func() {
		if r := recover(); r != nil {
			otel.Handle(fmt.Errorf("encore: metric callback panicked: %v", r))
		}
	}()
	if err := fn(ctx, obs); err != nil {
		otel.Handle(fmt.Errorf("encore: metric callback failed: %w", err))
	}
}

// observation forwards callback measurements to out until the collection ends.
// Safe for concurrent use across goroutines.
type observation struct {
	mu  sync.Mutex
	out sdkcore.Observer
}

func (o *observation) end() {
	o.mu.Lock()
	o.out = nil
	o.mu.Unlock()
}

func (o *observation) int64(id uint32, v int64, opts []metric.ObserveOption) {
	attrs := metric.NewObserveConfig(opts).Attributes()
	encoded := encodeAttrs(&attrs)
	o.mu.Lock()
	if o.out != nil {
		o.out.ObserveI64(id, v, encoded)
	}
	o.mu.Unlock()
}

func (o *observation) float64(id uint32, v float64, opts []metric.ObserveOption) {
	attrs := metric.NewObserveConfig(opts).Attributes()
	encoded := encodeAttrs(&attrs)
	o.mu.Lock()
	if o.out != nil {
		o.out.ObserveF64(id, v, encoded)
	}
	o.mu.Unlock()
}

// int64Observable implements all observable int64 instruments. A nil inst
// acts as a no-op.
type int64Observable struct {
	metric.Int64Observable
	embedded.Int64ObservableCounter
	embedded.Int64ObservableUpDownCounter
	embedded.Int64ObservableGauge

	inst sdkcore.Instrument
}

var (
	_ metric.Int64ObservableCounter       = (*int64Observable)(nil)
	_ metric.Int64ObservableUpDownCounter = (*int64Observable)(nil)
	_ metric.Int64ObservableGauge         = (*int64Observable)(nil)
)

// float64Observable implements all observable float64 instruments.
type float64Observable struct {
	metric.Float64Observable
	embedded.Float64ObservableCounter
	embedded.Float64ObservableUpDownCounter
	embedded.Float64ObservableGauge

	inst sdkcore.Instrument
}

var (
	_ metric.Float64ObservableCounter       = (*float64Observable)(nil)
	_ metric.Float64ObservableUpDownCounter = (*float64Observable)(nil)
	_ metric.Float64ObservableGauge         = (*float64Observable)(nil)
)

// int64Observer observes a single int64 instrument from its callback.
type int64Observer struct {
	embedded.Int64Observer

	id  uint32
	obs *observation
}

func (o int64Observer) Observe(v int64, opts ...metric.ObserveOption) { o.obs.int64(o.id, v, opts) }

type float64Observer struct {
	embedded.Float64Observer

	id  uint32
	obs *observation
}

func (o float64Observer) Observe(v float64, opts ...metric.ObserveOption) {
	o.obs.float64(o.id, v, opts)
}

func (m *meter) int64Observable(kind sdkcore.InstrumentKind, name, unit, description string, cbs []metric.Int64Callback) (*int64Observable, error) {
	inst, err := m.instrument(kind, sdkcore.NumberI64, name, unit, description, nil)
	o := &int64Observable{inst: inst}
	if inst == nil {
		return o, err
	}
	id := inst.ID()
	for _, cb := range cbs {
		m.provider.register(func(ctx context.Context, obs *observation) error {
			return cb(ctx, int64Observer{id: id, obs: obs})
		})
	}
	return o, nil
}

func (m *meter) float64Observable(kind sdkcore.InstrumentKind, name, unit, description string, cbs []metric.Float64Callback) (*float64Observable, error) {
	inst, err := m.instrument(kind, sdkcore.NumberF64, name, unit, description, nil)
	o := &float64Observable{inst: inst}
	if inst == nil {
		return o, err
	}
	id := inst.ID()
	for _, cb := range cbs {
		m.provider.register(func(ctx context.Context, obs *observation) error {
			return cb(ctx, float64Observer{id: id, obs: obs})
		})
	}
	return o, nil
}

func (m *meter) Int64ObservableCounter(name string, opts ...metric.Int64ObservableCounterOption) (metric.Int64ObservableCounter, error) {
	cfg := metric.NewInt64ObservableCounterConfig(opts...)
	return m.int64Observable(sdkcore.InstrumentObservableCounter, name, cfg.Unit(), cfg.Description(), cfg.Callbacks())
}

func (m *meter) Int64ObservableUpDownCounter(name string, opts ...metric.Int64ObservableUpDownCounterOption) (metric.Int64ObservableUpDownCounter, error) {
	cfg := metric.NewInt64ObservableUpDownCounterConfig(opts...)
	return m.int64Observable(sdkcore.InstrumentObservableUpDownCounter, name, cfg.Unit(), cfg.Description(), cfg.Callbacks())
}

func (m *meter) Int64ObservableGauge(name string, opts ...metric.Int64ObservableGaugeOption) (metric.Int64ObservableGauge, error) {
	cfg := metric.NewInt64ObservableGaugeConfig(opts...)
	return m.int64Observable(sdkcore.InstrumentObservableGauge, name, cfg.Unit(), cfg.Description(), cfg.Callbacks())
}

func (m *meter) Float64ObservableCounter(name string, opts ...metric.Float64ObservableCounterOption) (metric.Float64ObservableCounter, error) {
	cfg := metric.NewFloat64ObservableCounterConfig(opts...)
	return m.float64Observable(sdkcore.InstrumentObservableCounter, name, cfg.Unit(), cfg.Description(), cfg.Callbacks())
}

func (m *meter) Float64ObservableUpDownCounter(name string, opts ...metric.Float64ObservableUpDownCounterOption) (metric.Float64ObservableUpDownCounter, error) {
	cfg := metric.NewFloat64ObservableUpDownCounterConfig(opts...)
	return m.float64Observable(sdkcore.InstrumentObservableUpDownCounter, name, cfg.Unit(), cfg.Description(), cfg.Callbacks())
}

func (m *meter) Float64ObservableGauge(name string, opts ...metric.Float64ObservableGaugeOption) (metric.Float64ObservableGauge, error) {
	cfg := metric.NewFloat64ObservableGaugeConfig(opts...)
	return m.float64Observable(sdkcore.InstrumentObservableGauge, name, cfg.Unit(), cfg.Description(), cfg.Callbacks())
}

// RegisterCallback runs f on each collection cycle. Only observations for the
// listed instruments belonging to this provider are recorded; others are
// ignored.
func (m *meter) RegisterCallback(f metric.Callback, instruments ...metric.Observable) (metric.Registration, error) {
	var ids []uint32
	for _, inst := range instruments {
		switch o := inst.(type) {
		case *int64Observable:
			if o.inst != nil {
				ids = append(ids, o.inst.ID())
			}
		case *float64Observable:
			if o.inst != nil {
				ids = append(ids, o.inst.ID())
			}
		}
	}
	if len(ids) == 0 {
		return noRegistration{}, nil
	}
	key := m.provider.register(func(ctx context.Context, obs *observation) error {
		return f(ctx, &observer{ids: ids, obs: obs})
	})
	return &registration{provider: m.provider, key: key}, nil
}

// observer restricts observations to the instruments registered with a callback.
type observer struct {
	embedded.Observer

	ids []uint32
	obs *observation
}

func (o *observer) ObserveInt64(inst metric.Int64Observable, v int64, opts ...metric.ObserveOption) {
	if i, ok := inst.(*int64Observable); ok && i.inst != nil && slices.Contains(o.ids, i.inst.ID()) {
		o.obs.int64(i.inst.ID(), v, opts)
	}
}

func (o *observer) ObserveFloat64(inst metric.Float64Observable, v float64, opts ...metric.ObserveOption) {
	if i, ok := inst.(*float64Observable); ok && i.inst != nil && slices.Contains(o.ids, i.inst.ID()) {
		o.obs.float64(i.inst.ID(), v, opts)
	}
}

type registration struct {
	embedded.Registration

	provider *Provider
	key      uint64
}

func (r *registration) Unregister() error {
	r.provider.callbacks.remove(r.key)
	return nil
}

type noRegistration struct {
	embedded.Registration
}

func (noRegistration) Unregister() error { return nil }
