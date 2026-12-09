use std::sync::Arc;
use std::time::{Duration, SystemTime};

use opentelemetry::KeyValue;

use super::aggregate::*;
use super::aggregator::*;
use super::host::*;
use super::temporality::*;
use super::*;

fn sum<N: Number>(monotonic: bool) -> Aggregator<Sum<N>> {
    Aggregator::new(SumConfig { monotonic })
}

fn at(secs: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
}

/// Each point's value by its attributes, sorted by key.
fn values<T: Clone>(points: &[Point<T>]) -> Vec<(Vec<KeyValue>, T)> {
    let mut values: Vec<_> = points
        .iter()
        .map(|p| {
            let mut attrs = p.attributes.clone();
            attrs.sort_by(|a, b| a.key.cmp(&b.key));
            (attrs, p.value.clone())
        })
        .collect();
    values.sort_by_key(|(attrs, _)| format!("{attrs:?}"));
    values
}

fn kv(k: &'static str, v: i64) -> KeyValue {
    KeyValue::new(k, v)
}

#[test]
fn sums_hold_what_was_measured_since_the_previous_collection() {
    let agg = sum::<u64>(true);
    agg.measure(1, &[kv("a", 1)]);
    agg.measure(2, &[kv("a", 1)]);
    agg.measure(5, &[]);
    let first = agg.collect(at(10));
    assert_eq!(
        values(&first),
        [(vec![kv("a", 1)], 3), (vec![], 5)],
        "series by attribute set"
    );

    agg.measure(4, &[kv("a", 1)]);
    let second = agg.collect(at(20));
    assert_eq!(values(&second), [(vec![kv("a", 1)], 4)]);
    assert_eq!(second[0].start, at(10), "from the previous collection");
    assert_eq!(second[0].time, at(20));
}

#[test]
fn attribute_order_and_repeats_name_one_series() {
    let agg = sum::<i64>(true);
    agg.measure(1, &[kv("a", 1), kv("b", 2)]);
    agg.measure(1, &[kv("b", 2), kv("a", 1)]);
    agg.measure(1, &[kv("a", 0), kv("b", 2), kv("a", 1)]);
    assert_eq!(agg.len(), 1);
    assert_eq!(
        values(&agg.collect(at(1))),
        [(vec![kv("a", 1), kv("b", 2)], 3)]
    );
}

#[test]
fn repeated_keys_find_their_series_under_a_read_lock() {
    let agg = sum::<i64>(true);
    let repeated = [kv("a", 0), kv("b", 2), kv("a", 1)];
    agg.measure(1, &repeated);
    assert!(agg.finds(&[kv("a", 1), kv("b", 2)]));
    assert!(agg.finds(&repeated));
    assert!(!agg.finds(&[kv("a", 0), kv("b", 2), kv("a", 2)]));
}

#[test]
fn idle_series_are_freed() {
    let agg = sum::<f64>(false);
    agg.measure(1.5, &[kv("a", 1)]);
    agg.measure(-0.5, &[kv("a", 1)]);
    agg.measure(2.0, &[kv("a", 2)]);
    let first = agg.collect(at(10));
    assert_eq!(
        values(&first),
        [(vec![kv("a", 1)], 1.0), (vec![kv("a", 2)], 2.0)]
    );

    agg.measure(4.0, &[kv("a", 1)]);
    let second = agg.collect(at(20));
    assert_eq!(values(&second), [(vec![kv("a", 1)], 4.0)]);
    assert_eq!(agg.len(), 1, "a=2 had no measurements, and is freed");

    let third = agg.collect(at(30));
    assert!(third.is_empty());
    assert_eq!(agg.len(), 0);
}

#[test]
fn monotonic_sums_drop_negative_measurements() {
    let counter = sum::<i64>(true);
    counter.measure(3, &[]);
    counter.measure(-1, &[]);
    assert_eq!(counter.collect(at(1))[0].value, 3);

    let up_down = sum::<i64>(false);
    up_down.measure(3, &[]);
    up_down.measure(-5, &[]);
    assert_eq!(up_down.collect(at(1))[0].value, -2);
}

#[test]
fn sums_drop_non_finite_measurements() {
    for monotonic in [true, false] {
        let agg = sum::<f64>(monotonic);
        for m in [1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 2.0] {
            agg.measure(m, &[]);
        }
        assert_eq!(agg.collect(at(1))[0].value, 3.0, "monotonic: {monotonic}");
    }

    let observed = Aggregator::<PrecomputedSum<f64>>::new(SumConfig { monotonic: true });
    observed.measure(5.0, &[]);
    observed.measure(f64::NAN, &[]);
    assert_eq!(observed.collect(at(1))[0].value, 5.0);
    observed.measure(f64::INFINITY, &[]);
    observed.measure(7.0, &[]);
    assert_eq!(observed.collect(at(2))[0].value, 2.0);
}

#[test]
fn gauges_keep_the_last_value() {
    let agg = Aggregator::<LastValue<i64>>::new(());
    agg.measure(3, &[kv("a", 1)]);
    agg.measure(-7, &[kv("a", 1)]);
    assert_eq!(values(&agg.collect(at(1))), [(vec![kv("a", 1)], -7)]);
    assert!(agg.collect(at(2)).is_empty(), "not measured since");
}

#[test]
fn histograms_count_into_upper_inclusive_buckets() {
    let config = HistogramConfig::new(&[0.0, 10.0, 100.0]).unwrap();
    let agg = Aggregator::<Histogram>::new(config);
    for m in [-1.0, 0.0, 5.0, 10.0, 10.5, 1000.0, f64::NAN, f64::INFINITY] {
        agg.measure(m, &[]);
    }
    let points = agg.collect(at(1));
    let h = &points[0].value;
    assert_eq!(h.counts, [2, 2, 1, 1]);
    assert_eq!(h.count, 6, "non-finite measurements dropped");
    assert_eq!(h.sum, 1024.5);
    assert_eq!((h.min, h.max), (-1.0, 1000.0));
    assert_eq!(&h.boundaries[..], [0.0, 10.0, 100.0]);

    agg.measure(50.0, &[]);
    let h = &agg.collect(at(2))[0].value;
    assert_eq!(h.counts, [0, 0, 1, 0], "reset");
    assert_eq!((h.count, h.sum, h.min, h.max), (1, 50.0, 50.0, 50.0));
}

#[test]
fn histograms_default_to_the_spec_boundaries() {
    let agg = Aggregator::<Histogram>::new(HistogramConfig::default());
    agg.measure(7.0, &[]);
    agg.measure(20_000.0, &[]);
    let h = &agg.collect(at(1))[0].value;
    assert_eq!(&h.boundaries[..], DEFAULT_BOUNDARIES);
    assert_eq!(h.counts.len(), 16);
    assert_eq!((h.counts[2], h.counts[15]), (1, 1));
}

#[test]
fn histogram_boundaries_must_be_finite_and_increasing() {
    assert!(HistogramConfig::new(&[]).is_some());
    assert!(HistogramConfig::new(&[1.0, 1.0]).is_none());
    assert!(HistogramConfig::new(&[2.0, 1.0]).is_none());
    assert!(HistogramConfig::new(&[1.0, f64::INFINITY]).is_none());
    assert!(HistogramConfig::new(&[f64::NAN]).is_none());
}

#[test]
fn beyond_the_limit_measurements_go_to_the_overflow_series() {
    let agg = Aggregator::<Sum<u64>>::with_limit(SumConfig { monotonic: true }, 4);
    for i in 0..10 {
        agg.measure(1, &[kv("i", i)]);
    }
    agg.measure(1, &[kv("i", 0)]);
    let overflow = vec![KeyValue::new(OVERFLOW_ATTRIBUTE, true)];
    assert_eq!(
        values(&agg.collect(at(1))),
        [
            (vec![kv("i", 0)], 2),
            (vec![kv("i", 1)], 1),
            (vec![kv("i", 2)], 1),
            (vec![kv("i", 3)], 1),
            (overflow, 6),
        ],
        "the limit does not count the overflow series"
    );
    assert_eq!(agg.len(), 5);
}

#[test]
fn a_series_attributed_as_the_overflow_series_is_kept_apart_from_it() {
    let agg = Aggregator::<Sum<u64>>::with_limit(SumConfig { monotonic: true }, 1);
    let overflow = vec![KeyValue::new(OVERFLOW_ATTRIBUTE, true)];
    agg.measure(5, &overflow);
    agg.measure(1, &[kv("i", 0)]);
    agg.measure(1, &[kv("i", 1)]);
    agg.measure_encoded(1, br#"{"i":2}"#, None).unwrap();
    let mut values: Vec<_> = values(&agg.collect(at(1)))
        .into_iter()
        .map(|(attrs, v)| {
            assert_eq!(attrs, overflow);
            v
        })
        .collect();
    values.sort();
    assert_eq!(values, [3, 5], "overflowed, measured");
}

#[test]
fn the_overflow_series_is_kept_apart_from_a_series_attributed_as_it() {
    let agg = Aggregator::<Sum<u64>>::with_limit(SumConfig { monotonic: true }, 1);
    let overflow = vec![KeyValue::new(OVERFLOW_ATTRIBUTE, true)];
    agg.measure(1, &[kv("i", 0)]);
    agg.measure(1, &[kv("i", 1)]);
    agg.collect(at(1));
    agg.measure(1, &[kv("i", 2)]);
    assert_eq!(values(&agg.collect(at(2))), [(overflow.clone(), 1)]);
    agg.measure(5, &overflow);
    agg.measure_encoded(5, br#"{"otel.metric.overflow":true}"#, None)
        .unwrap();
    agg.measure(1, &[kv("i", 3)]);
    let mut values: Vec<_> = values(&agg.collect(at(3)))
        .into_iter()
        .map(|(attrs, v)| {
            assert_eq!(attrs, overflow);
            v
        })
        .collect();
    values.sort();
    assert_eq!(values, [1, 10], "overflowed, measured");
}

#[test]
fn idle_series_free_room_under_the_limit() {
    let agg = Aggregator::<Sum<u64>>::with_limit(SumConfig { monotonic: true }, 1);
    agg.measure(1, &[kv("i", 0)]);
    agg.measure(1, &[kv("i", 1)]);
    let overflow = vec![KeyValue::new(OVERFLOW_ATTRIBUTE, true)];
    assert_eq!(
        values(&agg.collect(at(1))),
        [(vec![kv("i", 0)], 1), (overflow, 1)]
    );

    agg.collect(at(2));
    assert_eq!(agg.len(), 0);
    agg.measure(1, &[kv("i", 1)]);
    assert_eq!(values(&agg.collect(at(3))), [(vec![kv("i", 1)], 1)]);
}

#[test]
fn concurrent_measurements_all_count() {
    let agg = Arc::new(sum::<u64>(true));
    let threads: Vec<_> = (0..8)
        .map(|t| {
            let agg = agg.clone();
            std::thread::spawn(move || {
                for i in 0..10_000 {
                    agg.measure(1, &[kv("series", i % 50), kv("thread", t % 2)]);
                }
            })
        })
        .collect();
    let mut total = 0;
    let mut collections = 0;
    while threads.iter().any(|t| !t.is_finished()) {
        total += agg
            .collect(SystemTime::now())
            .iter()
            .map(|p| p.value)
            .sum::<u64>();
        collections += 1;
    }
    for t in threads {
        t.join().unwrap();
    }
    total += agg
        .collect(SystemTime::now())
        .iter()
        .map(|p| p.value)
        .sum::<u64>();
    assert_eq!(total, 80_000, "over {collections} collections");
}

#[test]
fn precomputed_series_missed_for_a_collection_keep_their_totals() {
    let agg = Aggregator::<PrecomputedSum<u64>>::new(SumConfig { monotonic: true });
    agg.measure(10, &[kv("a", 1)]);
    agg.collect(at(10));
    assert!(agg.collect(at(20)).is_empty(), "not observed");
    agg.measure(15, &[kv("a", 1)]);
    let points = agg.collect(at(30));
    assert_eq!(values(&points), [(vec![kv("a", 1)], 5)]);
    assert_eq!(points[0].start, at(10), "since its last point");
    agg.measure(16, &[kv("a", 1)]);
    assert_eq!(agg.collect(at(40))[0].start, at(30));
}

#[test]
fn precomputed_series_kept_unobserved_are_bounded_by_the_limit() {
    let agg = Aggregator::<PrecomputedSum<u64>>::with_limit(SumConfig { monotonic: true }, 1);
    agg.measure(10, &[kv("a", 1)]);
    agg.collect(at(1));
    agg.collect(at(2));
    agg.measure(20, &[kv("a", 2)]);
    assert_eq!(
        values(&agg.collect(at(3))),
        [(vec![kv("a", 2)], 20)],
        "a series kept unobserved leaves room under the limit"
    );
    agg.collect(at(4));
    assert_eq!(agg.len(), 1, "one kept unobserved: a=1");
    agg.measure(15, &[kv("a", 1)]);
    agg.measure(25, &[kv("a", 2)]);
    let overflow = vec![KeyValue::new(OVERFLOW_ATTRIBUTE, true)];
    assert_eq!(
        values(&agg.collect(at(5))),
        [(vec![kv("a", 1)], 5), (overflow, 25)],
        "a=1 goes on from its total, a=2 was not kept"
    );
}

#[test]
fn a_monotonic_precomputed_sum_restarts_when_its_total_drops() {
    let counter = Aggregator::<PrecomputedSum<f64>>::new(SumConfig { monotonic: true });
    counter.measure(10.0, &[]);
    counter.collect(at(1));
    counter.measure(15.0, &[]);
    assert_eq!(counter.collect(at(2))[0].value, 5.0);
    counter.measure(4.0, &[]);
    let restarted = &counter.collect(at(3))[0];
    assert_eq!(restarted.value, 4.0, "the new total");
    assert!(restarted.start > at(2), "a new start: {restarted:?}");
    counter.measure(6.0, &[]);
    let next = &counter.collect(at(4))[0];
    assert_eq!((next.value, next.start), (2.0, at(3)));

    let up_down = Aggregator::<PrecomputedSum<f64>>::new(SumConfig { monotonic: false });
    up_down.measure(10.0, &[]);
    up_down.collect(at(1));
    up_down.measure(4.0, &[]);
    let point = &up_down.collect(at(2))[0];
    assert_eq!((point.value, point.start), (-6.0, at(1)));
}

#[test]
fn precomputed_sums_report_the_changes_of_totals() {
    let counter = Aggregator::<PrecomputedSum<u64>>::new(SumConfig { monotonic: true });
    for (total, change) in [(10, 10), (15, 5), (15, 0), (4, 4)] {
        counter.measure(total, &[]);
        assert_eq!(counter.collect(at(1))[0].value, change, "a drop restarts");
    }
    assert!(counter.collect(at(2)).is_empty(), "not observed");

    let up_down = Aggregator::<PrecomputedSum<i64>>::new(SumConfig { monotonic: false });
    up_down.measure(10, &[]);
    up_down.measure(-3, &[]);
    assert_eq!(up_down.collect(at(1))[0].value, -3, "the last observation");
    up_down.measure(-5, &[]);
    assert_eq!(up_down.collect(at(2))[0].value, -2);
}

mod provider {
    use std::sync::atomic::{AtomicU64, Ordering};

    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry::InstrumentationScope;

    use super::*;

    fn metric<'a>(scopes: &'a [ScopeMetrics], name: &str) -> &'a Metric {
        let mut found = scopes
            .iter()
            .flat_map(|s| &s.metrics)
            .filter(|m| m.name == name);
        let metric = found.next().unwrap_or_else(|| panic!("no metric {name:?}"));
        assert!(found.next().is_none(), "more than one metric {name:?}");
        metric
    }

    fn sum_values(metric: &Metric) -> Vec<NumberValue> {
        match &metric.data {
            Data::Sum { points, .. } | Data::Gauge { points } => {
                points.iter().map(|p| p.value).collect()
            }
            other => panic!("not a sum or gauge: {other:?}"),
        }
    }

    #[test]
    fn every_synchronous_instrument_records() {
        let provider = MeterProvider::new();
        let meter = provider.meter("m");
        meter.u64_counter("c.u64").build().add(2, &[]);
        meter.f64_counter("c.f64").build().add(0.5, &[]);
        meter.f64_counter("c.f64.neg").build().add(-1.0, &[]);
        meter.i64_up_down_counter("ud.i64").build().add(-3, &[]);
        meter.f64_up_down_counter("ud.f64").build().add(-0.5, &[]);
        meter.u64_gauge("g.u64").build().record(7, &[]);
        meter.i64_gauge("g.i64").build().record(-7, &[]);
        meter.f64_gauge("g.f64").build().record(1.5, &[]);
        meter
            .f64_histogram("h.f64")
            .with_boundaries(vec![1.0, 2.0])
            .build()
            .record(1.5, &[]);
        meter.u64_histogram("h.u64").build().record(3, &[]);

        let scopes = provider.collect();
        assert_eq!(scopes.len(), 1);
        assert_eq!(scopes[0].scope.name(), "m");
        use NumberValue::*;
        assert_eq!(sum_values(metric(&scopes, "c.u64")), [U64(2)]);
        assert_eq!(sum_values(metric(&scopes, "c.f64")), [F64(0.5)]);
        let names: Vec<_> = scopes[0].metrics.iter().map(|m| &m.name).collect();
        assert!(
            !names.contains(&&"c.f64.neg".into()),
            "a counter drops negative values"
        );
        assert_eq!(sum_values(metric(&scopes, "ud.i64")), [I64(-3)]);
        assert_eq!(sum_values(metric(&scopes, "ud.f64")), [F64(-0.5)]);
        assert_eq!(sum_values(metric(&scopes, "g.u64")), [U64(7)]);
        assert_eq!(sum_values(metric(&scopes, "g.i64")), [I64(-7)]);
        assert_eq!(sum_values(metric(&scopes, "g.f64")), [F64(1.5)]);
        assert!(matches!(
            metric(&scopes, "c.u64").data,
            Data::Sum {
                monotonic: true,
                temporality: Temporality::Delta,
                ..
            }
        ));
        assert!(matches!(
            metric(&scopes, "ud.i64").data,
            Data::Sum {
                monotonic: false,
                ..
            }
        ));
        let Data::Histogram { points, .. } = &metric(&scopes, "h.f64").data else {
            panic!("not a histogram");
        };
        assert_eq!(points[0].value.counts, [0, 1, 0], "advisory boundaries");
        let Data::Histogram { points, .. } = &metric(&scopes, "h.u64").data else {
            panic!("not a histogram");
        };
        assert_eq!(&points[0].value.boundaries[..], DEFAULT_BOUNDARIES);
        assert_eq!(points[0].value.sum, 3.0);
    }

    #[test]
    fn instruments_of_the_meter_encore_take_their_declaration() {
        use super::super::Declared;
        let provider = MeterProvider::new();
        provider.declare([(
            "latency".to_string(),
            Declared {
                unit: "s".into(),
                description: "How long it took.".into(),
                boundaries: Some(vec![1.0, 2.0]),
            },
        )]);
        provider
            .meter("encore")
            .f64_histogram("latency")
            .build()
            .record(1.5, &[]);
        provider
            .meter("other")
            .f64_histogram("latency")
            .build()
            .record(1.5, &[]);

        let scopes = provider.collect();
        let of = |scope: &str| {
            let scope = scopes.iter().find(|s| s.scope.name() == scope).unwrap();
            let m = &scope.metrics[0];
            let Data::Histogram { points, .. } = &m.data else {
                panic!("not a histogram");
            };
            (
                m.unit.to_string(),
                m.description.to_string(),
                points[0].value.counts.clone(),
            )
        };
        assert_eq!(
            of("encore"),
            (
                "s".to_string(),
                "How long it took.".to_string(),
                vec![0, 1, 0]
            )
        );
        let (unit, _, counts) = of("other");
        assert_eq!(
            (unit.as_str(), counts.len()),
            ("", DEFAULT_BOUNDARIES.len() + 1)
        );
    }

    #[test]
    fn observable_instruments_run_their_callbacks_at_each_collection() {
        let provider = MeterProvider::new();
        let meter = provider.meter("m");
        let total = Arc::new(AtomicU64::new(0));
        let observed = total.clone();
        meter
            .u64_observable_counter("oc")
            .with_callback(move |o| o.observe(observed.load(Ordering::Relaxed), &[]))
            .build();
        meter
            .f64_observable_up_down_counter("oud")
            .with_callback(|o| o.observe(-2.0, &[kv("a", 1)]))
            .build();
        meter
            .i64_observable_up_down_counter("oud.i64")
            .with_callback(|o| o.observe(5, &[]))
            .build();
        meter
            .f64_observable_counter("oc.f64")
            .with_callback(|o| o.observe(1.5, &[]))
            .build();
        meter
            .u64_observable_gauge("og.u64")
            .with_callback(|o| o.observe(9, &[]))
            .build();
        meter
            .i64_observable_gauge("og.i64")
            .with_callback(|o| o.observe(-9, &[]))
            .build();
        let gauge = Arc::new(AtomicU64::new(0));
        let runs = gauge.clone();
        meter
            .f64_observable_gauge("og")
            .with_callback(move |o| {
                // Observed every other collection.
                if runs.fetch_add(1, Ordering::Relaxed).is_multiple_of(2) {
                    o.observe(0.25, &[]);
                }
            })
            .build();

        use NumberValue::*;
        total.store(10, Ordering::Relaxed);
        let scopes = provider.collect();
        assert_eq!(sum_values(metric(&scopes, "oc")), [U64(10)]);
        assert_eq!(sum_values(metric(&scopes, "oud")), [F64(-2.0)]);
        assert_eq!(sum_values(metric(&scopes, "oud.i64")), [I64(5)]);
        assert_eq!(sum_values(metric(&scopes, "oc.f64")), [F64(1.5)]);
        assert_eq!(sum_values(metric(&scopes, "og.u64")), [U64(9)]);
        assert_eq!(sum_values(metric(&scopes, "og.i64")), [I64(-9)]);
        assert_eq!(sum_values(metric(&scopes, "og")), [F64(0.25)]);

        total.store(25, Ordering::Relaxed);
        let scopes = provider.collect();
        assert_eq!(sum_values(metric(&scopes, "oc")), [U64(15)], "delta");
        assert_eq!(sum_values(metric(&scopes, "oud")), [F64(0.0)]);
        let names: Vec<_> = scopes[0].metrics.iter().map(|m| &m.name).collect();
        assert!(!names.contains(&&"og".into()), "not observed this time");
    }

    #[test]
    fn collections_hold_deltas() {
        let provider = MeterProvider::new();
        let meter = provider.meter("m");
        let counter = meter.u64_counter("c").build();
        let histogram = meter.f64_histogram("h").build();
        counter.add(1, &[]);
        histogram.record(1.0, &[]);
        let first = provider.collect();
        counter.add(2, &[]);
        let second = provider.collect();
        assert_eq!(sum_values(metric(&second, "c")), [NumberValue::U64(2)]);
        let names: Vec<_> = second[0].metrics.iter().map(|m| &m.name).collect();
        assert!(!names.contains(&&"h".into()), "not measured since");
        let points = |s: &[ScopeMetrics]| match &metric(s, "c").data {
            Data::Sum {
                points,
                temporality: Temporality::Delta,
                ..
            } => (points[0].start, points[0].time),
            other => panic!("{other:?}"),
        };
        assert_eq!(points(&second).0, points(&first).1, "from the previous");
        assert!(provider.collect().is_empty());
    }

    #[test]
    fn a_panicking_callback_spares_the_others() {
        let provider = MeterProvider::new();
        let meter = provider.meter("m");
        meter
            .u64_observable_gauge("bad")
            .with_callback(|_| panic!("callback"))
            .build();
        meter
            .u64_observable_gauge("good")
            .with_callback(|o| o.observe(1, &[]))
            .build();
        let scopes = provider.collect();
        assert_eq!(sum_values(metric(&scopes, "good")), [NumberValue::U64(1)]);
    }

    #[test]
    fn meters_are_per_scope() {
        let provider = MeterProvider::new();
        let scope = InstrumentationScope::builder("lib")
            .with_version("1.2")
            .with_schema_url("https://opentelemetry.io/schemas/1.30.0")
            .with_attributes([KeyValue::new("k", "v")])
            .build();
        provider
            .meter_with_scope(scope.clone())
            .u64_counter("c")
            .build()
            .add(1, &[]);
        provider
            .meter_with_scope(scope.clone())
            .u64_counter("c")
            .build()
            .add(1, &[]);
        provider.meter("other").u64_counter("c").build().add(5, &[]);
        provider.meter("idle").u64_counter("c").build();

        let scopes = provider.collect();
        assert_eq!(scopes.len(), 2, "a meter without points is left out");
        assert_eq!(scopes[0].scope, scope);
        assert_eq!(sum_values(&scopes[0].metrics[0]), [NumberValue::U64(2)]);
        assert_eq!(scopes[1].scope.name(), "other");
        assert_eq!(sum_values(&scopes[1].metrics[0]), [NumberValue::U64(5)]);
    }

    #[test]
    fn identical_registrations_share_an_instrument() {
        let provider = MeterProvider::new();
        let meter = provider.meter("m");
        meter
            .u64_counter("requests")
            .with_unit("1")
            .build()
            .add(1, &[]);
        meter
            .u64_counter("Requests")
            .with_unit("1")
            .build()
            .add(2, &[]);
        let scopes = provider.collect();
        assert_eq!(
            sum_values(metric(&scopes, "requests")),
            [NumberValue::U64(3)]
        );
    }

    #[test]
    fn conflicting_registrations_are_both_kept() {
        let provider = MeterProvider::new();
        let meter = provider.meter("m");
        meter.u64_counter("x").with_unit("ms").build().add(1, &[]);
        meter.u64_counter("x").with_unit("s").build().add(2, &[]);
        meter.f64_histogram("x").build().record(3.0, &[]);
        let scopes = provider.collect();
        let units: Vec<_> = scopes[0]
            .metrics
            .iter()
            .map(|m| (m.name.as_ref(), m.unit.as_ref()))
            .collect();
        assert_eq!(units, [("x", "ms"), ("x", "s"), ("x", "")]);
    }

    #[test]
    fn invalid_instruments_record_nothing() {
        let provider = MeterProvider::new();
        let meter = provider.meter("m");
        for name in ["", "1x", "a b", "é", &"a".repeat(256)] {
            meter.u64_counter(name.to_string()).build().add(1, &[]);
            meter
                .u64_observable_gauge(name.to_string())
                .with_callback(|o| o.observe(1, &[]))
                .build();
        }
        meter
            .u64_counter("bad.unit")
            .with_unit("é")
            .build()
            .add(1, &[]);
        meter
            .f64_histogram("h")
            .with_unit("x".repeat(64))
            .build()
            .record(1.0, &[]);
        meter.u64_counter("ok_/.-1").build().add(1, &[]);
        meter.u64_counter("a".repeat(255)).build().add(1, &[]);
        let scopes = provider.collect();
        let names: Vec<_> = scopes[0].metrics.iter().map(|m| m.name.len()).collect();
        assert_eq!(names, [7, 255]);
    }

    #[test]
    fn invalid_advisory_boundaries_fall_back_to_the_defaults() {
        let provider = MeterProvider::new();
        provider
            .meter("m")
            .f64_histogram("h")
            .with_boundaries(vec![2.0, 1.0])
            .build()
            .record(1.0, &[]);
        let Data::Histogram { points, .. } = &provider.collect()[0].metrics[0].data else {
            panic!("not a histogram");
        };
        assert_eq!(&points[0].value.boundaries[..], DEFAULT_BOUNDARIES);
    }
}

mod exemplars {
    use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId};
    use opentelemetry::Context;

    use super::*;

    fn span(id: u64, flags: TraceFlags) -> SpanContext {
        SpanContext::new(
            TraceId::from(id as u128),
            SpanId::from(id),
            flags,
            false,
            Default::default(),
        )
    }

    /// Runs `f` with `span` current.
    fn in_span<T>(span: SpanContext, f: impl FnOnce() -> T) -> T {
        let _guard = Context::new().with_remote_span_context(span).attach();
        f()
    }

    fn ids(e: &Exemplar) -> (TraceId, SpanId) {
        (e.trace_id, e.span_id)
    }

    #[test]
    fn only_measurements_in_sampled_spans_become_exemplars() {
        let agg = sum::<u64>(true);
        agg.measure(1, &[]);
        in_span(span(1, TraceFlags::NOT_SAMPLED), || agg.measure(2, &[]));
        assert!(agg.collect(at(1))[0].exemplars.is_empty());

        in_span(span(3, TraceFlags::SAMPLED), || {
            agg.measure(3, &[kv("a", 1)])
        });
        let points = agg.collect(at(2));
        let e = &points[0].exemplars[..];
        assert_eq!(e.len(), 1);
        assert_eq!(ids(&e[0]), (TraceId::from(3), SpanId::from(3)));
        assert_eq!(e[0].value, NumberValue::U64(3));
        assert!(e[0].filtered_attributes.is_empty(), "all in the series");

        agg.measure(4, &[kv("a", 1)]);
        assert!(
            agg.collect(at(3))[0].exemplars.is_empty(),
            "a collection resets them"
        );
    }

    #[test]
    fn a_sum_samples_one_of_its_measurements() {
        let agg = sum::<f64>(true);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            for i in 1..=10 {
                in_span(span(i, TraceFlags::SAMPLED), || agg.measure(i as f64, &[]));
            }
            let points = agg.collect(at(1));
            assert_eq!(points[0].exemplars.len(), 1);
            seen.insert(points[0].exemplars[0].span_id);
        }
        assert!(seen.len() > 5, "sampled uniformly, not last: {seen:?}");
    }

    #[test]
    fn histograms_keep_the_last_exemplar_of_each_bucket() {
        let config = HistogramConfig::new(&[10.0, 100.0]).unwrap();
        let agg = Aggregator::<Histogram>::new(config);
        for (i, m) in [(1, 1.0), (2, 5.0), (3, 50.0), (4, 500.0), (5, 600.0)] {
            in_span(span(i, TraceFlags::SAMPLED), || agg.measure(m, &[]));
        }
        let points = agg.collect(at(1));
        let exemplars: Vec<_> = points[0]
            .exemplars
            .iter()
            .map(|e| (e.span_id, e.value))
            .collect();
        assert_eq!(
            exemplars,
            [
                (SpanId::from(2), NumberValue::F64(5.0)),
                (SpanId::from(3), NumberValue::F64(50.0)),
                (SpanId::from(5), NumberValue::F64(600.0)),
            ]
        );
    }

    #[test]
    fn overflow_exemplars_keep_the_attributes_their_series_drops() {
        let agg = Aggregator::<Sum<u64>>::with_limit(SumConfig { monotonic: true }, 0);
        in_span(span(1, TraceFlags::SAMPLED), || {
            agg.measure(1, &[kv("a", 1)])
        });
        let points = agg.collect(at(1));
        assert_eq!(
            points[0].attributes,
            [KeyValue::new(OVERFLOW_ATTRIBUTE, true)]
        );
        assert_eq!(points[0].exemplars[0].filtered_attributes, [kv("a", 1)]);
    }
}

mod export {
    use std::time::Duration;

    use crate::otlp::metrics::v1::{exemplar, metric, number_data_point, AggregationTemporality};
    use encore_runtimecfg::pb;
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId};
    use opentelemetry::Context;

    use super::*;
    use crate::encode::metrics_export_request;
    use crate::{CollectingExporter, Resource};

    #[test]
    fn the_metrics_config_configures_the_export() {
        let destination = pb::MetricsProvider {
            collection_interval: Some(Duration::from_secs(5).try_into().unwrap()),
            ..Default::default()
        };
        let config = MetricsConfig::default();
        assert_eq!(config.interval(&destination), Duration::from_secs(5));
        assert_eq!(config.temporality, None);
        assert_eq!(MetricsConfig::default().interval, Duration::from_secs(60));
    }

    #[test]
    fn each_destination_takes_its_interval_unless_overridden() {
        let destination = |seconds| pb::MetricsProvider {
            collection_interval: Some(Duration::from_secs(seconds).try_into().unwrap()),
            ..Default::default()
        };
        let config = MetricsConfig::default();
        assert_eq!(config.interval(&destination(5)), Duration::from_secs(5));
        assert_eq!(config.interval(&destination(17)), Duration::from_secs(17));
        assert_eq!(config.interval(&destination(0)), Duration::from_secs(60));
        let overridden =
            config.with_env(|key| (key == "OTEL_METRIC_EXPORT_INTERVAL").then(|| "3000".into()));
        assert_eq!(overridden.interval(&destination(5)), Duration::from_secs(3));
        assert_eq!(
            overridden.interval(&destination(17)),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn each_destination_takes_its_temporality_unless_overridden() {
        use pb::metrics_provider::Temporality as T;
        let destination = |t: T| pb::MetricsProvider {
            temporality: t.into(),
            ..Default::default()
        };
        let config = MetricsConfig::default();
        let (cumulative, delta) = (
            TemporalityPreference::Cumulative,
            TemporalityPreference::Delta,
        );
        assert_eq!(config.temporality(&destination(T::Unspecified)), cumulative);
        assert_eq!(config.temporality(&destination(T::Cumulative)), cumulative);
        assert_eq!(config.temporality(&destination(T::Delta)), delta);
        let config = config.with_env(|k| {
            (k == "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE").then(|| "delta".into())
        });
        assert_eq!(config.temporality(&destination(T::Unspecified)), delta);
        assert_eq!(config.temporality(&destination(T::Cumulative)), delta);
    }

    /// Keep config readers' first callsite registration out of other tests.
    fn isolated_config_test(test: &str) -> bool {
        const CHILD: &str = "ENCORE_METRICS_CONFIG_TEST";
        if std::env::var(CHILD).as_deref() == Ok(test) {
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(CHILD, test)
            .output()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "{test}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        false
    }

    #[test]
    fn variables_override_the_destination() {
        if !isolated_config_test("metrics::tests::export::variables_override_the_destination") {
            return;
        }
        destination_overrides();
    }

    fn destination_overrides() {
        let with = |vars: &[(&str, &str)]| {
            MetricsConfig::default().with_env(|k| {
                vars.iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| v.to_string())
            })
        };
        assert_eq!(with(&[]), MetricsConfig::default());
        let config = with(&[
            ("OTEL_METRIC_EXPORT_INTERVAL", "1500"),
            ("OTEL_METRIC_EXPORT_TIMEOUT", "250"),
            (
                "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE",
                " Delta ",
            ),
        ]);
        assert_eq!(config.interval, Duration::from_millis(1500));
        assert_eq!(config.export_timeout, Duration::from_millis(250));
        assert_eq!(config.temporality, Some(TemporalityPreference::Delta));
        let pref = |v| with(&[("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE", v)]);
        assert_eq!(
            pref("CUMULATIVE").temporality,
            Some(TemporalityPreference::Cumulative)
        );
        assert_eq!(pref("lowmemory"), MetricsConfig::default(), "unsupported");
        assert_eq!(pref("other"), MetricsConfig::default());
        let ignored = with(&[
            ("OTEL_METRIC_EXPORT_INTERVAL", "0"),
            ("OTEL_METRIC_EXPORT_TIMEOUT", "soon"),
        ]);
        assert_eq!(ignored, MetricsConfig::default());
    }

    /// The warnings logged on this thread while running `f`.
    fn warnings<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
        use crate::console::{ConsoleWriter, Encoder};
        use tracing_subscriber::layer::SubscriberExt as _;
        let logged = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = logged.clone();
        let writer = std::sync::Arc::new(ConsoleWriter::new(Encoder::Json));
        writer.attach(move |record| sink.lock().unwrap().push(record.body.unwrap()));
        let subscriber = tracing_subscriber::registry()
            .with(crate::console::tracing::Layer::new(writer));
        // Keep off-thread registration on tracing-core's multi-dispatcher path.
        let _other = tracing::Dispatch::new(tracing_subscriber::registry());
        let out = tracing::subscriber::with_default(subscriber, f);
        let lines = std::mem::take(&mut *logged.lock().unwrap());
        (out, lines)
    }

    #[test]
    fn unsupported_variables_are_ignored_with_a_warning() {
        if !isolated_config_test("metrics::tests::export::unsupported_variables_are_ignored_with_a_warning") {
            return;
        }
        let delta = MetricsConfig {
            temporality: Some(TemporalityPreference::Delta),
            ..MetricsConfig::default()
        };
        let (config, logged) = warnings(|| {
            // A competing reader encounters the warning callsites first.
            std::thread::spawn(destination_overrides).join().unwrap();
            delta.with_env(|k| {
                [
                    (
                        "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE",
                        "lowmemory",
                    ),
                    ("OTEL_METRIC_EXPORT_INTERVAL", "soon"),
                    ("OTEL_METRIC_EXPORT_TIMEOUT", "0"),
                ]
                .iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| v.to_string())
            })
        });
        assert_eq!(config, delta);
        let named = |var: &str, value: &str| {
            logged
                .iter()
                .any(|w| w.contains(var) && w.contains(&format!("{value:?}")))
        };
        assert!(
            named(
                "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE",
                "lowmemory"
            ),
            "{logged:?}"
        );
        assert!(
            logged
                .iter()
                .any(|w| w.contains("cumulative") && w.contains("delta")),
            "{logged:?}"
        );
        assert!(named("OTEL_METRIC_EXPORT_INTERVAL", "soon"), "{logged:?}");
        assert!(named("OTEL_METRIC_EXPORT_TIMEOUT", "0"), "{logged:?}");
    }

    #[test]
    fn collections_encode_as_otlp() {
        let provider = MeterProvider::new();
        let meter = provider.meter("m");
        let span = SpanContext::new(
            TraceId::from(7u128),
            SpanId::from(9u64),
            TraceFlags::SAMPLED,
            false,
            Default::default(),
        );
        {
            let _guard = Context::new().with_remote_span_context(span).attach();
            meter.u64_counter("c").build().add(u64::MAX, &[kv("a", 1)]);
        }
        meter.f64_gauge("g").build().record(0.5, &[]);
        meter.f64_histogram("h").build().record(-3.0, &[]);
        let request = metrics_export_request(&Resource::default(), provider.collect());

        let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
        let Some(metric::Data::Sum(sum)) = &metrics[0].data else {
            panic!("not a sum");
        };
        assert_eq!(
            sum.aggregation_temporality,
            AggregationTemporality::Delta as i32
        );
        assert!(sum.is_monotonic);
        let p = &sum.data_points[0];
        assert_eq!(
            p.value,
            Some(number_data_point::Value::AsInt(i64::MAX)),
            "saturated"
        );
        assert_eq!(p.exemplars[0].trace_id, TraceId::from(7u128).to_bytes());
        assert_eq!(p.exemplars[0].span_id, SpanId::from(9u64).to_bytes());
        assert_eq!(p.exemplars[0].value, Some(exemplar::Value::AsInt(i64::MAX)));
        let Some(metric::Data::Gauge(gauge)) = &metrics[1].data else {
            panic!("not a gauge");
        };
        assert_eq!(
            gauge.data_points[0].value,
            Some(number_data_point::Value::AsDouble(0.5))
        );
        let Some(metric::Data::Histogram(h)) = &metrics[2].data else {
            panic!("not a histogram");
        };
        assert_eq!(
            h.aggregation_temporality,
            AggregationTemporality::Delta as i32
        );
        let p = &h.data_points[0];
        assert_eq!(
            (p.count, p.sum, p.min, p.max),
            (1, Some(-3.0), Some(-3.0), Some(-3.0))
        );
        assert_eq!(p.explicit_bounds, DEFAULT_BOUNDARIES);
        assert_eq!(p.bucket_counts[0], 1);
    }

    #[tokio::test(start_paused = true)]
    async fn collects_every_interval_and_once_more_at_shutdown() {
        let exporter = Arc::new(CollectingExporter::default());
        let provider = MeterProvider::start(
            MetricsConfig {
                interval: Duration::from_secs(10),
                ..Default::default()
            },
            Resource::default(),
            exporter.clone(),
            &tokio::runtime::Handle::current(),
        );
        let counter = provider.meter("m").u64_counter("c").build();
        counter.add(1, &[]);
        tokio::time::sleep(Duration::from_secs(9)).await;
        assert!(exporter.metrics().is_empty());
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(exporter.metrics().len(), 1);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(exporter.metrics().len(), 2, "cumulative: every interval");
        provider.shutdown().await;
        assert_eq!(exporter.metrics().len(), 3, "and at shutdown");
        provider.shutdown().await;
        assert_eq!(exporter.metrics().len(), 3);
    }
}

mod temporality {
    use std::sync::atomic::{AtomicU64, Ordering};

    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId};
    use opentelemetry::Context;

    use super::*;

    fn metric<'a>(scopes: &'a [ScopeMetrics], name: &str) -> Option<&'a Metric> {
        scopes
            .iter()
            .flat_map(|s| &s.metrics)
            .find(|m| m.name == name)
    }

    /// A sum's or gauge's values by attributes.
    fn numbers(scopes: &[ScopeMetrics], name: &str) -> Vec<(Vec<KeyValue>, NumberValue)> {
        match metric(scopes, name).map(|m| &m.data) {
            Some(Data::Sum { points, .. } | Data::Gauge { points }) => values(points),
            Some(other) => panic!("not a sum or gauge: {other:?}"),
            None => Vec::new(),
        }
    }

    fn total(scopes: &[ScopeMetrics], name: &str) -> Option<NumberValue> {
        numbers(scopes, name).first().map(|(_, v)| *v)
    }

    #[test]
    fn readers_accumulate_intermediate_collections_and_reset_only_deltas() {
        let provider = MeterProvider::new();
        let meter = provider.meter("m");
        let counter = meter.u64_counter("c").build();
        let updown = meter.i64_up_down_counter("u").build();
        let histogram = meter.f64_histogram("h").build();
        let gauge = meter.u64_gauge("g").build();
        let mut delta = Converter::new(TemporalityPreference::Delta);
        let mut cumulative = Converter::new(TemporalityPreference::Cumulative);
        for n in [1, 2, 3] {
            counter.add(n, &[]);
            updown.add(n as i64, &[]);
            histogram.record(n as f64, &[]);
            gauge.record(n, &[]);
            let collection = provider.collect();
            delta.accumulate(collection.clone());
            cumulative.accumulate(collection);
        }
        for (converted, temporality) in [
            (delta.drain(), Temporality::Delta),
            (cumulative.drain(), Temporality::Cumulative),
        ] {
            assert_eq!(total(&converted, "c"), Some(NumberValue::U64(6)));
            assert_eq!(total(&converted, "u"), Some(NumberValue::I64(6)));
            assert_eq!(total(&converted, "g"), Some(NumberValue::U64(3)));
            let Data::Histogram {
                points,
                temporality: actual,
            } = &metric(&converted, "h").unwrap().data
            else {
                panic!("not a histogram")
            };
            assert_eq!(*actual, temporality);
            assert_eq!(points[0].value.count, 3);
            assert_eq!(points[0].value.sum, 6.0);
        }
        counter.add(4, &[]);
        updown.add(4, &[]);
        let collection = provider.collect();
        delta.accumulate(collection.clone());
        cumulative.accumulate(collection);
        let d = delta.drain();
        let c = cumulative.drain();
        assert_eq!(total(&d, "c"), Some(NumberValue::U64(4)));
        assert_eq!(total(&c, "c"), Some(NumberValue::U64(10)));
        assert_eq!(total(&d, "u"), Some(NumberValue::I64(10)));
        assert!(metric(&d, "h").is_none());
    }

    #[test]
    fn delta_collections_pass_as_they_are() {
        let provider = MeterProvider::new();
        let mut converter = Converter::new(TemporalityPreference::Delta);
        let meter = provider.meter("m");
        meter.u64_counter("c").build().add(1, &[]);
        meter.f64_histogram("h").build().record(1.0, &[]);
        let collection = provider.collect();
        assert_eq!(converter.convert(collection.clone()), collection);
        assert!(converter.convert(provider.collect()).is_empty());
    }

    #[test]
    fn a_preference_chooses_each_kinds_temporality() {
        use InstrumentKind as K;
        use Temporality::{Cumulative as C, Delta as D};
        let kinds = [
            K::Counter,
            K::UpDownCounter,
            K::Histogram,
            K::Gauge,
            K::ObservableCounter,
            K::ObservableUpDownCounter,
            K::ObservableGauge,
        ];
        for (preference, want) in [
            (TemporalityPreference::Cumulative, [C, C, C, C, C, C, C]),
            (TemporalityPreference::Delta, [D, C, D, C, D, C, C]),
        ] {
            assert_eq!(kinds.map(|k| preference.temporality(k)), want);
        }
    }

    #[test]
    fn the_delta_preference_keeps_up_down_counters_cumulative() {
        let provider = MeterProvider::new();
        let mut converter = Converter::new(TemporalityPreference::Delta);
        let meter = provider.meter("m");
        let counter = meter.u64_counter("c").build();
        let up_down = meter.i64_up_down_counter("ud").build();
        meter.u64_gauge("g").build().record(1, &[]);
        counter.add(1, &[]);
        up_down.add(1, &[]);
        converter.convert(provider.collect());
        counter.add(2, &[]);
        up_down.add(2, &[]);
        let scopes = converter.convert(provider.collect());
        use NumberValue::*;
        assert_eq!(total(&scopes, "c"), Some(U64(2)));
        assert_eq!(total(&scopes, "ud"), Some(I64(3)));
        assert_eq!(total(&scopes, "g"), Some(U64(1)), "a gauge keeps reporting");
        let temporality = |name| match metric(&scopes, name).map(|m| &m.data) {
            Some(Data::Sum { temporality, .. }) => *temporality,
            other => panic!("not a sum: {other:?}"),
        };
        assert_eq!(temporality("c"), Temporality::Delta);
        assert_eq!(temporality("ud"), Temporality::Cumulative);
    }

    #[test]
    fn cumulative_sums_add_up_from_the_first_point() {
        let provider = MeterProvider::new();
        let mut converter = Converter::new(TemporalityPreference::Cumulative);
        let counter = provider.meter("m").i64_up_down_counter("ud").build();
        counter.add(1, &[kv("a", 1)]);
        let first = converter.convert(provider.collect());
        counter.add(-3, &[kv("a", 1)]);
        counter.add(5, &[kv("a", 2)]);
        let second = converter.convert(provider.collect());
        use NumberValue::I64;
        assert_eq!(
            numbers(&second, "ud"),
            [(vec![kv("a", 1)], I64(-2)), (vec![kv("a", 2)], I64(5))]
        );
        let Some(Data::Sum {
            temporality: Temporality::Cumulative,
            monotonic: false,
            points,
        }) = metric(&second, "ud").map(|m| &m.data)
        else {
            panic!("not a cumulative sum");
        };
        let Some(Data::Sum { points: before, .. }) = metric(&first, "ud").map(|m| &m.data) else {
            panic!("not a sum");
        };
        let a1 = points
            .iter()
            .find(|p| p.attributes == [kv("a", 1)])
            .unwrap();
        assert_eq!(a1.start, before[0].start, "the series' first");
        assert!(a1.time > before[0].time);
    }

    #[test]
    fn idle_series_keep_their_totals() {
        let provider = MeterProvider::new();
        let mut converter = Converter::new(TemporalityPreference::Cumulative);
        let span = SpanContext::new(
            TraceId::from(1u128),
            SpanId::from(1u64),
            TraceFlags::SAMPLED,
            false,
            Default::default(),
        );
        {
            let _guard = Context::new().with_remote_span_context(span).attach();
            provider.meter("m").u64_counter("c").build().add(2, &[]);
        }
        let first = converter.convert(provider.collect());
        assert_eq!(total(&first, "c"), Some(NumberValue::U64(2)));
        let idle = converter.convert(provider.collect());
        assert_eq!(total(&idle, "c"), Some(NumberValue::U64(2)));
        let Some(Data::Sum { points, .. }) = metric(&idle, "c").map(|m| &m.data) else {
            panic!("not a sum");
        };
        assert!(points[0].exemplars.is_empty(), "none measured since");
    }

    #[test]
    fn cumulative_histograms_add_up_and_keep_their_extremes() {
        let provider = MeterProvider::new();
        let mut converter = Converter::new(TemporalityPreference::Cumulative);
        let h = provider
            .meter("m")
            .f64_histogram("h")
            .with_boundaries(vec![1.0, 10.0])
            .build();
        h.record(5.0, &[]);
        h.record(20.0, &[]);
        converter.convert(provider.collect());
        h.record(0.5, &[]);
        let scopes = converter.convert(provider.collect());
        let Some(Data::Histogram {
            temporality: Temporality::Cumulative,
            points,
        }) = metric(&scopes, "h").map(|m| &m.data)
        else {
            panic!("not a cumulative histogram");
        };
        let h = &points[0].value;
        assert_eq!(h.counts, [1, 1, 1]);
        assert_eq!((h.count, h.sum, h.min, h.max), (3, 25.5, 0.5, 20.0));
        assert_eq!(converter.convert(provider.collect())[0].metrics.len(), 1);
    }

    #[test]
    fn gauges_keep_reporting_their_last_value() {
        let provider = MeterProvider::new();
        let mut converter = Converter::new(TemporalityPreference::Cumulative);
        let gauge = provider.meter("m").i64_gauge("g").build();
        gauge.record(7, &[]);
        gauge.record(3, &[]);
        let first = converter.convert(provider.collect());
        assert_eq!(total(&first, "g"), Some(NumberValue::I64(3)));
        let idle = converter.convert(provider.collect());
        assert_eq!(total(&idle, "g"), Some(NumberValue::I64(3)));
        gauge.record(-1, &[]);
        let scopes = converter.convert(provider.collect());
        assert_eq!(total(&scopes, "g"), Some(NumberValue::I64(-1)));
        assert!(matches!(
            metric(&scopes, "g").unwrap().data,
            Data::Gauge { .. }
        ));
    }

    #[test]
    fn observable_instruments_report_what_is_observed() {
        let provider = MeterProvider::new();
        let mut converter = Converter::new(TemporalityPreference::Cumulative);
        let meter = provider.meter("m");
        let counted = Arc::new(AtomicU64::new(10));
        let observed = counted.clone();
        meter
            .u64_observable_counter("oc")
            .with_callback(move |o| {
                let v = observed.load(Ordering::Relaxed);
                if v > 0 {
                    o.observe(v, &[]);
                }
            })
            .build();
        let gauge = Arc::new(AtomicU64::new(0));
        let runs = gauge.clone();
        meter
            .f64_observable_gauge("og")
            .with_callback(move |o| {
                // Observed every other collection.
                if runs.fetch_add(1, Ordering::Relaxed).is_multiple_of(2) {
                    o.observe(0.25, &[]);
                }
            })
            .build();

        use NumberValue::*;
        let scopes = converter.convert(provider.collect());
        assert_eq!(total(&scopes, "oc"), Some(U64(10)));
        assert_eq!(total(&scopes, "og"), Some(F64(0.25)));
        counted.store(25, Ordering::Relaxed);
        let scopes = converter.convert(provider.collect());
        assert_eq!(total(&scopes, "oc"), Some(U64(25)), "the observed total");
        assert_eq!(total(&scopes, "og"), None, "not observed this time");
        counted.store(0, Ordering::Relaxed);
        let scopes = converter.convert(provider.collect());
        assert_eq!(total(&scopes, "oc"), None, "not observed this time");
        counted.store(30, Ordering::Relaxed);
        let scopes = converter.convert(provider.collect());
        assert_eq!(total(&scopes, "oc"), Some(U64(30)), "observed again");
    }

    #[test]
    fn observable_series_missed_for_a_collection_go_on_from_their_totals() {
        for (preference, want) in [
            (TemporalityPreference::Cumulative, 15),
            (TemporalityPreference::Delta, 5),
        ] {
            let provider = MeterProvider::new();
            let mut converter = Converter::new(preference);
            let total = Arc::new(AtomicU64::new(10));
            let observed = total.clone();
            provider
                .meter("m")
                .u64_observable_counter("oc")
                .with_callback(move |o| {
                    let v = observed.load(Ordering::Relaxed);
                    if v > 0 {
                        o.observe(v, &[]);
                    }
                })
                .build();
            let point = |scopes: &[ScopeMetrics]| match metric(scopes, "oc").map(|m| &m.data) {
                Some(Data::Sum { points, .. }) => points[0].clone(),
                other => panic!("{other:?}"),
            };
            let first = point(&converter.convert(provider.collect()));
            total.store(0, Ordering::Relaxed);
            assert!(converter.convert(provider.collect()).is_empty());
            total.store(15, Ordering::Relaxed);
            let third = point(&converter.convert(provider.collect()));
            assert_eq!(third.value, NumberValue::U64(want), "{preference:?}");
            let start = match preference {
                TemporalityPreference::Cumulative => first.start,
                TemporalityPreference::Delta => first.time,
            };
            assert_eq!(third.start, start, "{preference:?}");
        }
    }

    #[test]
    fn a_restarted_observable_counter_starts_over() {
        let provider = MeterProvider::new();
        let mut converter = Converter::new(TemporalityPreference::Cumulative);
        let totals = Arc::new(std::sync::Mutex::new(vec![4.0, 15.0, 10.0]));
        let observed = totals.clone();
        provider
            .meter("m")
            .f64_observable_counter("oc")
            .with_callback(move |o| {
                if let Some(v) = observed.lock().unwrap().pop() {
                    o.observe(v, &[]);
                }
            })
            .build();
        let mut point = || match metric(&converter.convert(provider.collect()), "oc") {
            Some(Metric {
                data: Data::Sum { points, .. },
                ..
            }) => points[0].clone(),
            other => panic!("{other:?}"),
        };
        let first = point();
        assert_eq!(point().value, NumberValue::F64(15.0));
        let restarted = point();
        assert_eq!(restarted.value, NumberValue::F64(4.0));
        assert!(restarted.start > first.start, "{restarted:?}");
    }

    #[test]
    fn a_cumulative_instrument_keeps_its_limit_over_its_lifetime() {
        let provider = MeterProvider::new();
        let mut converter = Converter::with_limit(TemporalityPreference::Cumulative, 2);
        let counter = provider.meter("m").u64_counter("c").build();
        counter.add(1, &[kv("i", 0)]);
        counter.add(1, &[kv("i", 1)]);
        converter.convert(provider.collect());
        counter.add(2, &[kv("i", 2)]);
        counter.add(3, &[kv("i", 3)]);
        counter.add(1, &[kv("i", 0)]);
        let scopes = converter.convert(provider.collect());
        let overflow = vec![KeyValue::new(OVERFLOW_ATTRIBUTE, true)];
        use NumberValue::U64;
        assert_eq!(
            numbers(&scopes, "c"),
            [
                (vec![kv("i", 0)], U64(2)),
                (vec![kv("i", 1)], U64(1)),
                (overflow.clone(), U64(5)),
            ],
            "series past the limit go to the overflow series"
        );
        counter.add(1, &[kv("i", 4)]);
        let scopes = converter.convert(provider.collect());
        assert_eq!(numbers(&scopes, "c")[2], (overflow, U64(6)));
    }

    #[test]
    fn overflowing_points_keep_their_attributes_on_their_exemplars() {
        let provider = MeterProvider::new();
        let mut converter = Converter::with_limit(TemporalityPreference::Cumulative, 1);
        let counter = provider.meter("m").u64_counter("c").build();
        counter.add(1, &[kv("i", 0)]);
        converter.convert(provider.collect());
        let span = SpanContext::new(
            TraceId::from(1u128),
            SpanId::from(1u64),
            TraceFlags::SAMPLED,
            false,
            Default::default(),
        );
        {
            let _guard = Context::new().with_remote_span_context(span).attach();
            counter.add(1, &[kv("i", 1)]);
        }
        let scopes = converter.convert(provider.collect());
        let Some(Data::Sum { points, .. }) = metric(&scopes, "c").map(|m| &m.data) else {
            panic!("not a sum");
        };
        let overflowed = points
            .iter()
            .find(|p| p.attributes == [KeyValue::new(OVERFLOW_ATTRIBUTE, true)])
            .unwrap();
        assert_eq!(overflowed.exemplars[0].filtered_attributes, [kv("i", 1)]);
    }

    #[test]
    fn observable_series_not_observed_leave_the_limit() {
        let provider = MeterProvider::new();
        let mut converter = Converter::with_limit(TemporalityPreference::Cumulative, 1);
        let runs = Arc::new(AtomicU64::new(0));
        let observed = runs.clone();
        provider
            .meter("m")
            .u64_observable_counter("oc")
            .with_callback(move |o| {
                let run = observed.fetch_add(1, Ordering::Relaxed) as i64;
                o.observe(10, &[kv("run", run)]);
            })
            .build();
        use NumberValue::U64;
        for run in 0..3 {
            let scopes = converter.convert(provider.collect());
            assert_eq!(
                numbers(&scopes, "oc"),
                [(vec![kv("run", run)], U64(10))],
                "a limit per collection, as observed"
            );
        }
    }
}

mod host {
    use std::time::Instant;

    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt as _, TraceFlags, TraceId};
    use opentelemetry::InstrumentationScope;

    use super::*;

    fn span(id: u64, flags: TraceFlags) -> SpanContext {
        SpanContext::new(
            TraceId::from(id as u128),
            SpanId::from(id),
            flags,
            false,
            Default::default(),
        )
    }

    fn provider() -> MeterProvider {
        MeterProvider::new()
    }

    fn descriptor(kind: InstrumentKind, number: NumberKind, name: &str) -> InstrumentDescriptor {
        InstrumentDescriptor {
            kind,
            number,
            name: name.into(),
            unit: String::new(),
            description: String::new(),
            boundaries: None,
        }
    }

    fn only<'a>(scopes: &'a [ScopeMetrics], name: &str) -> &'a Data {
        let metric = scopes
            .iter()
            .flat_map(|s| &s.metrics)
            .find(|m| m.name == name);
        &metric.unwrap_or_else(|| panic!("no metric {name:?}")).data
    }

    fn sums(data: &Data) -> Vec<(Vec<KeyValue>, NumberValue)> {
        match data {
            Data::Sum { points, .. } | Data::Gauge { points } => values(points),
            other => panic!("not a sum or gauge: {other:?}"),
        }
    }

    #[test]
    fn an_encoding_seen_finds_its_series_by_its_bytes() {
        let agg = sum::<u64>(true);
        for _ in 0..3 {
            agg.measure_encoded(1, br#"{"a":1,"b":"x"}"#, None).unwrap();
        }
        assert_eq!((agg.len(), agg.encodings()), (1, 1));
        assert_eq!(
            values(&agg.collect(at(1))),
            [(vec![kv("a", 1), KeyValue::new("b", "x")], 3)]
        );
    }

    #[test]
    fn equal_sets_are_one_series_whatever_their_encoding() {
        let agg = sum::<u64>(true);
        agg.measure_encoded(1, br#"{"a":1,"b":"x"}"#, None).unwrap();
        agg.measure_encoded(1, br#"{"b":"x","a":1}"#, None).unwrap();
        agg.measure_encoded(1, br#"{ "b": "x", "a": 1 }"#, None)
            .unwrap();
        agg.measure(1, &[KeyValue::new("b", "x"), kv("a", 1)]);
        assert_eq!((agg.len(), agg.encodings()), (1, 3));
        assert_eq!(
            values(&agg.collect(at(1))),
            [(vec![kv("a", 1), KeyValue::new("b", "x")], 4)]
        );
    }

    #[test]
    fn encodings_that_are_not_objects_record_nothing() {
        let agg = sum::<u64>(true);
        assert!(agg.measure_encoded(1, b"[1]", None).is_err());
        assert!(agg.measure_encoded(1, b"{\"a\":", None).is_err());
        assert_eq!(agg.len(), 0);
        agg.measure_encoded(1, b"", None).unwrap();
        agg.measure_encoded(1, b"{}", None).unwrap();
        assert_eq!(values(&agg.collect(at(1))), [(vec![], 2)]);
    }

    #[test]
    fn collections_drop_idle_series_with_their_encodings() {
        let agg = sum::<u64>(true);
        agg.measure_encoded(1, br#"{"a":1}"#, None).unwrap();
        agg.measure_encoded(1, br#"{"a":2}"#, None).unwrap();
        agg.collect(at(1));
        agg.measure_encoded(5, br#"{"a":1}"#, None).unwrap();
        assert_eq!(values(&agg.collect(at(2))), [(vec![kv("a", 1)], 5)]);
        assert_eq!((agg.len(), agg.encodings()), (1, 1), "a=2 is dropped");
        agg.collect(at(3));
        assert_eq!((agg.len(), agg.encodings()), (0, 0));
        agg.measure_encoded(2, br#"{"a":1}"#, None).unwrap();
        assert_eq!(values(&agg.collect(at(4))), [(vec![kv("a", 1)], 2)]);
    }

    #[test]
    fn encodings_beyond_the_limit_are_remembered_as_the_overflow_series() {
        let agg = Aggregator::<Sum<u64>>::with_limit(SumConfig { monotonic: true }, 1);
        agg.measure_encoded(1, br#"{"i":0}"#, None).unwrap();
        let sampled = span(7, TraceFlags::SAMPLED);
        agg.measure_encoded(1, br#"{"i":1}"#, None).unwrap();
        agg.measure_encoded(1, br#"{"i":1}"#, Some(&sampled))
            .unwrap();
        assert_eq!(agg.encodings(), 2);
        let points = agg.collect(at(1));
        let overflow = vec![KeyValue::new(OVERFLOW_ATTRIBUTE, true)];
        assert_eq!(
            values(&points),
            [(vec![kv("i", 0)], 1), (overflow.clone(), 2)]
        );
        let overflowed = points.iter().find(|p| p.attributes == overflow).unwrap();
        assert_eq!(
            overflowed.exemplars[0].filtered_attributes,
            [kv("i", 1)],
            "remembered for its exemplar"
        );

        for i in 2..10 {
            let attrs = format!(r#"{{"i":{i}}}"#);
            agg.measure_encoded(1, attrs.as_bytes(), None).unwrap();
        }
        assert_eq!(agg.encodings(), 2, "bounded");
        assert_eq!(values(&agg.collect(at(2))), [(overflow, 8)]);
    }

    #[test]
    fn room_under_the_limit_forgets_encodings_of_the_overflow_series() {
        let agg = Aggregator::<Sum<u64>>::with_limit(SumConfig { monotonic: true }, 1);
        agg.measure_encoded(1, br#"{"i":0}"#, None).unwrap();
        agg.measure_encoded(1, br#"{"i":1}"#, None).unwrap();
        agg.collect(at(1));
        agg.measure_encoded(1, br#"{"i":1}"#, None).unwrap();
        agg.collect(at(2));
        agg.measure_encoded(1, br#"{"i":1}"#, None).unwrap();
        assert_eq!(values(&agg.collect(at(3))), [(vec![kv("i", 1)], 1)]);
    }

    #[test]
    fn concurrent_encoded_measurements_and_collections_all_count() {
        let agg = Arc::new(sum::<u64>(true));
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let agg = agg.clone();
                std::thread::spawn(move || {
                    for i in 0..10_000 {
                        let attrs = format!(r#"{{"series":{},"thread":{}}}"#, i % 50, t % 2);
                        agg.measure_encoded(1, attrs.as_bytes(), None).unwrap();
                    }
                })
            })
            .collect();
        let mut total = 0;
        while threads.iter().any(|t| !t.is_finished()) {
            let points = agg.collect(SystemTime::now());
            total += points.iter().map(|p| p.value).sum::<u64>();
        }
        for t in threads {
            t.join().unwrap();
        }
        let points = agg.collect(SystemTime::now());
        total += points.iter().map(|p| p.value).sum::<u64>();
        assert_eq!(total, 80_000);
    }

    #[test]
    fn an_explicit_span_makes_exemplars_not_the_current_one() {
        let agg = sum::<u64>(true);
        let sampled = span(3, TraceFlags::SAMPLED);
        let unsampled = span(4, TraceFlags::NOT_SAMPLED);
        let _current = opentelemetry::Context::new()
            .with_remote_span_context(span(9, TraceFlags::SAMPLED))
            .attach();

        agg.measure_encoded(1, br#"{"a":1}"#, None).unwrap();
        agg.measure_in(1, &[kv("a", 1)], Some(&unsampled));
        assert!(agg.collect(at(1))[0].exemplars.is_empty());

        agg.measure_encoded(2, br#"{"a":1}"#, Some(&sampled))
            .unwrap();
        let points = agg.collect(at(2));
        let e = &points[0].exemplars;
        assert_eq!(e.len(), 1);
        assert_eq!(
            (e[0].trace_id, e[0].span_id),
            (TraceId::from(3), SpanId::from(3))
        );
        assert!(e[0].filtered_attributes.is_empty());

        agg.measure_in(5, &[kv("a", 1)], Some(&sampled));
        assert_eq!(
            agg.collect(at(3))[0].exemplars[0].value,
            NumberValue::U64(5)
        );
    }

    #[test]
    fn host_instruments_record_by_kind_and_number() {
        let provider = provider();
        let meters = HostMeters::new(Some(provider.clone()));
        let scope = InstrumentationScope::builder("host")
            .with_version("1")
            .build();
        let instrument = |kind, number, name: &str| {
            meters.instrument(scope.clone(), &descriptor(kind, number, name))
        };
        let attrs = Attributes::Encoded(br#"{"a":1}"#);
        let c = instrument(InstrumentKind::Counter, NumberKind::I64, "c.i64");
        c.record(NumberValue::I64(2), attrs, None);
        c.record(NumberValue::I64(-1), attrs, None);
        let u = instrument(InstrumentKind::Counter, NumberKind::U64, "c.u64");
        u.record(NumberValue::I64(-1), attrs, None);
        u.record(NumberValue::F64(3.0), attrs, None);
        let ud = instrument(InstrumentKind::UpDownCounter, NumberKind::F64, "ud.f64");
        ud.record(
            NumberValue::I64(-2),
            Attributes::Values(&[kv("a", 1)]),
            None,
        );
        let g = instrument(InstrumentKind::Gauge, NumberKind::I64, "g.i64");
        g.record(NumberValue::I64(7), attrs, None);
        let o = instrument(InstrumentKind::ObservableGauge, NumberKind::I64, "o.i64");
        o.record(NumberValue::I64(1), attrs, None);
        let h = meters.instrument(
            scope.clone(),
            &InstrumentDescriptor {
                boundaries: Some(vec![1.0, 10.0]),
                ..descriptor(InstrumentKind::Histogram, NumberKind::I64, "h.i64")
            },
        );
        h.record(NumberValue::I64(5), attrs, None);
        let invalid = instrument(InstrumentKind::Counter, NumberKind::I64, "1nvalid");
        invalid.record(NumberValue::I64(1), attrs, None);

        let scopes = provider.collect();
        assert_eq!(scopes.len(), 1);
        assert_eq!(scopes[0].scope, scope);
        let a = vec![kv("a", 1)];
        assert_eq!(
            sums(only(&scopes, "c.i64")),
            [(a.clone(), NumberValue::I64(2))]
        );
        assert_eq!(
            sums(only(&scopes, "c.u64")),
            [(a.clone(), NumberValue::U64(3))]
        );
        assert_eq!(
            sums(only(&scopes, "ud.f64")),
            [(a.clone(), NumberValue::F64(-2.0))]
        );
        assert_eq!(
            sums(only(&scopes, "g.i64")),
            [(a.clone(), NumberValue::I64(7))]
        );
        let Data::Histogram { points, .. } = only(&scopes, "h.i64") else {
            panic!("not a histogram");
        };
        assert_eq!(
            (&*points[0].value.boundaries, &points[0].value.counts[..]),
            (&[1.0, 10.0][..], &[0, 1, 0][..])
        );
        let names: Vec<_> = scopes[0].metrics.iter().map(|m| &*m.name).collect();
        assert!(!names.contains(&"o.i64"), "observed only through its host");
        assert!(!names.contains(&"1nvalid"));
        assert_ne!(c.id(), u.id());
    }

    #[test]
    fn host_and_rust_registrations_share_an_instrument() {
        let provider = provider();
        let scope = InstrumentationScope::builder("shared").build();
        let host = provider.host_instrument(
            scope.clone(),
            &descriptor(InstrumentKind::Counter, NumberKind::U64, "requests"),
        );
        let rust = provider
            .meter_with_scope(scope)
            .u64_counter("requests")
            .build();
        host.record(
            NumberValue::U64(1),
            Attributes::Encoded(br#"{"a":1}"#),
            None,
        );
        rust.add(2, &[kv("a", 1)]);
        let scopes = provider.collect();
        assert_eq!(
            sums(only(&scopes, "requests")),
            [(vec![kv("a", 1)], NumberValue::U64(3))]
        );
    }

    #[test]
    fn registering_an_instrument_again_returns_it() {
        let provider = provider();
        let scope = InstrumentationScope::builder("m").build();
        let d = descriptor(InstrumentKind::ObservableCounter, NumberKind::U64, "oc");
        let first = provider.host_instrument(scope.clone(), &d);
        for _ in 0..3 {
            let again = provider.host_instrument(scope.clone(), &d);
            assert_eq!(again.id(), first.id());
        }
        assert_eq!(provider.host_instruments(), 1);
        let other = descriptor(InstrumentKind::ObservableCounter, NumberKind::U64, "other");
        assert_ne!(provider.host_instrument(scope, &other).id(), first.id());
        assert_eq!(provider.host_instruments(), 2);
    }

    #[test]
    fn without_a_provider_instruments_record_nothing() {
        let meters = HostMeters::default();
        assert!(!meters.enabled());
        let c = meters.instrument(
            InstrumentationScope::builder("x").build(),
            &descriptor(InstrumentKind::Counter, NumberKind::U64, "c"),
        );
        c.record(NumberValue::U64(1), Attributes::Encoded(b"{}"), None);
    }

    /// Per measurement: a counter with three encoded attributes.
    #[test]
    #[ignore = "timing"]
    fn timing_encoded_record() {
        let provider = provider();
        let c = provider.host_instrument(
            InstrumentationScope::builder("bench").build(),
            &descriptor(InstrumentKind::Counter, NumberKind::U64, "c"),
        );
        let attrs = br#"{"http.route":"/users/:id","http.request.method":"GET","http.response.status_code":200}"#;
        let ctx = span(1, TraceFlags::NOT_SAMPLED);
        let noop = HostInstrument::noop();
        for (name, instrument, span) in [
            ("encoded", &c, None),
            ("encoded, unsampled span", &c, Some(&ctx)),
            ("noop", &noop, None),
        ] {
            const N: u32 = 5_000_000;
            let start = Instant::now();
            for _ in 0..N {
                instrument.record(
                    NumberValue::U64(std::hint::black_box(1)),
                    Attributes::Encoded(std::hint::black_box(attrs)),
                    span,
                );
            }
            eprintln!("{name}: {:?}", start.elapsed() / N);
        }
        let values = [
            KeyValue::new("http.route", "/users/:id"),
            KeyValue::new("http.request.method", "GET"),
            KeyValue::new("http.response.status_code", 200),
        ];
        let rust = provider.meter("bench").u64_counter("c").build();
        const N: u32 = 5_000_000;
        let start = Instant::now();
        for _ in 0..N {
            rust.add(std::hint::black_box(1), std::hint::black_box(&values));
        }
        eprintln!("rust api, values: {:?}", start.elapsed() / N);
    }
}

mod host_collector {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Mutex};
    use std::time::{Duration, Instant};

    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry::InstrumentationScope;

    use super::*;
    use crate::{CollectingExporter, Resource};

    fn descriptor(kind: InstrumentKind, number: NumberKind, name: &str) -> InstrumentDescriptor {
        InstrumentDescriptor {
            kind,
            number,
            name: name.into(),
            unit: String::new(),
            description: String::new(),
            boundaries: None,
        }
    }

    /// Each metric's points: attributes and value.
    type Points = Vec<(String, Vec<(Vec<KeyValue>, NumberValue)>)>;

    fn points(scopes: &[ScopeMetrics]) -> Points {
        let mut points: Vec<_> = scopes
            .iter()
            .flat_map(|s| &s.metrics)
            .map(|m| match &m.data {
                Data::Sum { points, .. } | Data::Gauge { points } => {
                    (m.name.to_string(), values(points))
                }
                other => panic!("not a sum or gauge: {other:?}"),
            })
            .collect();
        points.sort_by(|a, b| a.0.cmp(&b.0));
        points
    }

    #[test]
    fn the_first_collector_set_is_the_only_one() {
        let provider = MeterProvider::new();
        let meters = HostMeters::new(Some(provider.clone()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let collector = |name: &'static str| {
            let calls = calls.clone();
            move |_: &mut Observations| calls.lock().unwrap().push(name)
        };
        meters.try_set_collector(collector("first")).unwrap();
        assert!(matches!(
            meters.try_set_collector(collector("second")),
            Err(SetCollectorError::AlreadySet)
        ));
        meters.set_collector(collector("third"));
        provider.collect();
        provider.collect();
        assert_eq!(*calls.lock().unwrap(), ["first", "first"]);
    }

    #[test]
    fn a_collection_records_the_hosts_observations_from_one_call() {
        let provider = MeterProvider::new();
        let meters = HostMeters::new(Some(provider.clone()));
        let scope = InstrumentationScope::builder("host").build();
        let instrument = |kind, number, name: &str| {
            meters.instrument(scope.clone(), &descriptor(kind, number, name))
        };
        let counter = instrument(InstrumentKind::ObservableCounter, NumberKind::U64, "oc");
        let up_down = instrument(
            InstrumentKind::ObservableUpDownCounter,
            NumberKind::I64,
            "oud",
        );
        let gauge = instrument(InstrumentKind::ObservableGauge, NumberKind::F64, "og");
        let sync = instrument(InstrumentKind::Counter, NumberKind::U64, "c");
        let calls = Arc::new(AtomicUsize::new(0));
        let ids = (counter.id(), up_down.id(), gauge.id(), sync.id());
        meters.set_collector({
            let calls = calls.clone();
            move |out| {
                let n = calls.fetch_add(1, Ordering::Relaxed) as u64 + 1;
                let (counter, up_down, gauge, sync) = ids;
                out.observe(
                    counter,
                    NumberValue::U64(10 * n),
                    Attributes::Encoded(br#"{"a":1}"#),
                );
                out.observe(
                    counter,
                    NumberValue::U64(1),
                    Attributes::Encoded(br#"{"a":2}"#),
                );
                out.observe(
                    up_down,
                    NumberValue::I64(-3),
                    Attributes::Values(&[kv("b", 1)]),
                );
                out.observe(gauge, NumberValue::F64(0.5), Attributes::Encoded(b""));
                out.observe(sync, NumberValue::U64(5), Attributes::Encoded(b""));
                out.observe(u32::MAX, NumberValue::U64(5), Attributes::Encoded(b""));
                out.observe(gauge, NumberValue::F64(1.0), Attributes::Encoded(b"nope"));
            }
        });

        let expected = |a1, a2, b1| {
            vec![
                (
                    "oc".to_string(),
                    vec![
                        (vec![kv("a", 1)], NumberValue::U64(a1)),
                        (vec![kv("a", 2)], NumberValue::U64(a2)),
                    ],
                ),
                ("og".to_string(), vec![(vec![], NumberValue::F64(0.5))]),
                (
                    "oud".to_string(),
                    vec![(vec![kv("b", 1)], NumberValue::I64(b1))],
                ),
            ]
        };
        assert_eq!(points(&provider.collect()), expected(10, 1, -3));
        assert_eq!(
            points(&provider.collect()),
            expected(10, 0, 0),
            "a call each, changes of totals"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        sync.record(NumberValue::U64(1), Attributes::Encoded(b""), None);
        let observed = points(&provider.collect());
        assert!(observed
            .iter()
            .any(|(name, p)| name == "c" && p[0].1 == NumberValue::U64(1)));
    }

    #[test]
    fn a_collector_late_to_return_is_skipped_until_it_does() {
        let provider = MeterProvider::new();
        let gauge = provider.host_instrument(
            InstrumentationScope::builder("host").build(),
            &descriptor(InstrumentKind::ObservableGauge, NumberKind::I64, "g"),
        );
        let id = gauge.id();
        let (release, released) = mpsc::channel::<()>();
        let calls = Arc::new(AtomicUsize::new(0));
        provider
            .set_host_collector_within(
                {
                    let calls = calls.clone();
                    move |out| {
                        if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                            _ = released.recv();
                        }
                        out.observe(id, NumberValue::I64(1), Attributes::Encoded(b""));
                    }
                },
                Duration::from_millis(50),
            )
            .unwrap();

        let start = Instant::now();
        assert!(provider.collect().is_empty(), "timed out");
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(provider.collect().is_empty(), "still running");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "not called again");
        assert!(start.elapsed() < Duration::from_secs(5));

        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let scopes = loop {
            let scopes = provider.collect();
            if !scopes.is_empty() || Instant::now() > deadline {
                break scopes;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            points(&scopes),
            [("g".to_string(), vec![(vec![], NumberValue::I64(1))])]
        );
    }

    /// The export loop runs on this thread, the only worker.
    #[tokio::test(flavor = "current_thread")]
    async fn collections_run_off_the_async_worker_and_shutdown_never_waits_on_the_host() {
        let exporter = Arc::new(CollectingExporter::default());
        let provider = MeterProvider::start(
            MetricsConfig {
                interval: Duration::from_secs(3600),
                ..Default::default()
            },
            Resource::default(),
            exporter.clone(),
            &tokio::runtime::Handle::current(),
        );
        let worker = std::thread::current().id();
        let observed_on = Arc::new(Mutex::new(None));
        let _gauge = provider
            .meter("rust")
            .u64_observable_gauge("rust.gauge")
            .with_callback({
                let observed_on = observed_on.clone();
                move |o| {
                    *observed_on.lock().unwrap() = Some(std::thread::current().id());
                    o.observe(1, &[]);
                }
            })
            .build();
        let (_never, blocked) = mpsc::channel::<()>();
        let blocked = Mutex::new(blocked);
        provider
            .set_host_collector_within(
                move |_| {
                    _ = blocked.lock().unwrap().recv();
                },
                Duration::from_millis(50),
            )
            .unwrap();

        let shutdown = tokio::time::timeout(Duration::from_secs(5), provider.shutdown()).await;
        assert!(shutdown.is_ok(), "shutdown waited on the host's collector");
        let observed_on = observed_on.lock().unwrap().expect("collected at shutdown");
        assert_ne!(observed_on, worker);
        assert_eq!(
            exporter.metrics().len(),
            1,
            "exported without the host's observations"
        );
    }
}
