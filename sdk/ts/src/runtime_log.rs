//! The runtime's own log lines, for the TypeScript Encore logger, and the
//! Encore log format's encoder for it.

use encore_sdk_core::log::{HostRecord, Line};
use encore_sdk_core::telemetry::{SpanContext, SpanContextExt};
use napi::bindgen_prelude::Buffer;
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{Env, JsFunction};
use napi_derive::napi;

/// How many lines wait for the event loop; more are dropped.
const QUEUE_CAPACITY: usize = 1024;

/// One runtime log line.
#[napi(object)]
pub struct RuntimeLogLine {
    /// 1 ERROR, 2 WARN, 3 INFO, 4 DEBUG, 5 TRACE.
    pub level: u32,
    /// The module path, or `file:line`, the line comes from.
    pub target: String,
    pub message: String,
    /// A JSON object of key-values, `exception.*` included.
    pub fields: String,
    /// The current span's 25-byte context when the line was logged.
    pub span_ctx: Option<Buffer>,
}

impl From<Line> for RuntimeLogLine {
    fn from(line: Line) -> Self {
        let span_ctx = line.trace.map(|t| {
            let sc = SpanContext::new(
                t.trace_id,
                t.span_id,
                t.trace_flags.unwrap_or_default(),
                false,
                Default::default(),
            );
            sc.to_bytes().to_vec().into()
        });
        RuntimeLogLine {
            level: line.level as u32,
            fields: serde_json::to_string(&line.fields).unwrap_or_else(|_| "{}".into()),
            target: line.target,
            message: line.message,
            span_ctx,
        }
    }
}

/// Hands the runtime's own log lines to `handler` on the event loop, or
/// drops them for `null`. Lines logged before the first call are handed
/// over first. Does not keep the process alive.
#[napi(ts_args_type = "handler: ((line: RuntimeLogLine) => void) | null")]
pub fn set_runtime_log_handler(env: Env, handler: Option<JsFunction>) -> napi::Result<()> {
    let Some(handler) = handler else {
        encore_sdk_core::log::set_handler(None);
        return Ok(());
    };
    let mut tsfn: ThreadsafeFunction<Line, ErrorStrategy::Fatal> = handler
        .create_threadsafe_function(QUEUE_CAPACITY, |ctx: ThreadSafeCallContext<Line>| {
            Ok(vec![RuntimeLogLine::from(ctx.value)])
        })?;
    tsfn.unref(&env)?;
    encore_sdk_core::log::set_handler(Some(Box::new(move |line| {
        tsfn.call(line.clone(), ThreadsafeFunctionCallMode::NonBlocking);
    })));
    Ok(())
}

/// One log record in the Encore log format, newline included, for the
/// logger to print. An empty `message` is preserved. `level` is the
/// OpenTelemetry severity number, 1–24; `time_unix_millis` absent is now;
/// `span_ctx` is the span's 25-byte context: trace id, span id, flags;
/// `exception_stacktrace` is in JavaScript's format; `code_*` are the
/// caller's function, source file, line, and column; `runtime_target` is
/// the runtime module a line of the runtime's own comes from, logged under
/// the runtime's logger in place of `logger`; `attrs_json` is a JSON object
/// of the user's attributes. An attribute named like a reserved key is that
/// field when valid, `raw.<key>` otherwise; one named like a key of the
/// record's own fields is `raw.<key>`. Needs no runtime.
#[napi]
#[allow(clippy::too_many_arguments)]
pub fn encode_log(
    level: u32,
    time_unix_millis: Option<f64>,
    message: Option<String>,
    logger: Option<String>,
    span_ctx: Option<Buffer>,
    exception_type: Option<String>,
    exception_message: Option<String>,
    exception_stacktrace: Option<String>,
    code_function: Option<String>,
    code_file: Option<String>,
    code_line: Option<u32>,
    code_column: Option<u32>,
    runtime_target: Option<String>,
    attrs_json: Option<String>,
) -> Buffer {
    let time_unix_nanos = match time_unix_millis {
        Some(ms) if ms > 0.0 => (ms * 1e6) as u64,
        _ => 0,
    };
    encore_sdk_core::log::encode(&HostRecord {
        level: u8::try_from(level).unwrap_or(0),
        time_unix_nanos,
        message: message.as_deref().map(str::as_bytes),
        logger: bytes(&logger),
        span_ctx: span_ctx.as_deref(),
        exception_type: bytes(&exception_type),
        exception_message: bytes(&exception_message),
        exception_stacktrace: bytes(&exception_stacktrace),
        code_function: bytes(&code_function),
        code_file: bytes(&code_file),
        code_line: code_line.unwrap_or(0),
        code_column: code_column.unwrap_or(0),
        runtime_target: bytes(&runtime_target),
        attrs_json: bytes(&attrs_json),
    })
    .into()
}

fn bytes(s: &Option<String>) -> &[u8] {
    s.as_deref().unwrap_or_default().as_bytes()
}
