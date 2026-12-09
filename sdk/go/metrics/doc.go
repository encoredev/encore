// Package metrics records application metrics—counters, up-down counters,
// gauges, and histograms.
//
// Declare metrics as package-level variables and record measurements wherever
// the events occur. The variable's doc comment becomes the metric's
// description:
//
//	// Orders placed.
//	var orders = metrics.NewCounter[uint64]("orders_placed")
//
//	// How long an order takes to place.
//	var latency = metrics.NewHistogram("order_latency", metrics.HistogramConfig{Unit: "s"})
//
//	orders.Increment(ctx)
//	latency.Record(ctx, time.Since(start).Seconds())
//
// Every recording method accepts a context; measurements recorded inside a
// sampled trace span may be attached as exemplars.
//
// Each declared metric is backed by an OpenTelemetry Metrics instrument
// (go.opentelemetry.io/otel/metric) on the "encore.sdk" meter, created lazily on
// first write. Service-scoped metrics are automatically prefixed with the
// service name (for example, "orders_placed" in service "shop" is exported as
// "shop.orders_placed"). Encore metrics always record through Encore's meter
// provider regardless of the global OpenTelemetry provider. Instruments
// created directly through [MeterProvider] (including observable instruments)
// are exported alongside Encore metrics.
//
//	| Metric        | Description                   | Supported value types  |
//	|---------------|-------------------------------|------------------------|
//	| Counter       | Monotonically increasing sum  | uint64, float64        |
//	| UpDownCounter | Sum that can increase/decrease| int64, float64         |
//	| Gauge         | Point-in-time value           | int64, uint64, float64 |
//	| Histogram     | Distribution of values        | float64                |
//
// Metric config arguments are optional (pass at most one). By default, metrics
// have no unit, histograms use OpenTelemetry's default bucket boundaries, and
// scope defaults to [Service]. Specify units using UCUM conventions
// (https://ucum.org), such as "s", "By", or "{request}". If a metric has no
// doc comment, the config's Description field is used instead.
//
// # Scope
//
// The Scope field controls which services may record to a metric:
//
//   - [Service] (default): owned by the declaring service, which is the only
//     service that may record to it. Names are unique per service and exported
//     as "<service>.<name>".
//   - [Shared]: shared across multiple services under a single app-wide name.
//     Each service that records to it is tracked as a user.
//   - [Global]: app-wide metric that any code—including shared libraries
//     outside services—may record to.
//
// Because Encore analyzes metric declarations statically, Scope must be a
// constant literal in the config struct rather than a variable:
//
//	var revenue = metrics.NewCounter[float64]("revenue", metrics.CounterConfig{Scope: metrics.Shared})
//
// Declare each shared or global metric once in the app. Other packages record
// to it by importing the declaring package, or—across language boundaries or
// when importing is impractical—by binding it by name with [NamedCounter],
// [NamedCounterGroup], etc., which inherit the declaration's unit,
// description, and buckets:
//
//	var served = metrics.NamedCounterGroup[Served, uint64]("greetings.served")
//
// To pass a metric to helper functions or libraries, pass its Ref. Encore
// attributes usage to the service that calls Ref:
//
//	func count(ctx context.Context, c *metrics.Counter[uint64]) { c.Increment(ctx) }
//
//	count(ctx, orders.Ref())
//
// # Labels
//
// Metric groups ([NewCounterGroup], [NewGaugeGroup], etc.) attach structured
// attributes defined by a struct type. Each field becomes a snake_case label:
//
//	type Outcome struct {
//		Method string
//		Status int
//	}
//
//	var requests = metrics.NewCounterGroup[Outcome, uint64]("requests_handled")
//
//	requests.With(Outcome{Method: "GET", Status: 200}).Increment(ctx)
//
// Label fields must be strings, booleans, or integers. Each unique label
// combination creates a separate time series, so keep cardinality low (do not
// use unbounded values such as user IDs). For arbitrary OpenTelemetry
// attributes, use the OpenTelemetry API with [MeterProvider] directly.
//
// # Meter provider
//
// Metrics recorded through [MeterProvider] flow into the Encore runtime's
// telemetry pipeline for aggregation and export. Encore does not overwrite the
// global OpenTelemetry meter provider automatically; pass [MeterProvider] to
// libraries or register it globally:
//
//	otel.SetMeterProvider(metrics.MeterProvider())
//
// Observable instrument callbacks run once per collection cycle. Under
// `encore test`, metrics are recorded locally and not exported.
package metrics
