//! Timing spans for profiling a parse, behind the `tracing` feature.
//!
//! [`span!`] opens a span over one phase of the parse (the session's seed
//! steps, each `go list`, the outputs). Without the feature it expands to `()`
//! and its arguments are never evaluated. With it, salsa's own per-query
//! `fetch` spans are compiled in too (`salsa/detailed-trace`).
//!
//! [`Summary`] is a subscriber layer that totals the spans by name and prints a
//! table, which is what `encore-parse --trace` shows.

/// Opens a span until the end of the enclosing scope:
/// `let _span = trace::span!("go_list", module = %dir.display());`.
#[cfg(feature = "tracing")]
macro_rules! span {
    ($($arg:tt)*) => {
        ::tracing::info_span!(target: "encore_parser", $($arg)*).entered()
    };
}

#[cfg(not(feature = "tracing"))]
macro_rules! span {
    ($($arg:tt)*) => {
        ()
    };
}

pub(crate) use span;

#[cfg(feature = "tracing")]
pub use summary::Summary;

#[cfg(feature = "tracing")]
mod summary {
    use std::collections::HashMap;
    use std::fmt::Write as _;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use tracing::Subscriber;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id};
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::Context;
    use tracing_subscriber::registry::LookupSpan;

    /// A layer totalling span time by span name: how often each ran, the
    /// time inside it, and the time inside it but not in a child span.
    ///
    /// Salsa's `fetch` spans are keyed by their query's name (`query parse`),
    /// so with them enabled the table is a per-query profile. A fetch that
    /// hits the cache is counted too; its time is small. Recursive queries
    /// count their time once per level in the inclusive column, so read the
    /// self column for those.
    #[derive(Clone, Default)]
    pub struct Summary {
        stats: Arc<Mutex<HashMap<String, Stat>>>,
    }

    #[derive(Default, Clone)]
    struct Stat {
        count: u64,
        total: Duration,
        own: Duration,
    }

    /// Per-span state, kept in the span's extensions.
    struct Timing {
        key: String,
        entered: Option<Instant>,
        children: Duration,
    }

    impl Summary {
        pub fn new() -> Self {
            Self::default()
        }

        /// The table, longest self time first, limited to `limit` rows.
        pub fn render(&self, limit: usize) -> String {
            let stats = self.stats.lock().unwrap();
            let mut rows: Vec<(&String, &Stat)> = stats.iter().collect();
            rows.sort_by_key(|(_, stat)| std::cmp::Reverse(stat.own));
            let mut out = String::new();
            let _ = writeln!(
                out,
                "{:>10} {:>10} {:>9}  span",
                "self ms", "total ms", "count"
            );
            for (key, stat) in rows.into_iter().take(limit) {
                let _ = writeln!(
                    out,
                    "{:>10.1} {:>10.1} {:>9}  {key}",
                    stat.own.as_secs_f64() * 1000.0,
                    stat.total.as_secs_f64() * 1000.0,
                    stat.count,
                );
            }
            out
        }
    }

    impl<S> Layer<S> for Summary
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
            let meta = attrs.metadata();
            let key = if meta.target().starts_with("salsa") && meta.name() == "fetch" {
                let mut query = QueryField(None);
                attrs.record(&mut query);
                format!("query {}", query.0.as_deref().unwrap_or("?"))
            } else {
                meta.name().to_string()
            };
            if let Some(span) = ctx.span(id) {
                span.extensions_mut().insert(Timing {
                    key,
                    entered: None,
                    children: Duration::ZERO,
                });
            }
        }

        fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
            if let Some(span) = ctx.span(id)
                && let Some(timing) = span.extensions_mut().get_mut::<Timing>()
            {
                timing.entered = Some(Instant::now());
                timing.children = Duration::ZERO;
            }
        }

        fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
            let Some(span) = ctx.span(id) else { return };
            let (key, elapsed, own) = {
                let mut ext = span.extensions_mut();
                let Some(timing) = ext.get_mut::<Timing>() else {
                    return;
                };
                let Some(entered) = timing.entered.take() else {
                    return;
                };
                let elapsed = entered.elapsed();
                (
                    timing.key.clone(),
                    elapsed,
                    elapsed.saturating_sub(timing.children),
                )
            };
            if let Some(parent) = span.parent()
                && let Some(timing) = parent.extensions_mut().get_mut::<Timing>()
            {
                timing.children += elapsed;
            }
            let mut stats = self.stats.lock().unwrap();
            let stat = stats.entry(key).or_default();
            stat.count += 1;
            stat.total += elapsed;
            stat.own += own;
        }
    }

    /// Reads a salsa `fetch` span's `query` field (`parse(Id(1c00))`) as
    /// the query's name.
    struct QueryField(Option<String>);

    impl Visit for QueryField {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "query" {
                let text = format!("{value:?}");
                let name = text.split('(').next().unwrap_or(&text);
                self.0 = Some(name.to_string());
            }
        }
    }
}
