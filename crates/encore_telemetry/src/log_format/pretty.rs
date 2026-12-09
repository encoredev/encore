//! The pretty line: `03:04PM INF logger > message error=… key=value`, then
//! the stack trace indented. The level column is blank when severity is
//! unset; `exception.message` prints as `error=`, and `service.name=` only
//! when no attribute has the name.

use std::fmt::Write as _;
use std::time::SystemTime;

use chrono::Timelike;
use colored::Colorize;
use serde_json::Value;

use crate::log_format::keys::SERVICE;
use crate::log_format::{EXCEPTION_MESSAGE, EXCEPTION_STACKTRACE, Record, Severity};

pub(crate) fn encode(r: &Record) -> String {
    let mut out = String::with_capacity(128);
    let time: chrono::DateTime<chrono::Local> = r.time.unwrap_or_else(SystemTime::now).into();
    let (pm, hour) = time.hour12();
    let time = format!(
        "{hour:02}:{:02}{}",
        time.minute(),
        if pm { "PM" } else { "AM" }
    );
    let _ = write!(out, "{} {}", time.bright_black(), level(r.severity));
    if let Some(name) = r.scope.as_deref().filter(|s| !s.is_empty()) {
        let _ = write!(out, " {} {}", name.bold(), ">".cyan());
    }
    if let Some(body) = r.body.as_deref().filter(|s| !s.is_empty()) {
        let _ = write!(out, " {body}");
    }
    if let Some(error) = r.attrs.get(EXCEPTION_MESSAGE) {
        let _ = write!(out, " {}{}", "error=".cyan(), text(error).red());
    }
    if let Some(service) = r
        .service
        .as_ref()
        .filter(|_| !r.attrs.contains_key(SERVICE))
    {
        let _ = write!(
            out,
            " {}{}",
            format!("{SERVICE}=").cyan(),
            field(&service.as_str().into())
        );
    }
    for (key, value) in &r.attrs {
        if key == EXCEPTION_MESSAGE || key == EXCEPTION_STACKTRACE {
            continue;
        }
        let _ = write!(out, " {}{}", format!("{key}=").cyan(), field(value));
    }
    if let Some(stack) = r.attrs.get(EXCEPTION_STACKTRACE) {
        for frame in text(stack).lines() {
            let _ = write!(out, "\n    {frame}");
        }
    }
    out
}

/// Strings as-is, other values as JSON.
fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

/// Three columns wide; blank when unset.
fn level(severity: Option<Severity>) -> colored::ColoredString {
    let Some(severity) = severity else {
        return "   ".normal();
    };
    match severity {
        Severity::Trace => "TRC".magenta(),
        Severity::Debug => "DBG".yellow(),
        Severity::Info => "INF".green(),
        Severity::Warn => "WRN".red(),
        Severity::Error => "ERR".red().bold(),
        Severity::Fatal => "FTL".red().bold(),
    }
}

/// Strings bare unless they need quoting; other values as JSON.
fn field(value: &Value) -> String {
    match value {
        Value::String(s) if !s.contains([' ', '\t', '\n', '\r', '\\', '"']) && !s.is_empty() => {
            s.clone()
        }
        v => v.to_string(),
    }
}
