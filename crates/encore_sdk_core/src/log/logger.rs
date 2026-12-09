use std::collections::BTreeMap;

use log::kv::{Error, Key, Value, VisitSource};

use crate::error::AppError;
use crate::telemetry::semconv::attr;

pub type Fields = BTreeMap<String, serde_json::Value>;

/// The target of a [`Logger`]'s lines.
const TARGET: &str = "encore_sdk_core";

/// The runtime's logger: tracing events with JSON-typed context fields.
#[derive(Debug, Clone)]
pub struct Logger {
    app_level: log::LevelFilter,
    extra_fields: Fields,
    error: Option<AppError>,
}

impl Logger {
    /// A logger passing on lines at `app_level` and up.
    pub fn new(app_level: log::LevelFilter) -> Self {
        Self {
            app_level,
            extra_fields: Fields::new(),
            error: None,
        }
    }

    /// Returns a new logger with the given fields added to the context
    /// that the logger will use when emitting logs as extra fields
    pub fn with(&self, fields: Fields) -> Self {
        let mut replacement = self.clone();
        replacement.extra_fields.extend(fields);
        replacement
    }

    /// Returns a new logger with the given error attached.
    /// The error will be included in subsequent log calls.
    pub fn with_error<Err: Into<AppError>>(&self, error: Err) -> Self {
        Self {
            error: Some(error.into()),
            ..self.clone()
        }
    }

    /// Passes on a line: `msg` the message, the logger's and the line's
    /// `fields` the key-values, the error as `exception.*` ones.
    fn log_at(&self, level: log::Level, msg: std::fmt::Arguments, fields: Option<Fields>) {
        if level > self.app_level {
            return;
        }
        let mut values = self.extra_fields.clone();
        values.extend(fields.unwrap_or_default());
        if let Some(error) = &self.error {
            values.insert(attr::EXCEPTION_MESSAGE.into(), error.message.clone().into());
            if !error.stack.is_empty() {
                values.insert(attr::EXCEPTION_STACKTRACE.into(), stacktrace(error).into());
            }
        }
        values.retain(|_, value| !value.is_null());
        // Dynamic field names travel as JSON; Encore console and host adapters
        // expand them without losing nested values or numeric types.
        let fields = serde_json::to_string(&values).expect("JSON fields");
        macro_rules! emit {
            ($level:expr) => { tracing::event!(target: TARGET, $level, encore.fields = fields.as_str(), message = %msg) };
        }
        match level {
            log::Level::Error => emit!(tracing::Level::ERROR),
            log::Level::Warn => emit!(tracing::Level::WARN),
            log::Level::Info => emit!(tracing::Level::INFO),
            log::Level::Debug => emit!(tracing::Level::DEBUG),
            log::Level::Trace => emit!(tracing::Level::TRACE),
        }
    }
}

/// This trait defines the logging functions that are available on the `Logger` type.
pub trait LogFromRust<T: std::fmt::Display> {
    fn trace(&self, msg: T, fields: Option<Fields>);
    fn debug(&self, msg: T, fields: Option<Fields>);
    fn info(&self, msg: T, fields: Option<Fields>);
    fn warn(&self, msg: T, fields: Option<Fields>);
    fn error(&self, msg: T, fields: Option<Fields>);
}

impl<T> LogFromRust<T> for Logger
where
    T: std::fmt::Display,
{
    fn trace(&self, msg: T, fields: Option<Fields>) {
        self.log_at(log::Level::Trace, format_args!("{msg}"), fields);
    }

    fn debug(&self, msg: T, fields: Option<Fields>) {
        self.log_at(log::Level::Debug, format_args!("{msg}"), fields);
    }

    fn info(&self, msg: T, fields: Option<Fields>) {
        self.log_at(log::Level::Info, format_args!("{msg}"), fields);
    }

    fn warn(&self, msg: T, fields: Option<Fields>) {
        self.log_at(log::Level::Warn, format_args!("{msg}"), fields);
    }

    fn error(&self, msg: T, fields: Option<Fields>) {
        self.log_at(log::Level::Error, format_args!("{msg}"), fields);
    }
}

/// `error`'s stack, one frame per line: the function, then its location
/// indented.
fn stacktrace(error: &AppError) -> String {
    error
        .stack
        .iter()
        .map(|f| match &f.function {
            Some(func) => format!("{func}\n\t{}:{}", f.file, f.line),
            None => format!("{}:{}", f.file, f.line),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A line's key-values as fields.
pub(super) fn fields(record: &log::Record) -> Fields {
    struct Collect(Fields);
    impl<'kvs> VisitSource<'kvs> for Collect {
        fn visit_pair(&mut self, key: Key<'kvs>, value: Value<'kvs>) -> Result<(), Error> {
            let value = serde_json::to_value(value).map_err(Error::boxed)?;
            self.0.insert(key.to_string(), value);
            Ok(())
        }
    }
    let mut c = Collect(Fields::new());
    let _ = record.key_values().visit(&mut c);
    c.0
}
