package metrics

import (
	"context"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/metric"
	"go.opentelemetry.io/otel/metric/embedded"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// int64Inst is every synchronous int64 instrument: each measurement is one
// call into the runtime. A nil inst records nothing.
type int64Inst struct {
	embedded.Int64Counter
	embedded.Int64UpDownCounter
	embedded.Int64Histogram
	embedded.Int64Gauge

	inst sdkcore.Instrument
}

var (
	_ metric.Int64Counter       = (*int64Inst)(nil)
	_ metric.Int64UpDownCounter = (*int64Inst)(nil)
	_ metric.Int64Histogram     = (*int64Inst)(nil)
	_ metric.Int64Gauge         = (*int64Inst)(nil)
)

func (i *int64Inst) Add(ctx context.Context, v int64, opts ...metric.AddOption) {
	if i.inst == nil {
		return
	}
	attrs := metric.NewAddConfig(opts).Attributes()
	i.record(ctx, v, &attrs)
}

func (i *int64Inst) Record(ctx context.Context, v int64, opts ...metric.RecordOption) {
	if i.inst == nil {
		return
	}
	attrs := metric.NewRecordConfig(opts).Attributes()
	i.record(ctx, v, &attrs)
}

// Enabled reports whether the instrument was registered; without a metrics
// destination the runtime drops what it records.
func (i *int64Inst) Enabled(context.Context) bool { return i.inst != nil }

func (i *int64Inst) record(ctx context.Context, v int64, attrs *attribute.Set) {
	if span := sampledSpan(ctx); span != nil {
		i.inst.RecordI64(v, encodeAttrs(attrs), span[:])
		spans.Put(span)
		return
	}
	i.inst.RecordI64(v, encodeAttrs(attrs), nil)
}

// float64Inst is every synchronous float64 instrument.
type float64Inst struct {
	embedded.Float64Counter
	embedded.Float64UpDownCounter
	embedded.Float64Histogram
	embedded.Float64Gauge

	inst sdkcore.Instrument
}

var (
	_ metric.Float64Counter       = (*float64Inst)(nil)
	_ metric.Float64UpDownCounter = (*float64Inst)(nil)
	_ metric.Float64Histogram     = (*float64Inst)(nil)
	_ metric.Float64Gauge         = (*float64Inst)(nil)
)

func (i *float64Inst) Add(ctx context.Context, v float64, opts ...metric.AddOption) {
	if i.inst == nil {
		return
	}
	attrs := metric.NewAddConfig(opts).Attributes()
	i.record(ctx, v, &attrs)
}

func (i *float64Inst) Record(ctx context.Context, v float64, opts ...metric.RecordOption) {
	if i.inst == nil {
		return
	}
	attrs := metric.NewRecordConfig(opts).Attributes()
	i.record(ctx, v, &attrs)
}

// Enabled reports whether the instrument was registered; without a metrics
// destination the runtime drops what it records.
func (i *float64Inst) Enabled(context.Context) bool { return i.inst != nil }

func (i *float64Inst) record(ctx context.Context, v float64, attrs *attribute.Set) {
	if span := sampledSpan(ctx); span != nil {
		i.inst.RecordF64(v, encodeAttrs(attrs), span[:])
		spans.Put(span)
		return
	}
	i.inst.RecordF64(v, encodeAttrs(attrs), nil)
}

// uint64Inst is an Encore metric's uint64 counter or gauge, which the
// OpenTelemetry API has no instrument for. A nil inst records nothing.
type uint64Inst struct {
	inst sdkcore.Instrument
}

func (i *uint64Inst) Add(ctx context.Context, v uint64, opts ...metric.AddOption) {
	if i.inst == nil {
		return
	}
	attrs := metric.NewAddConfig(opts).Attributes()
	i.record(ctx, v, &attrs)
}

func (i *uint64Inst) Record(ctx context.Context, v uint64, opts ...metric.RecordOption) {
	if i.inst == nil {
		return
	}
	attrs := metric.NewRecordConfig(opts).Attributes()
	i.record(ctx, v, &attrs)
}

func (i *uint64Inst) record(ctx context.Context, v uint64, attrs *attribute.Set) {
	if span := sampledSpan(ctx); span != nil {
		i.inst.RecordU64(v, encodeAttrs(attrs), span[:])
		spans.Put(span)
		return
	}
	i.inst.RecordU64(v, encodeAttrs(attrs), nil)
}
