//! The `log` global under host bridges: lines go to the host's handler.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::Fields;
use super::logger::fields;
use crate::telemetry::TraceContext;
use crate::telemetry::logs::current_trace_context;

/// How many lines wait for the first [`set_handler`]; later ones are dropped.
pub const PENDING_CAPACITY: usize = 256;

/// One runtime log line, for the host's logging facade.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub level: log::Level,
    /// The module path, or `file:line`, the line comes from.
    pub target: String,
    pub message: String,
    /// Key-values, `exception.*` ones included; values keep their JSON types.
    pub fields: Fields,
    /// The current span when the line was logged.
    pub trace: Option<TraceContext>,
}

/// Takes runtime lines. Called on the logging thread, any thread, possibly
/// concurrently; must not block, nor log through the runtime.
pub type Handler = Box<dyn Fn(&Line) + Send + Sync>;

enum State {
    /// No handler registered yet: lines wait, up to [`PENDING_CAPACITY`].
    Pending(Vec<Line>),
    /// `None` drops lines.
    Handler(Option<Arc<Handler>>),
}

static STATE: Mutex<State> = Mutex::new(State::Pending(Vec::new()));

/// Hands every runtime line to `handler`, or drops them for `None`. The
/// lines logged before the first call are handed over first, in order, on
/// this thread. Replaces any earlier handler.
pub fn set_handler(handler: Option<Handler>) {
    let handler = handler.map(Arc::new);
    loop {
        let pending = {
            let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
            match &mut *state {
                State::Pending(lines) if !lines.is_empty() => std::mem::take(lines),
                _ => {
                    *state = State::Handler(handler);
                    return;
                }
            }
        };
        if let Some(h) = &handler {
            pending.iter().for_each(|line| h(line));
        }
    }
}

/// Hands `line` to the handler, or queues it before the first one.
fn dispatch(line: Line) {
    let handler = {
        let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *state {
            State::Pending(lines) => {
                if lines.len() < PENDING_CAPACITY {
                    lines.push(line);
                }
                return;
            }
            State::Handler(h) => h.clone(),
        }
    };
    if let Some(h) = handler {
        h(&line);
    }
}

/// Hands lines to a consumer on a thread of its own, for a host whose
/// handler must not run on the logging thread. Up to a capacity of lines
/// wait for it; more are dropped and counted.
pub struct Relay {
    tx: SyncSender<Relayed>,
    counts: Arc<RelayCounts>,
}

#[derive(Default)]
struct RelayCounts {
    /// Dropped on a full queue.
    dropped: AtomicU64,
    /// Queued and not yet consumed.
    pending: AtomicU64,
}

enum Relayed {
    Line(Line),
    /// Answered once every line before it is consumed.
    Flush(SyncSender<()>),
}

/// How often a flush retries queueing on a full queue.
const FLUSH_RETRY: Duration = Duration::from_millis(1);

impl Relay {
    /// Starts the thread `name`, handing it lines for `consume`, up to
    /// `capacity` waiting. It ends once the relay and its handlers are gone.
    pub fn spawn(
        name: &str,
        capacity: usize,
        mut consume: impl FnMut(Line) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = sync_channel::<Relayed>(capacity);
        let counts = Arc::new(RelayCounts::default());
        let pending = counts.clone();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                for relayed in rx {
                    match relayed {
                        Relayed::Line(line) => {
                            consume(line);
                            pending.pending.fetch_sub(1, Ordering::Relaxed);
                        }
                        Relayed::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })?;
        Ok(Relay { tx, counts })
    }

    /// A handler queueing each line for the consumer without waiting.
    pub fn handler(&self) -> Handler {
        let tx = self.tx.clone();
        let counts = self.counts.clone();
        Box::new(move |line| {
            counts.pending.fetch_add(1, Ordering::Relaxed);
            if tx.try_send(Relayed::Line(line.clone())).is_err() {
                counts.pending.fetch_sub(1, Ordering::Relaxed);
                counts.dropped.fetch_add(1, Ordering::Relaxed);
            }
        })
    }

    /// Waits, up to `timeout`, for the consumer to take every line queued so
    /// far. `false` when some were still queued then.
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (done, consumed) = sync_channel(1);
        let mut flush = Relayed::Flush(done);
        loop {
            match self.tx.try_send(flush) {
                Ok(()) => break,
                Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                    flush = back;
                    std::thread::sleep(FLUSH_RETRY);
                }
                Err(_) => return false,
            }
        }
        consumed
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    }

    /// Lines dropped on a full queue so far.
    pub fn dropped(&self) -> u64 {
        self.counts.dropped.load(Ordering::Relaxed)
    }

    /// Lines queued and not yet consumed.
    pub fn pending(&self) -> u64 {
        self.counts.pending.load(Ordering::Relaxed)
    }
}

/// The `log` global under host bridges.
pub(super) struct HostLogger;

impl log::Log for HostLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        super::runtime_enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let target = match (record.module_path(), record.file(), record.line()) {
            (Some(module), _, _) => module.to_owned(),
            (_, Some(file), Some(line)) => format!("{file}:{line}"),
            _ => record.target().to_owned(),
        };
        dispatch(Line {
            level: record.level(),
            target,
            message: record.args().to_string(),
            fields: fields(record),
            trace: current_trace_context(),
        });
    }

    fn flush(&self) {}
}

/// Tracing events handed to the host's existing handler interface.
pub(super) struct HostLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for HostLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let record =
            encore_telemetry::console::tracing::record(event, std::time::SystemTime::now());
        let level = match record.severity {
            Some(encore_telemetry::console::Severity::Trace) => log::Level::Trace,
            Some(encore_telemetry::console::Severity::Debug) => log::Level::Debug,
            Some(encore_telemetry::console::Severity::Warn) => log::Level::Warn,
            Some(
                encore_telemetry::console::Severity::Error
                | encore_telemetry::console::Severity::Fatal,
            ) => log::Level::Error,
            _ => log::Level::Info,
        };
        let target = record.scope.unwrap_or_default();
        if !super::runtime_enabled(
            &log::Metadata::builder()
                .target(&target)
                .level(level)
                .build(),
        ) {
            return;
        }
        let fields = record.attrs;
        dispatch(Line {
            level,
            target,
            message: record.body.unwrap_or_default(),
            fields,
            trace: current_trace_context(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use log::Log as _;
    use opentelemetry::Context;
    use opentelemetry::trace::{Span as _, TraceContextExt as _, Tracer as _};

    use super::*;
    use crate::error::{AppError, StackFrame};
    use crate::log::{LogFromRust as _, Logger};
    use crate::telemetry::Pipeline;

    /// [`STATE`] is global; tests replacing the handler run one at a time.
    /// Other tests' lines may reach it too, so each looks at its own only.
    static SERIAL: Mutex<()> = Mutex::new(());

    /// Collects the lines whose message `keep` matches.
    fn collect(keep: fn(&str) -> bool) -> Arc<Mutex<Vec<Line>>> {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        set_handler(Some(Box::new(move |l| {
            if keep(&l.message) {
                sink.lock().unwrap().push(l.clone());
            }
        })));
        lines
    }

    fn record(args: std::fmt::Arguments<'_>) -> log::Record<'_> {
        log::Record::builder()
            .level(log::Level::Info)
            .target("encore_sdk_core::postgres")
            .module_path(Some("encore_sdk_core::postgres"))
            .args(args)
            .build()
    }

    fn line(message: &str) -> Line {
        Line {
            level: log::Level::Info,
            target: "t".into(),
            message: message.into(),
            fields: Fields::new(),
            trace: None,
        }
    }

    #[test]
    fn a_relay_counts_lines_past_its_capacity() {
        let (gate, wait) = std::sync::mpsc::channel::<()>();
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink = got.clone();
        let relay = Relay::spawn("relay-test", 2, move |l| {
            let _ = wait.recv();
            sink.lock().unwrap().push(l.message);
        })
        .unwrap();
        let handler = relay.handler();
        for i in 0..5 {
            handler(&line(&i.to_string()));
        }
        // At most one taken by the blocked consumer, two queued.
        assert!(relay.dropped() >= 2, "dropped {}", relay.dropped());
        assert!(
            !relay.flush(Duration::from_millis(20)),
            "the consumer is blocked"
        );
        drop(gate);
        assert!(relay.flush(Duration::from_secs(5)));
        assert_eq!(relay.pending(), 0);
        assert_eq!(got.lock().unwrap().len() as u64 + relay.dropped(), 5);
    }

    #[test]
    fn a_relay_flush_waits_for_the_consumer() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink = got.clone();
        let relay = Relay::spawn("relay-test", 16, move |l| {
            std::thread::sleep(Duration::from_millis(5));
            sink.lock().unwrap().push(l.message);
        })
        .unwrap();
        let handler = relay.handler();
        for i in 0..10 {
            handler(&line(&i.to_string()));
        }
        assert!(relay.flush(Duration::from_secs(5)));
        assert_eq!(got.lock().unwrap().len(), 10);
        assert_eq!(relay.dropped(), 0);
    }

    #[test]
    fn lines_wait_for_the_first_handler() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        *STATE.lock().unwrap() = State::Pending(Vec::new());
        for i in 0..=PENDING_CAPACITY {
            HostLogger.log(&record(format_args!("early {i}")));
        }
        let lines = collect(|m| m.starts_with("early") || m == "late");
        HostLogger.log(&record(format_args!("late")));
        set_handler(None);
        HostLogger.log(&record(format_args!("late")));

        let got: Vec<_> = lines
            .lock()
            .unwrap()
            .iter()
            .map(|l| l.message.clone())
            .collect();
        let (late, early) = got.split_last().expect("lines");
        assert_eq!(late, "late");
        assert!(!early.is_empty() && early.len() <= PENDING_CAPACITY);
        for (i, m) in early.iter().enumerate() {
            assert_eq!(*m, format!("early {i}"), "in order");
        }
    }

    #[test]
    fn lines_carry_target_and_span() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let lines = collect(|m| m == "connected" || m == "outside");
        let (pipeline, _) = Pipeline::for_test();
        let span = pipeline.tracer().start_with_context("op", &Context::new());
        let sc = span.span_context().clone();
        {
            let _guard = Context::new().with_span(span).attach();
            HostLogger.log(&record(format_args!("connected")));
        }
        HostLogger.log(&record(format_args!("outside")));

        let lines = lines.lock().unwrap();
        let [inside, outside] = lines.as_slice() else {
            panic!("want two lines, got {lines:?}");
        };
        assert_eq!(inside.level, log::Level::Info);
        assert_eq!(inside.target, "encore_sdk_core::postgres");
        let trace = inside.trace.expect("in the span");
        assert_eq!(trace.trace_id, sc.trace_id());
        assert_eq!(trace.span_id, sc.span_id());
        assert_eq!(outside.trace, None);
    }

    #[test]
    fn tracing_and_legacy_events_reach_the_host_once() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        crate::log::init();
        let lines = collect(|m| m == "host tracing" || m == "host legacy");
        let (pipeline, _) = Pipeline::for_test();
        let span = pipeline
            .tracer()
            .start_with_context("host", &Context::new());
        let sc = span.span_context().clone();
        let _guard = Context::new().with_span(span).attach();
        tracing::info!(n = 3u64, ok = true, "host tracing");
        log::info!("host legacy");
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].fields["n"], 3);
        assert_eq!(lines[0].fields["ok"], true);
        for line in lines.iter() {
            let trace = line.trace.expect("host correlation");
            assert_eq!(trace.trace_id, sc.trace_id());
            assert_eq!(trace.span_id, sc.span_id());
        }
    }

    #[test]
    fn logger_lines_reach_the_handler_with_fields() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        crate::log::init();
        let lines = collect(|m| m == "logger line");
        let err = AppError {
            message: "boom".into(),
            stack: vec![StackFrame {
                file: "main.go".into(),
                line: 42,
                column: None,
                module: None,
                function: Some("main.run".into()),
            }],
            cause: None,
        };
        let logger = Logger::new(log::LevelFilter::Trace).with(Fields::from([
            ("svc".to_string(), serde_json::json!("users")),
            ("none".to_string(), serde_json::Value::Null),
        ]));
        logger
            .with_error(err)
            .error("logger line", Some(Fields::from([("n".into(), 3.into())])));
        Logger::new(log::LevelFilter::Warn).info("logger line", None);

        let lines = lines.lock().unwrap();
        let [line] = lines.as_slice() else {
            panic!("want one line, got {lines:?}");
        };
        assert_eq!(line.level, log::Level::Error);
        assert_eq!(line.target, "encore_sdk_core");
        assert_eq!(
            line.fields,
            Fields::from([
                ("exception.message".into(), "boom".into()),
                (
                    "exception.stacktrace".into(),
                    "main.run\n\tmain.go:42".into()
                ),
                ("n".into(), 3.into()),
                ("svc".into(), "users".into()),
            ])
        );
    }
}
