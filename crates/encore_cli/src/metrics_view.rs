//! Terminal rendering of stored metrics for `encore metrics list` and
//! `encore metrics get`.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::time::Duration;

use encore_daemon_api as v3;
use v3::__buffa::oneof::metric_value::Value;

/// How many equal spans a trend splits the window into.
pub const TREND_BUCKETS: u32 = 10;

/// How stats are rendered.
#[derive(Debug, Clone, Copy)]
pub struct View {
    /// The window the stats are over.
    pub window: Duration,
    /// Whether to draw each trend as a sparkline. Without, the TREND column
    /// is left out.
    pub trend: bool,
}

impl View {
    /// Trends only where stdout is a terminal that renders Unicode.
    pub fn for_stdout(window: Duration) -> Self {
        View {
            window,
            trend: console::Term::stdout().features().wants_emoji(),
        }
    }
}

/// What to say of a window `since` long that starts before the oldest
/// metric points kept.
pub fn retention_note(since: Duration) -> Option<String> {
    let kept = Duration::from_nanos(crate::daemon::trace::KEEP_METRICS_NANOS);
    (since > kept).then(|| {
        format!(
            "metrics are kept for {}: stats cover the last {}, not {}",
            span(kept),
            span(kept),
            span(since)
        )
    })
}

/// Renders the metric list: each name of each kind and unit once, whichever
/// services and instrumentation scopes record it, the app's metrics, then
/// the built-in ones. NOW is a counter's rate, a gauge's or up-down
/// counter's newest value, a histogram's median, 95th percentile and rate;
/// TREND the same over the window, a histogram's rate.
pub fn render_list(metrics: &[v3::MetricSummary], view: View) -> String {
    let metrics: Vec<v3::MetricSummary> = metrics.iter().map(clean_summary).collect();
    let row = |m: &v3::MetricSummary| {
        let metric = m.metric.as_option().cloned().unwrap_or_default();
        let stats = m.stats.as_option();
        let mut row = vec![
            metric.name.clone(),
            kind(&metric),
            or_dash(&metric.unit),
            or_dash(&services(&metric.services, SERVICES_WIDTH)),
            m.series_count.to_string(),
            stats.map_or("-".into(), |s| now(&metric, s)),
        ];
        if view.trend {
            row.push(stats.map_or("-".into(), |s| sparkline(&metric, &s.trend)));
        }
        row
    };
    let (built_in, app): (Vec<_>, Vec<_>) = metrics.iter().partition(|m| m.built_in);
    let app: Vec<Vec<String>> = app.into_iter().map(row).collect();
    let built_in: Vec<Vec<String>> = built_in.into_iter().map(row).collect();

    let mut headers = vec!["NAME", "KIND", "UNIT", "SERVICES", "SERIES", "NOW"];
    if view.trend {
        headers.push("TREND");
    }
    let headers: Vec<String> = headers.into_iter().map(String::from).collect();
    let widths = widths(std::iter::once(&headers).chain(&app).chain(&built_in));
    let width = widths.iter().sum::<usize>() + 2 * widths.len().saturating_sub(1);
    let window = format!("last {}", span(view.window));
    let mut out = String::new();
    for (i, (title, rows)) in [("APP METRICS", &app), ("BUILT-IN", &built_in)]
        .into_iter()
        .filter(|(_, rows)| !rows.is_empty())
        .enumerate()
    {
        if i == 0 {
            let pad = width.saturating_sub(title.len() + window.len()).max(2);
            writeln!(out, "{title}{:pad$}{window}", "").unwrap();
            line(&mut out, "", &headers, &widths);
        } else {
            writeln!(out, "\n{title}").unwrap();
        }
        for row in rows {
            line(&mut out, "", row, &widths);
        }
    }
    out
}

/// Renders a metric's series with their stats over the window: for each
/// metric of the name (one for each kind and unit reporting it), a header
/// (name, kind, unit, services, scopes, window, and its description below),
/// then a row per series, the most active first, at most `limit`, in columns
/// fixed by its kind: a counter's increase, rate and trend; a gauge's or
/// up-down counter's newest, least and greatest value, and trend; a
/// histogram's count, rate, percentiles, estimated maximum, trend, and the
/// trace of its greatest exemplar. SERIES, last, tells the series apart by
/// the attributes whose values differ between them, the keys of `group_by`
/// first in its order.
pub fn render_stats(
    series: &[v3::MetricSeries],
    view: View,
    limit: usize,
    group_by: &[String],
) -> String {
    let series: Vec<v3::MetricSeries> = series.iter().map(clean_series).collect();
    let series = series.as_slice();
    let mut out = String::new();
    for (i, (metric, mut group)) in by_metric(series).into_iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        group.sort_by(|a, b| {
            activity(b)
                .partial_cmp(&activity(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut header = vec![metric.name.clone(), kind(&metric)];
        header.extend((!metric.unit.is_empty()).then(|| metric.unit.clone()));
        header.extend(recorded_by(&group));
        header.push(format!("last {}", span(view.window)));
        writeln!(out, "{}", header.join(" · ")).unwrap();
        let description = group
            .iter()
            .filter_map(|s| s.metric.as_option())
            .map(|m| m.description.trim())
            .find(|d| !d.is_empty());
        if let Some(description) = description {
            writeln!(out, "  {}", console::style(description).dim()).unwrap();
        }
        out.push('\n');

        let shape = shape(&metric);
        let stat_headers: &[&str] = match shape {
            Shape::Counter => &["TOTAL", "RATE"],
            Shape::Level => &["LAST", "MIN", "MAX"],
            Shape::Distribution => &["COUNT", "RATE", "P50", "P95", "P99", "MAX"],
        };
        let mut headers: Vec<&str> = stat_headers.to_vec();
        if view.trend {
            headers.push("TREND");
        }
        if shape == Shape::Distribution {
            headers.push("EXEMPLAR TRACE");
        }
        headers.push("SERIES");

        let names = SeriesNames::of(&group, group_by);
        let rows: Vec<Vec<String>> = group
            .iter()
            .take(limit)
            .map(|s| {
                let mut row = Vec::new();
                let stats = s.stats.as_option();
                let unit = metric.unit.as_str();
                // A counter's of its unit, a distribution's of measurements.
                let rate = |s: &v3::MetricStats| {
                    let unit = if shape == Shape::Counter { unit } else { "" };
                    s.rate
                        .map_or("-".into(), |r| format!("{}/s", rate_amount(r, unit)))
                };
                let amount = |v: Option<f64>| v.map_or("-".into(), |v| amount(v, unit));
                match (shape, stats) {
                    (_, None) => row.extend(stat_headers.iter().map(|_| "-".to_string())),
                    (Shape::Counter, Some(st)) => {
                        row.push(amount(st.increase));
                        row.push(rate(st));
                    }
                    (Shape::Level, Some(st)) => {
                        row.extend([amount(st.last), amount(st.min), amount(st.max)]);
                    }
                    (Shape::Distribution, Some(st)) => {
                        let d = st.distribution.as_option().cloned().unwrap_or_default();
                        row.push(d.count.to_string());
                        row.push(rate(st));
                        row.extend([amount(d.p50), amount(d.p95), amount(d.p99), amount(d.max)]);
                    }
                }
                if view.trend {
                    row.push(stats.map_or("-".into(), |st| sparkline(&metric, &st.trend)));
                }
                if shape == Shape::Distribution {
                    row.push(stats.map_or("-".into(), |st| or_dash(&st.trace_id)));
                }
                row.push(names.name(s));
                row
            })
            .collect();
        table(&mut out, "", &headers, rows);
        if group.len() > limit {
            writeln!(
                out,
                "({} more series; pass --limit to show more)",
                group.len() - limit
            )
            .unwrap();
        }
    }
    out
}

/// `s` with its control characters escaped, so the app's strings cannot drive
/// the terminal.
fn clean(s: &str) -> String {
    crate::term::escape_controls(s)
}

fn clean_all(strings: &mut [String]) {
    for s in strings {
        *s = clean(s);
    }
}

fn clean_descriptor(m: &v3::MetricDescriptor) -> v3::MetricDescriptor {
    let mut m = m.clone();
    for s in [
        &mut m.service,
        &mut m.scope,
        &mut m.name,
        &mut m.unit,
        &mut m.description,
    ] {
        *s = clean(s);
    }
    clean_all(&mut m.services);
    clean_all(&mut m.scopes);
    m
}

fn clean_stats(st: &v3::MetricStats) -> v3::MetricStats {
    v3::MetricStats {
        trace_id: clean(&st.trace_id),
        ..st.clone()
    }
}

fn clean_summary(m: &v3::MetricSummary) -> v3::MetricSummary {
    v3::MetricSummary {
        metric: m.metric.as_option().map(clean_descriptor).into(),
        stats: m.stats.as_option().map(clean_stats).into(),
        ..m.clone()
    }
}

fn clean_series(s: &v3::MetricSeries) -> v3::MetricSeries {
    let mut s = v3::MetricSeries {
        metric: s.metric.as_option().map(clean_descriptor).into(),
        stats: s.stats.as_option().map(clean_stats).into(),
        ..s.clone()
    };
    for l in &mut s.attributes {
        l.key = clean(&l.key);
        l.value = clean(&l.value);
    }
    for e in s.points.iter_mut().flat_map(|p| p.exemplars.iter_mut()) {
        e.trace_id = clean(&e.trace_id);
        e.span_id = clean(&e.span_id);
    }
    s
}

/// `series` by metric, in their order: one for each name of each kind and
/// unit, whichever services and scopes record it.
fn by_metric(series: &[v3::MetricSeries]) -> Vec<(v3::MetricDescriptor, Vec<&v3::MetricSeries>)> {
    let mut metrics: Vec<(v3::MetricDescriptor, Vec<&v3::MetricSeries>)> = Vec::new();
    for s in series {
        let Some(metric) = s.metric.as_option() else {
            continue;
        };
        let key = v3::MetricDescriptor {
            service: String::new(),
            services: Vec::new(),
            scope: String::new(),
            scopes: Vec::new(),
            description: String::new(),
            ..metric.clone()
        };
        match metrics.iter_mut().find(|(k, _)| *k == key) {
            Some((_, group)) => group.push(s),
            None => metrics.push((key, vec![s])),
        }
    }
    metrics
}

/// What a metric's header says records `group`, its series: `service x` or
/// `services x, y`, then `scope x` or `scopes x, y`; neither for none.
fn recorded_by(group: &[&v3::MetricSeries]) -> Vec<String> {
    let metrics = || group.iter().filter_map(|s| s.metric.as_option());
    let services: BTreeSet<&str> = metrics()
        .flat_map(|m| m.services.iter().map(String::as_str))
        .filter(|s| !s.is_empty())
        .collect();
    let scopes: BTreeSet<&str> = metrics()
        .flat_map(|m| m.scopes.iter().map(String::as_str))
        .filter(|s| !s.is_empty())
        .collect();
    let mut said = Vec::new();
    for (one, several, names) in [
        ("service", "services", services),
        ("scope", "scopes", scopes),
    ] {
        let names: Vec<&str> = names.into_iter().collect();
        match names.len() {
            0 => {}
            1 => said.push(format!("{one} {}", names[0])),
            _ => said.push(format!(
                "{several} {}",
                self::services(&names, HEADER_SERVICES_WIDTH)
            )),
        }
    }
    said
}

/// How the series of one metric are told apart: by the attributes whose values
/// differ between them, an attribute one has and another has not among them.
struct SeriesNames<'a> {
    /// The attributes told apart by.
    differ: BTreeSet<&'a str>,
    /// The keys grouped by, in their order.
    group_by: &'a [String],
}

impl<'a> SeriesNames<'a> {
    fn of(group: &[&'a v3::MetricSeries], group_by: &'a [String]) -> Self {
        let value = |s: &'a v3::MetricSeries, key: &str| {
            s.attributes
                .iter()
                .find(|l| l.key == key)
                .map(|l| l.value.as_str())
        };
        let keys: BTreeSet<&'a str> = group
            .iter()
            .flat_map(|s| s.attributes.iter().map(|l| l.key.as_str()))
            .collect();
        let differ = keys
            .into_iter()
            .filter(|key| {
                let values: BTreeSet<Option<&str>> = group.iter().map(|s| value(s, key)).collect();
                values.len() > 1
            })
            .collect();
        SeriesNames { differ, group_by }
    }

    /// `s`'s `key=value` attributes told apart by, space-separated: the keys
    /// grouped by, in their order, then the rest by key; `-` for none.
    fn name(&self, s: &v3::MetricSeries) -> String {
        let shown = |l: &&v3::Attribute| self.differ.contains(l.key.as_str());
        let mut pairs: Vec<String> = Vec::new();
        for key in self.group_by {
            let attribute = s.attributes.iter().filter(shown).find(|l| &l.key == key);
            pairs.extend(attribute.map(|l| format!("{}={}", l.key, l.value)));
        }
        let mut rest: Vec<&v3::Attribute> = s
            .attributes
            .iter()
            .filter(shown)
            .filter(|l| !self.group_by.contains(&l.key))
            .collect();
        rest.sort_by(|a, b| a.key.cmp(&b.key));
        pairs.extend(rest.iter().map(|l| format!("{}={}", l.key, l.value)));
        if pairs.is_empty() {
            "-".into()
        } else {
            pairs.join(" ")
        }
    }
}

/// What a series did in the window, to order by: a counter's increase, a
/// histogram's count; 0 for a gauge's.
fn activity(s: &v3::MetricSeries) -> f64 {
    s.stats.as_option().map_or(0.0, |st| {
        st.increase
            .or(st.distribution.as_option().map(|d| d.count as f64))
            .unwrap_or(0.0)
    })
}

/// How a metric's stats are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// A monotonic sum's: increase and rate.
    Counter,
    /// A gauge's or up-down counter's: values.
    Level,
    /// A histogram's or summary's: measurements.
    Distribution,
}

fn shape(metric: &v3::MetricDescriptor) -> Shape {
    use v3::MetricKind::*;
    match metric.kind.as_known() {
        Some(METRIC_KIND_SUM) if metric.monotonic => Shape::Counter,
        Some(METRIC_KIND_HISTOGRAM | METRIC_KIND_EXPONENTIAL_HISTOGRAM | METRIC_KIND_SUMMARY) => {
            Shape::Distribution
        }
        _ => Shape::Level,
    }
}

/// A metric's stats in a word or two: a counter's rate, a gauge's or
/// up-down counter's newest value, a histogram's median, 95th percentile
/// and rate.
fn now(metric: &v3::MetricDescriptor, stats: &v3::MetricStats) -> String {
    let unit = match shape(metric) {
        Shape::Counter => metric.unit.as_str(),
        _ => "",
    };
    let rate = stats
        .rate
        .map_or("-".into(), |r| format!("{}/s", rate_amount(r, unit)));
    match shape(metric) {
        Shape::Counter => rate,
        Shape::Level => stats.last.map_or("-".into(), |v| amount(v, &metric.unit)),
        Shape::Distribution => {
            let d = stats.distribution.as_option().cloned().unwrap_or_default();
            let mut parts: Vec<String> = [("p50", d.p50), ("p95", d.p95)]
                .into_iter()
                .filter_map(|(name, v)| Some(format!("{name} {}", amount(v?, &metric.unit))))
                .collect();
            parts.push(rate);
            parts.join("  ")
        }
    }
}

/// `values` as a sparkline, NaN as a blank. A counter's and a histogram's
/// rates are drawn from zero; a gauge's and an up-down counter's from their
/// least.
fn sparkline(metric: &v3::MetricDescriptor, values: &[f64]) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let finite = || values.iter().copied().filter(|v| v.is_finite());
    let (Some(lo), Some(hi)) = (finite().reduce(f64::min), finite().reduce(f64::max)) else {
        return "-".into();
    };
    let lo = if shape(metric) == Shape::Level {
        lo
    } else {
        lo.min(0.0)
    };
    values
        .iter()
        .map(|v| match v {
            v if !v.is_finite() => ' ',
            _ if hi <= lo => {
                if hi == 0.0 {
                    BARS[0]
                } else {
                    BARS[3]
                }
            }
            v => BARS[(((v - lo) / (hi - lo)) * 7.0).round() as usize],
        })
        .collect()
}

/// `v` of `unit`: a time as µs, ms or s, bytes as B, KiB, MiB or GiB, any
/// other as a number.
fn amount(v: f64, unit: &str) -> String {
    let secs = match unit {
        "s" => 1.0,
        "ms" => 1e-3,
        "us" | "µs" => 1e-6,
        "ns" => 1e-9,
        "By" => return bytes(v),
        _ => return compact(v),
    };
    let secs = v * secs;
    if secs == 0.0 {
        return "0".into();
    }
    let (scale, suffix) = match secs.abs() {
        s if s < 1e-3 => (1e6, "µs"),
        s if s < 1.0 => (1e3, "ms"),
        _ => (1.0, "s"),
    };
    format!("{}{suffix}", compact(secs * scale))
}

/// A rate per second of `unit`, without the `/s`: a duration's as a
/// duration, bytes' as bytes, any other's scaled by an SI prefix.
fn rate_amount(r: f64, unit: &str) -> String {
    match unit {
        "s" | "ms" | "us" | "µs" | "ns" | "By" => amount(r, unit),
        _ => si(r),
    }
}

/// `n` as [`compact`] shows it, scaled by an SI prefix from `n` to `T` but
/// from 0.01 to 1000: `3.4m`, `12k`.
fn si(n: f64) -> String {
    const PREFIXES: [(f64, &str); 7] = [
        (1e12, "T"),
        (1e9, "G"),
        (1e6, "M"),
        (1e3, "k"),
        (1e-2, ""),
        (1e-3, "m"),
        (1e-6, "µ"),
    ];
    let a = n.abs();
    if a == 0.0 || !a.is_finite() {
        return compact(n);
    }
    let (scale, prefix) =
        PREFIXES
            .iter()
            .find(|(scale, _)| a >= *scale)
            .map_or((1e-9, "n"), |&(scale, prefix)| match prefix {
                "" => (1.0, ""),
                _ => (scale, prefix),
            });
    format!("{}{prefix}", compact(n / scale))
}

fn bytes(v: f64) -> String {
    let mut scaled = v;
    for suffix in ["B", "KiB", "MiB", "GiB"] {
        if scaled.abs() < 1024.0 || suffix == "GiB" {
            return format!("{}{suffix}", compact(scaled));
        }
        scaled /= 1024.0;
    }
    unreachable!()
}

/// A number to a precision a glance needs: whole from 10 on, a decimal from
/// 1, two below.
fn compact(n: f64) -> String {
    let s = match n.abs() {
        a if a >= 10.0 || a == 0.0 => format!("{n:.0}"),
        a if a >= 1.0 => format!("{n:.1}"),
        a if a >= 0.01 => format!("{n:.2}"),
        _ => return num(n),
    };
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

/// A duration as its largest whole unit: `5m`, `90s`, `1h`.
fn span(d: Duration) -> String {
    let secs = d.as_secs();
    match secs {
        s if s > 0 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s > 0 && s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// Renders a metric's series: for each metric of the name (one for each
/// kind and unit reporting it), a header (name, kind, unit, services,
/// scopes, then its description), then each series' attributes whose values
/// differ between them and its points, one per line, their times in UTC. A
/// cumulative counter's points show the rate per second since the point
/// before; a histogram's show their count, sum, minimum, maximum, estimated
/// median and 95th percentile, and the trace of their first exemplar.
pub fn render_points(series: &[v3::MetricSeries]) -> String {
    let series: Vec<v3::MetricSeries> = series.iter().map(clean_series).collect();
    let series = series.as_slice();
    let mut out = String::new();
    for (i, (metric, group)) in by_metric(series).into_iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let mut header = vec![metric.name.clone(), kind(&metric)];
        header.extend((!metric.unit.is_empty()).then(|| metric.unit.clone()));
        header.extend(recorded_by(&group));
        writeln!(out, "{}", header.join("  ")).unwrap();
        let description = group
            .iter()
            .filter_map(|s| s.metric.as_option())
            .map(|m| m.description.trim())
            .find(|d| !d.is_empty());
        if let Some(description) = description {
            writeln!(out, "{description}").unwrap();
        }
        let names = SeriesNames::of(&group, &[]);
        for s in &group {
            out.push('\n');
            writeln!(out, "{}", names.name(s)).unwrap();
            points(&mut out, &metric, &s.points);
        }
    }
    out
}

fn points(out: &mut String, metric: &v3::MetricDescriptor, points: &[v3::MetricPoint]) {
    let value = |p: &v3::MetricPoint| p.value.as_option().and_then(|v| v.value.clone());
    let distributions = points
        .iter()
        .any(|p| matches!(value(p), Some(Value::Distribution(_))));
    if distributions {
        let rows = points
            .iter()
            .map(|p| {
                let d = match value(p) {
                    Some(Value::Distribution(d)) => *d,
                    _ => Default::default(),
                };
                let trace = p
                    .exemplars
                    .iter()
                    .find(|e| !e.trace_id.is_empty())
                    .map_or("-".into(), |e| e.trace_id.clone());
                vec![
                    time(p.time_unix_nanos),
                    d.count.to_string(),
                    opt(d.sum),
                    opt(d.min),
                    opt(d.max),
                    opt(d.p50),
                    opt(d.p95),
                    trace,
                ]
            })
            .collect();
        let headers = [
            "TIME (UTC)",
            "COUNT",
            "SUM",
            "MIN",
            "MAX",
            "P50",
            "P95",
            "EXEMPLAR TRACE",
        ];
        table(out, "  ", &headers, rows);
        return;
    }

    let number = |p: &v3::MetricPoint| match value(p) {
        Some(Value::Number(n)) => Some(n),
        _ => None,
    };
    let counter = metric.kind.as_known() == Some(v3::MetricKind::METRIC_KIND_SUM)
        && metric.monotonic
        && metric.temporality.as_known()
            == Some(v3::MetricTemporality::METRIC_TEMPORALITY_CUMULATIVE);
    let rows = points
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let mut row = vec![time(p.time_unix_nanos), opt(number(p))];
            if counter {
                let rate = i
                    .checked_sub(1)
                    .map(|i| &points[i])
                    .and_then(|prev| rate(prev, number(prev)?, p, number(p)?));
                row.push(rate.map_or("-".into(), |r| rate_amount(r, &metric.unit)));
            }
            row
        })
        .collect();
    let headers: &[&str] = if counter {
        &["TIME (UTC)", "VALUE", "RATE/s"]
    } else {
        &["TIME (UTC)", "VALUE"]
    };
    table(out, "  ", headers, rows);
}

/// The rate per second a cumulative counter grew at from `prev` to `p`;
/// `None` across a reset (a new start, or a smaller value).
fn rate(prev: &v3::MetricPoint, from: f64, p: &v3::MetricPoint, to: f64) -> Option<f64> {
    let secs = p.time_unix_nanos.checked_sub(prev.time_unix_nanos)? as f64 / 1e9;
    if p.start_unix_nanos == prev.start_unix_nanos && to >= from && secs > 0.0 {
        Some((to - from) / secs)
    } else {
        None
    }
}

/// What kind of instrument reports a metric like this: `counter`,
/// `updowncounter`, `gauge`, `histogram`, `exphistogram`, `summary`; delta
/// temporality is said.
fn kind(metric: &v3::MetricDescriptor) -> String {
    use v3::MetricKind::*;
    let kind = match metric.kind.as_known() {
        Some(METRIC_KIND_SUM) if metric.monotonic => "counter",
        Some(METRIC_KIND_SUM) => "updowncounter",
        Some(METRIC_KIND_GAUGE) => "gauge",
        Some(METRIC_KIND_HISTOGRAM) => "histogram",
        Some(METRIC_KIND_EXPONENTIAL_HISTOGRAM) => "exphistogram",
        Some(METRIC_KIND_SUMMARY) => "summary",
        _ => "unknown",
    };
    match metric.temporality.as_known() {
        Some(v3::MetricTemporality::METRIC_TEMPORALITY_DELTA) => format!("{kind} (delta)"),
        _ => kind.to_string(),
    }
}

fn time(nanos: u64) -> String {
    chrono::DateTime::from_timestamp_nanos(nanos as i64)
        .format("%H:%M:%S%.3f")
        .to_string()
}

fn opt(v: Option<f64>) -> String {
    v.map_or("-".into(), num)
}

/// The widest the services of a metric are in the list.
const SERVICES_WIDTH: usize = 30;
/// The widest the services or scopes of a metric are in its header.
const HEADER_SERVICES_WIDTH: usize = 48;

/// `names` joined with `, ` in at most `width` characters: the last that
/// fits in part cut with `…`, `+N` counting those that don't fit at all.
/// The first is always shown, cut if it must be.
fn services(names: &[impl AsRef<str>], width: usize) -> String {
    let len = |s: &str| s.chars().count();
    let mut out = String::new();
    for (i, name) in names.iter().enumerate() {
        let name = name.as_ref();
        let sep = if i == 0 { "" } else { ", " };
        let hidden = names.len() - i - 1;
        let more = if hidden > 0 {
            format!(" +{hidden}")
        } else {
            String::new()
        };
        if len(&out) + len(sep) + len(name) + len(&more) <= width {
            out.push_str(sep);
            out.push_str(name);
            continue;
        }
        // Room for part of it and `…`.
        let room = width.saturating_sub(len(&out) + len(sep) + len(&more) + 1);
        if room >= 2 || i == 0 {
            out.push_str(sep);
            out.extend(name.chars().take(room.max(1)));
            out.push('…');
            out.push_str(&more);
        } else {
            write!(out, " +{}", hidden + 1).unwrap();
        }
        break;
    }
    out
}

fn or_dash(s: &str) -> String {
    if s.is_empty() {
        "-".into()
    } else {
        s.to_string()
    }
}

/// A number to four significant digits, without trailing zeros; a whole
/// number as it is.
fn num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        return format!("{n:.0}");
    }
    if n == 0.0 || !n.is_finite() {
        return n.to_string();
    }
    let decimals = (3 - n.abs().log10().floor() as i32).clamp(0, 12) as usize;
    let s = format!("{n:.decimals$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

/// Writes `rows` under `headers` in left-aligned columns two spaces apart,
/// each line after `indent`.
fn table(out: &mut String, indent: &str, headers: &[&str], rows: Vec<Vec<String>>) {
    let headers: Vec<String> = headers.iter().map(|h| h.to_string()).collect();
    let widths = widths(std::iter::once(&headers).chain(&rows));
    for row in std::iter::once(&headers).chain(&rows) {
        line(out, indent, row, &widths);
    }
}

/// The width of each column of `rows`: its widest cell's.
fn widths<'a>(rows: impl IntoIterator<Item = &'a Vec<String>>) -> Vec<usize> {
    let mut widths: Vec<usize> = Vec::new();
    for row in rows {
        widths.resize(widths.len().max(row.len()), 0);
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    widths
}

/// Writes `row` after `indent`, its cells padded to `widths` two spaces
/// apart.
fn line(out: &mut String, indent: &str, row: &[String], widths: &[usize]) {
    let mut line = indent.to_string();
    for (cell, w) in row.iter().zip(widths) {
        write!(line, "{cell:<w$}  ").unwrap();
    }
    writeln!(out, "{}", line.trim_end()).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use v3::MetricKind::*;
    use v3::MetricTemporality::*;

    const S: u64 = 1_000_000_000;
    /// 14:02:05 UTC.
    const T: u64 = (14 * 3600 + 2 * 60 + 5) * S;

    fn descriptor(name: &str, kind: v3::MetricKind, unit: &str) -> v3::MetricDescriptor {
        v3::MetricDescriptor {
            service: "orders".into(),
            services: vec!["orders".into()],
            scope: "shop".into(),
            scopes: vec!["shop".into()],
            name: name.into(),
            kind: kind.into(),
            unit: unit.into(),
            temporality: if kind == METRIC_KIND_GAUGE {
                METRIC_TEMPORALITY_UNSPECIFIED.into()
            } else {
                METRIC_TEMPORALITY_CUMULATIVE.into()
            },
            monotonic: kind == METRIC_KIND_SUM,
            ..Default::default()
        }
    }

    fn number(n: f64) -> v3::MetricValue {
        v3::MetricValue {
            value: Some(Value::Number(n)),
            ..Default::default()
        }
    }

    fn distribution(count: u64, sum: f64, p50: f64, p95: f64) -> v3::MetricValue {
        v3::MetricValue {
            value: Some(Value::from(v3::Distribution {
                count,
                sum: Some(sum),
                min: Some(0.004),
                max: Some(0.09),
                p50: Some(p50),
                p95: Some(p95),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn point(start: u64, time: u64, value: v3::MetricValue) -> v3::MetricPoint {
        v3::MetricPoint {
            start_unix_nanos: start,
            time_unix_nanos: time,
            value: Some(value).into(),
            ..Default::default()
        }
    }

    fn attribute(key: &str, value: &str) -> v3::Attribute {
        v3::Attribute {
            key: key.into(),
            value: value.into(),
            ..Default::default()
        }
    }

    /// A shared or global Encore metric of `services`, merged across them.
    fn encore(
        name: &str,
        kind: v3::MetricKind,
        unit: &str,
        services: &[&str],
    ) -> v3::MetricDescriptor {
        v3::MetricDescriptor {
            service: String::new(),
            services: services.iter().map(|s| s.to_string()).collect(),
            scope: "encore".into(),
            scopes: vec!["encore".into()],
            ..descriptor(name, kind, unit)
        }
    }

    const VIEW: View = View {
        window: Duration::from_secs(300),
        trend: true,
    };

    fn stats(rate: f64, trend: &[f64]) -> v3::MetricStats {
        v3::MetricStats {
            increase: Some(rate * 300.0),
            rate: Some(rate),
            trend: trend.to_vec(),
            ..Default::default()
        }
    }

    fn histogram_stats(count: u64, p50: f64, p95: f64, trend: &[f64]) -> v3::MetricStats {
        v3::MetricStats {
            rate: Some(count as f64 / 300.0),
            distribution: Some(v3::Distribution {
                count,
                p50: Some(p50),
                p95: Some(p95),
                p99: Some(p95 * 1.5),
                max: Some(p95 * 2.0),
                ..Default::default()
            })
            .into(),
            trend: trend.to_vec(),
            ..Default::default()
        }
    }

    fn level_stats(last: f64, min: f64, max: f64, trend: &[f64]) -> v3::MetricStats {
        v3::MetricStats {
            last: Some(last),
            min: Some(min),
            max: Some(max),
            trend: trend.to_vec(),
            ..Default::default()
        }
    }

    fn summary(
        metric: v3::MetricDescriptor,
        series_count: u64,
        stats: Option<v3::MetricStats>,
        built_in: bool,
    ) -> v3::MetricSummary {
        v3::MetricSummary {
            metric: Some(metric).into(),
            series_count,
            stats: stats.into(),
            built_in,
            ..Default::default()
        }
    }

    /// A metric each of `services` records, as its own.
    fn own(
        name: &str,
        kind: v3::MetricKind,
        unit: &str,
        scope: &str,
        services: &[&str],
    ) -> v3::MetricDescriptor {
        v3::MetricDescriptor {
            service: match services {
                [one] => one.to_string(),
                _ => String::new(),
            },
            services: services.iter().map(|s| s.to_string()).collect(),
            scope: scope.into(),
            scopes: vec![scope.into()],
            ..descriptor(name, kind, unit)
        }
    }

    #[test]
    fn lists_app_metrics_then_built_in_ones() {
        let all = ["go", "python", "rust", "typescript"];
        let duration = "http.server.request.duration";
        // As the daemon orders them: by name.
        let metrics = [
            summary(
                own(
                    "db.client.operation.duration",
                    METRIC_KIND_HISTOGRAM,
                    "s",
                    "encore",
                    &all[..3],
                ),
                3,
                Some(histogram_stats(42, 0.0012, 0.0045, &[1.0, 2.0, 2.0, 1.0])),
                true,
            ),
            summary(
                v3::MetricDescriptor {
                    monotonic: false,
                    ..own(
                        "encore.process.memory.usage",
                        METRIC_KIND_SUM,
                        "By",
                        "encore-supervisor",
                        &all,
                    )
                },
                4,
                Some(level_stats(
                    52_428_800.0,
                    50e6,
                    53e6,
                    &[50e6, 51e6, 53e6, 52e6],
                )),
                true,
            ),
            summary(
                own(
                    "go.greetings",
                    METRIC_KIND_SUM,
                    "{greeting}",
                    "encore",
                    &["go"],
                ),
                1,
                Some(stats(0.3, &[0.0, 0.1, 0.4, 0.3])),
                false,
            ),
            summary(
                encore("greeting.size", METRIC_KIND_HISTOGRAM, "By", &["rust"]),
                1,
                Some(histogram_stats(60, 42.0, 88.0, &[0.2, 0.2, 0.2, 0.2])),
                false,
            ),
            summary(
                encore("greetings.served", METRIC_KIND_SUM, "{greeting}", &all),
                3,
                Some(stats(1.2, &[0.2, 0.5, 1.0, 1.6])),
                false,
            ),
            // The gateway's and the app's own of the same name, as one.
            summary(
                v3::MetricDescriptor {
                    scope: String::new(),
                    scopes: vec!["app".into(), "encore-gateway".into()],
                    ..own(duration, METRIC_KIND_HISTOGRAM, "s", "", &all)
                },
                11,
                Some(histogram_stats(270, 0.003, 0.021, &[0.8, 0.9, 1.0, 0.9])),
                false,
            ),
            // Declared, with no data yet.
            summary(
                encore(
                    "python.greetings",
                    METRIC_KIND_SUM,
                    "{greeting}",
                    &["python"],
                ),
                0,
                None,
                false,
            ),
            summary(
                own("queue.depth", METRIC_KIND_GAUGE, "", "shop", &["billing"]),
                1,
                Some(level_stats(7.5, 2.0, 9.0, &[f64::NAN, 2.0, 9.0, 7.5])),
                false,
            ),
        ];
        let out = render_list(&metrics, VIEW);
        assert_eq!(
            out,
            "APP METRICS                                                                                                                last 5m\n\
             NAME                          KIND           UNIT        SERVICES                      SERIES  NOW                           TREND\n\
             go.greetings                  counter        {greeting}  go                            1       0.3/s                         ▁▃█▆\n\
             greeting.size                 histogram      By          rust                          1       p50 42B  p95 88B  0.2/s       ████\n\
             greetings.served              counter        {greeting}  go, python, rust, typescript  3       1.2/s                         ▂▃▅█\n\
             http.server.request.duration  histogram      s           go, python, rust, typescript  11      p50 3ms  p95 21ms  0.9/s      ▇▇█▇\n\
             python.greetings              counter        {greeting}  python                        0       -                             -\n\
             queue.depth                   gauge          -           billing                       1       7.5                            ▁█▇\n\
             \n\
             BUILT-IN\n\
             db.client.operation.duration  histogram      s           go, python, rust              3       p50 1.2ms  p95 4.5ms  0.14/s  ▅██▅\n\
             encore.process.memory.usage   updowncounter  By          go, python, rust, typescript  4       50MiB                         ▁▃█▆\n"
        );

        // No trend where stdout cannot draw it.
        let plain = render_list(
            &metrics[2..3],
            View {
                trend: false,
                ..VIEW
            },
        );
        assert_eq!(
            plain,
            "APP METRICS                                        last 5m\n\
             NAME          KIND     UNIT        SERVICES  SERIES  NOW\n\
             go.greetings  counter  {greeting}  go        1       0.3/s\n"
        );
    }

    #[test]
    fn a_histograms_series_show_the_attributes_that_differ() {
        let mut metric = own(
            "http.server.request.duration",
            METRIC_KIND_HISTOGRAM,
            "s",
            "encore-gateway",
            &["go", "python"],
        );
        metric.description = "Duration of HTTP server requests.".into();
        let series = |service: &str, route: &str, stats: v3::MetricStats| v3::MetricSeries {
            metric: Some(metric.clone()).into(),
            attributes: vec![
                attribute("http.request.method", "GET"),
                attribute("http.route", route),
                attribute("otel.scope.name", "encore-gateway"),
                attribute("service.name", service),
            ],
            stats: Some(stats).into(),
            ..Default::default()
        };
        let mut traced = histogram_stats(212, 0.002, 0.009, &[2.0, 3.0, 5.0, 3.0]);
        traced.trace_id = "4bf92f3577b34da6a3ce929d0e0e4736".into();
        let all = [
            series(
                "go",
                "/whoami",
                histogram_stats(14, 0.0008, 0.0011, &[0.0, 1.0, 0.0, 0.0]),
            ),
            series("go", "/greet/:name", traced),
            series(
                "python",
                "/",
                histogram_stats(90, 0.0151, 0.0402, &[1.0, 1.0, 1.0, 1.0]),
            ),
        ];
        let out = render_stats(&all, VIEW, 20, &[]);
        assert_eq!(
            out,
            "http.server.request.duration · histogram · s · services go, python · scope encore-gateway · last 5m\n\
             \x20 Duration of HTTP server requests.\n\
             \n\
             COUNT  RATE    P50    P95    P99    MAX    TREND  EXEMPLAR TRACE                    SERIES\n\
             212    0.71/s  2ms    9ms    13ms   18ms   ▄▅█▅   4bf92f3577b34da6a3ce929d0e0e4736  http.route=/greet/:name service.name=go\n\
             90     0.3/s   15ms   40ms   60ms   80ms   ████   -                                 http.route=/ service.name=python\n\
             14     0.05/s  800µs  1.1ms  1.6ms  2.2ms  ▁█▁▁   -                                 http.route=/whoami service.name=go\n"
        );

        // The keys grouped by first, in their order.
        let plain = View {
            trend: false,
            ..VIEW
        };
        let grouped = render_stats(
            &all,
            plain,
            20,
            &["service.name".into(), "http.route".into()],
        );
        assert!(
            grouped.contains("  service.name=python http.route=/\n"),
            "{grouped}"
        );

        // One series: no attribute differs.
        let one = render_stats(&all[2..], plain, 20, &[]);
        assert_eq!(
            one,
            "http.server.request.duration · histogram · s · services go, python · scope encore-gateway · last 5m\n\
             \x20 Duration of HTTP server requests.\n\
             \n\
             COUNT  RATE   P50   P95   P99   MAX   EXEMPLAR TRACE  SERIES\n\
             90     0.3/s  15ms  40ms  60ms  80ms  -               -\n"
        );

        // At most `limit`, the most active.
        let out = render_stats(&all, plain, 1, &[]);
        assert!(
            out.ends_with("(2 more series; pass --limit to show more)\n"),
            "{out}"
        );
    }

    #[test]
    fn a_counters_series_show_their_increase_and_rate() {
        let metric = encore(
            "greetings.served",
            METRIC_KIND_SUM,
            "{greeting}",
            &["go", "python"],
        );
        let series = |language: &str, stats: Option<v3::MetricStats>| v3::MetricSeries {
            metric: Some(metric.clone()).into(),
            attributes: vec![
                attribute("language", language),
                attribute("otel.scope.name", "encore"),
            ],
            stats: stats.into(),
            ..Default::default()
        };
        let out = render_stats(
            &[
                series("en", Some(stats(1.2, &[1.0, 1.0, 2.0, 1.0]))),
                // Nothing in the window.
                series("fr", None),
            ],
            VIEW,
            20,
            &[],
        );
        assert_eq!(
            out,
            "greetings.served · counter · {greeting} · services go, python · scope encore · last 5m\n\
             \n\
             TOTAL  RATE   TREND  SERIES\n\
             360    1.2/s  ▅▅█▅   language=en\n\
             -      -      -      language=fr\n"
        );
    }

    #[test]
    fn a_gauges_series_show_their_values() {
        let metric = encore("pool.size", METRIC_KIND_GAUGE, "", &["go", "python"]);
        let series = |service: &str, stats| v3::MetricSeries {
            metric: Some(metric.clone()).into(),
            attributes: vec![
                attribute("otel.scope.name", "encore"),
                attribute("service.name", service),
            ],
            stats: Some(stats).into(),
            ..Default::default()
        };
        let out = render_stats(
            &[
                series("go", level_stats(2.5, 1.0, 4.0, &[f64::NAN, 1.0, 4.0, 2.5])),
                series("python", level_stats(4.0, 4.0, 4.0, &[4.0, 4.0, 4.0, 4.0])),
            ],
            View {
                window: Duration::from_secs(90),
                ..VIEW
            },
            20,
            &[],
        );
        assert_eq!(
            out,
            "pool.size · gauge · services go, python · scope encore · last 90s\n\
             \n\
             LAST  MIN  MAX  TREND  SERIES\n\
             2.5   1    4     ▁█▅   service.name=go\n\
             4     4    4    ▄▄▄▄   service.name=python\n"
        );
    }

    #[test]
    fn amounts_are_in_their_units() {
        assert_eq!(amount(0.000043, "s"), "43µs");
        assert_eq!(amount(0.0042, "s"), "4.2ms");
        assert_eq!(amount(1.5, "s"), "1.5s");
        assert_eq!(amount(250.0, "ms"), "250ms");
        assert_eq!(amount(1536.0, "By"), "1.5KiB");
        assert_eq!(amount(0.7333, "{request}"), "0.73");
        assert_eq!(amount(212.4, ""), "212");
        assert_eq!(span(Duration::from_secs(3600)), "1h");
    }

    #[test]
    fn rates_are_scaled() {
        assert_eq!(rate_amount(0.00003384, "s"), "34µs");
        assert_eq!(rate_amount(1.5, "s"), "1.5s");
        assert_eq!(rate_amount(2048.0, "By"), "2KiB");
        assert_eq!(rate_amount(0.3, "{request}"), "0.3");
        assert_eq!(rate_amount(0.0034, "{request}"), "3.4m");
        assert_eq!(rate_amount(0.00003384, ""), "34µ");
        assert_eq!(rate_amount(12345.0, ""), "12k");
        assert_eq!(rate_amount(2.5e6, ""), "2.5M");
        assert_eq!(rate_amount(0.0, ""), "0");
    }

    #[test]
    fn a_counter_of_a_duration_shows_its_rate_as_one_per_second() {
        let metric = descriptor("encore.process.cpu.time", METRIC_KIND_SUM, "s");
        let series = v3::MetricSeries {
            metric: Some(metric.clone()).into(),
            attributes: vec![attribute("encore.cpu.mode", "user")],
            stats: Some(stats(0.00003384, &[1.0, 2.0])).into(),
            ..Default::default()
        };
        let out = render_stats(std::slice::from_ref(&series), VIEW, 20, &[]);
        assert!(out.contains("10ms   34µs/s"), "{out}");
        let listed = summary(metric.clone(), 1, Some(stats(0.00003384, &[])), true);
        let out = render_list(&[listed], VIEW);
        assert!(out.contains(" 34µs/s "), "{out}");
        let out = render_points(&[v3::MetricSeries {
            points: vec![point(1, T, number(2.0)), point(1, T + 5 * S, number(2.5))],
            ..series
        }]);
        assert!(out.ends_with("  100ms\n"), "{out}");
    }

    #[test]
    fn a_metric_of_two_services_in_two_scopes_is_one_table() {
        let metric = v3::MetricDescriptor {
            service: String::new(),
            services: vec!["go".into(), "python".into()],
            scope: String::new(),
            scopes: vec!["app".into(), "encore-gateway".into()],
            ..descriptor("requests", METRIC_KIND_SUM, "{request}")
        };
        let series = |service: &str, scope: &str, rate: f64, extra: Option<v3::Attribute>| {
            let mut attributes = vec![
                attribute("method", "GET"),
                attribute("otel.scope.name", scope),
                attribute("service.name", service),
            ];
            attributes.extend(extra);
            v3::MetricSeries {
                metric: Some(metric.clone()).into(),
                attributes,
                stats: Some(stats(rate, &[])).into(),
                ..Default::default()
            }
        };
        let plain = View {
            trend: false,
            ..VIEW
        };
        let all = [
            series("go", "app", 3.0, Some(attribute("tier", "gold"))),
            series("go", "encore-gateway", 2.0, None),
            series("python", "app", 1.5, None),
            series("python", "encore-gateway", 1.0, None),
        ];
        let out = render_stats(&all, plain, 20, &[]);
        assert_eq!(
            out,
            "requests · counter · {request} · services go, python · scopes app, encore-gateway · last 5m\n\
             \n\
             TOTAL  RATE   SERIES\n\
             900    3/s    otel.scope.name=app service.name=go tier=gold\n\
             600    2/s    otel.scope.name=encore-gateway service.name=go\n\
             450    1.5/s  otel.scope.name=app service.name=python\n\
             300    1/s    otel.scope.name=encore-gateway service.name=python\n"
        );

        // Grouped by scope: its scope at its place among the keys.
        let out = render_stats(&all[1..], plain, 20, &["otel.scope.name".into()]);
        assert!(
            out.contains("  otel.scope.name=encore-gateway service.name=go\n"),
            "{out}"
        );

        // The same with their points.
        let points = render_points(&all[..2]);
        assert_eq!(
            points,
            "requests  counter  {request}  services go, python  scopes app, encore-gateway\n\
             \n\
             otel.scope.name=app tier=gold\n\
             \x20 TIME (UTC)  VALUE  RATE/s\n\
             \n\
             otel.scope.name=encore-gateway\n\
             \x20 TIME (UTC)  VALUE  RATE/s\n"
        );
    }

    #[test]
    fn a_shared_metric_is_merged_or_split_by_service() {
        let mut metric = encore(
            "greetings",
            METRIC_KIND_SUM,
            "{greeting}",
            &["go", "python"],
        );
        metric.description = "Greetings sent.".into();
        let series = |service: Option<&str>, points| v3::MetricSeries {
            metric: Some(metric.clone()).into(),
            attributes: [attribute("language", "en")]
                .into_iter()
                .chain(service.map(|s| attribute("service.name", s)))
                .collect(),
            points,
            ..Default::default()
        };
        let merged = render_points(&[series(
            None,
            vec![point(1, T, number(3.0)), point(1, T + 5 * S, number(5.0))],
        )]);
        assert_eq!(
            merged,
            "greetings  counter  {greeting}  services go, python  scope encore\n\
             Greetings sent.\n\
             \n\
             -\n\
             \x20 TIME (UTC)    VALUE  RATE/s\n\
             \x20 14:02:05.000  3      -\n\
             \x20 14:02:10.000  5      0.4\n"
        );
        let by_service = render_points(&[
            series(Some("go"), vec![point(1, T, number(1.0))]),
            series(Some("python"), vec![point(1, T, number(2.0))]),
        ]);
        assert_eq!(
            by_service,
            "greetings  counter  {greeting}  services go, python  scope encore\n\
             Greetings sent.\n\
             \n\
             service.name=go\n\
             \x20 TIME (UTC)    VALUE  RATE/s\n\
             \x20 14:02:05.000  1      -\n\
             \n\
             service.name=python\n\
             \x20 TIME (UTC)    VALUE  RATE/s\n\
             \x20 14:02:05.000  2      -\n"
        );
    }

    #[test]
    fn a_counter_shows_its_rate_between_points() {
        let mut metric = descriptor("orders.placed", METRIC_KIND_SUM, "{order}");
        metric.description = "Orders placed.".into();
        let series = |status: &str, points| v3::MetricSeries {
            metric: Some(metric.clone()).into(),
            attributes: vec![attribute("status", status)],
            points,
            ..Default::default()
        };
        let out = render_points(&[
            series(
                "open",
                vec![
                    point(1, T, number(3.0)),
                    point(1, T + 5 * S, number(5.0)),
                    point(1, T + 10 * S, number(8.0)),
                    // Restarted.
                    point(T + 11 * S, T + 15 * S, number(1.0)),
                ],
            ),
            series("paid", vec![point(1, T, number(4.0))]),
        ]);
        assert_eq!(
            out,
            "orders.placed  counter  {order}  service orders  scope shop\n\
             Orders placed.\n\
             \n\
             status=open\n\
             \x20 TIME (UTC)    VALUE  RATE/s\n\
             \x20 14:02:05.000  3      -\n\
             \x20 14:02:10.000  5      0.4\n\
             \x20 14:02:15.000  8      0.6\n\
             \x20 14:02:20.000  1      -\n\
             \n\
             status=paid\n\
             \x20 TIME (UTC)    VALUE  RATE/s\n\
             \x20 14:02:05.000  4      -\n"
        );
    }

    #[test]
    fn a_histogram_shows_its_distribution_and_trace() {
        let mut first = point(1, T, distribution(12, 0.31, 0.018, 0.071));
        first.exemplars.push(v3::MetricExemplar {
            trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".into(),
            ..Default::default()
        });
        let mut metric = descriptor("http.server.request.duration", METRIC_KIND_HISTOGRAM, "s");
        metric.temporality = METRIC_TEMPORALITY_DELTA.into();
        let out = render_points(&[v3::MetricSeries {
            metric: Some(metric).into(),
            attributes: vec![attribute("http.route", "/orders/:id")],
            points: vec![
                first,
                point(1, T + 5 * S, distribution(20, 0.47, 0.016, 0.066)),
            ],
            ..Default::default()
        }]);
        assert_eq!(
            out,
            "http.server.request.duration  histogram (delta)  s  service orders  scope shop\n\
             \n\
             -\n\
             \x20 TIME (UTC)    COUNT  SUM   MIN    MAX   P50    P95    EXEMPLAR TRACE\n\
             \x20 14:02:05.000  12     0.31  0.004  0.09  0.018  0.071  4bf92f3577b34da6a3ce929d0e0e4736\n\
             \x20 14:02:10.000  20     0.47  0.004  0.09  0.016  0.066  -\n"
        );
    }

    #[test]
    fn a_gauge_without_attributes_shows_its_values() {
        let out = render_points(&[v3::MetricSeries {
            metric: Some(descriptor("queue.depth", METRIC_KIND_GAUGE, "")).into(),
            points: vec![point(0, T, number(2.5))],
            ..Default::default()
        }]);
        assert_eq!(
            out,
            "queue.depth  gauge  service orders  scope shop\n\
             \n\
             -\n\
             \x20 TIME (UTC)    VALUE\n\
             \x20 14:02:05.000  2.5\n"
        );
    }

    #[test]
    fn services_fit_their_width() {
        let names = ["go", "python", "rust", "typescript"];
        assert_eq!(services(&names[..0], 20), "");
        assert_eq!(services(&names[..1], 20), "go");
        assert_eq!(services(&names, 28), "go, python, rust, typescript");
        // The last that fits in part is cut; those that don't are counted.
        assert_eq!(services(&names, 24), "go, python, rust, types…");
        assert_eq!(services(&names, 20), "go, python, rust +1");
        assert_eq!(services(&names, 16), "go, python +2");
        assert_eq!(services(&names, 10), "go, py… +2");
        // One is always shown, cut if it must be.
        assert_eq!(services(&["typescript", "go"], 8), "type… +1");
        assert_eq!(services(&["typescript", "go"], 2), "t… +1");
    }

    #[test]
    fn a_window_past_what_is_kept_is_noted() {
        assert_eq!(retention_note(Duration::from_secs(3600)), None);
        assert_eq!(
            retention_note(Duration::from_secs(2 * 3600)).as_deref(),
            Some("metrics are kept for 1h: stats cover the last 1h, not 2h")
        );
    }

    #[test]
    fn control_characters_from_the_app_are_escaped() {
        let hostile = "x\x1b]8;;http://e.vil\x07\x1b[2J\u{9b}31m\x7f\r\nµ✓";
        let mut metric = own(
            "q\x1b[31m",
            METRIC_KIND_HISTOGRAM,
            hostile,
            hostile,
            &[hostile],
        );
        metric.description = format!("Depth {hostile}");
        let mut point = point(1, T, distribution(1, 1.0, 1.0, 1.0));
        point.exemplars.push(v3::MetricExemplar {
            trace_id: hostile.into(),
            ..Default::default()
        });
        let mut stats = histogram_stats(1, 1.0, 1.0, &[1.0]);
        stats.trace_id = hostile.into();
        let series = |v: &str| v3::MetricSeries {
            metric: Some(metric.clone()).into(),
            attributes: vec![attribute(hostile, v)],
            points: vec![point.clone()],
            stats: Some(stats.clone()).into(),
            ..Default::default()
        };
        let series = [series(hostile), series("ok")];
        let outs = [
            render_list(
                &[summary(metric.clone(), 1, Some(stats.clone()), false)],
                VIEW,
            ),
            render_stats(&series, VIEW, 10, &[]),
            render_points(&series),
        ];
        for out in outs {
            assert!(
                !out.chars()
                    .any(|c| c.is_control() && c != '\n' || c == '\u{9b}'),
                "{out:?}"
            );
            assert!(out.contains(r"x\u{1b}]8;;http://e.vil\u{7}"), "{out:?}");
            assert!(out.contains("µ✓"), "{out:?}");
        }
    }

    #[test]
    fn numbers_keep_four_significant_digits() {
        assert_eq!(num(17.0), "17");
        assert_eq!(num(0.30000000000000004), "0.3");
        assert_eq!(num(1234.5678), "1235");
        assert_eq!(num(0.000123456), "0.0001235");
        assert_eq!(num(-2.5), "-2.5");
    }
}
