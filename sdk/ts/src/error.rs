use crate::pvalue::parse_pvalues;
use encore_sdk_core::api;
use encore_sdk_core::error::{StackFrame, StackTrace};
use napi::{Env, JsUnknown, NapiRaw, NapiValue};

pub fn coerce_to_api_error(env: Env, val: napi::JsUnknown) -> Result<api::Error, api::Error> {
    let obj = val.coerce_to_object().map_err(|_| api::Error {
        code: api::ErrCode::Internal,
        message: api::ErrCode::Internal.default_public_message().into(),
        internal_message: Some("an unknown exception was thrown".into()),
        details: None,
        stack: None,
        exception: None,
    })?;

    // Get the details field.
    let details = obj
        .get_named_property::<napi::JsUnknown>("details")
        .and_then(parse_pvalues)
        .map(|val| val.map(Box::new))
        .map_err(|e| api::Error {
            code: api::ErrCode::Internal,
            message: api::ErrCode::Internal.default_public_message().into(),
            internal_message: Some(format!("unable to parse error details: {e}")),
            details: None,
            stack: None,
            exception: None,
        })?;

    // Get the message field.
    let mut message: String = obj
        .get_named_property::<JsUnknown>("message")
        .and_then(|val| val.coerce_to_string())
        .and_then(|val| env.from_js_value(val))
        .map_err(|e| api::Error {
            code: api::ErrCode::Internal,
            message: api::ErrCode::Internal.default_public_message().into(),
            internal_message: Some(format!("unable to parse error message: {e}")),
            details: None,
            stack: None,
            exception: None,
        })?;

    // Get the error code field. A `DatabaseError`'s `code` is a Postgres
    // error code, so its code is its SQLSTATE's.
    let string = |key: &str| -> Option<String> {
        let val = obj.get_named_property::<JsUnknown>(key).ok()?;
        if val.get_type().ok()? != napi::ValueType::String {
            return None;
        }
        env.from_js_value(val).ok()
    };
    let code = match (string("name").as_deref(), string("sqlState")) {
        (Some("DatabaseError"), Some(sql_state)) => api::ErrCode::from_sqlstate(&sql_state),
        _ => obj
            .get_named_property::<JsUnknown>("code")
            .and_then(|val| val.coerce_to_string())
            .and_then(|val| env.from_js_value::<String, _>(val))
            .map(|val| {
                val.parse::<api::ErrCode>()
                    .unwrap_or(api::ErrCode::Internal)
            })
            .unwrap_or(api::ErrCode::Internal),
    };

    // Get the cause field
    let cause: Option<String> = obj
        .get_named_property::<JsUnknown>("cause")
        .ok()
        .and_then(|val| {
            let val_type = val.get_type().ok()?;
            if val_type == napi::ValueType::Null || val_type == napi::ValueType::Undefined {
                None
            } else {
                val.coerce_to_object()
                    .and_then(|val| val.get_named_property::<JsUnknown>("message"))
                    .and_then(|val| val.coerce_to_string())
                    .and_then(|val| env.from_js_value(val))
                    .ok()
            }
        });

    if let Some(cause) = cause {
        message.push_str(": ");
        message.push_str(&cause);
    }

    // Get the JS stack
    let stack = obj
        .get_named_property::<JsUnknown>("stack")
        .and_then(|val| parse_js_stack(&env, val))
        .ok();

    let mut internal_message = None;
    if code == api::ErrCode::Internal {
        internal_message = Some(message);
        message = api::ErrCode::Internal.default_public_message().into();
    }

    Ok(api::Error {
        code,
        message,
        stack,
        internal_message,
        details,
        exception: None,
    })
}

/// A thrown JavaScript error as OpenTelemetry records an exception: its
/// `name`, `message` and `stack`, as the engine formats it. `None` for a
/// value with no `name`, which is no error.
pub fn js_exception(env: &Env, val: &JsUnknown) -> Option<api::Exception> {
    // SAFETY: the same value, in the same scope.
    let val = unsafe { JsUnknown::from_raw_unchecked(env.raw(), val.raw()) };
    if val.get_type().ok()? != napi::ValueType::Object {
        return None;
    }
    let obj = val.coerce_to_object().ok()?;
    let text = |key: &str| -> Option<String> {
        let val = obj.get_named_property::<JsUnknown>(key).ok()?;
        match val.get_type().ok()? {
            napi::ValueType::Undefined | napi::ValueType::Null => None,
            _ => env.from_js_value(val.coerce_to_string().ok()?).ok(),
        }
    };
    Some(api::Exception {
        type_name: text("name")?,
        message: text("message").unwrap_or_default(),
        stacktrace: text("stack"),
    })
}

/// Parses a JavaScript error `stack` string into a structured stack trace.
pub fn parse_js_stack(env: &Env, value: napi::JsUnknown) -> napi::Result<StackTrace> {
    let value = value.coerce_to_string()?;
    let value: String = env.from_js_value(value)?;
    parse_stack(value)
}

fn parse_stack(s: String) -> napi::Result<StackTrace> {
    Ok(s.lines()
        .filter_map(extract_frame)
        .filter(|frame| !is_common_frame(frame))
        .collect::<Vec<StackFrame>>())
}

/// is_common_frame returns true if the frame is a common frame that should be ignored.
/// as it is outside the users code base (such as it comes from the node runtime).
fn is_common_frame(frame: &StackFrame) -> bool {
    // "node:" is a node internal frame
    // "bun:" is a bun internal frame
    // "deno:" is a deno internal frame
    // "" is a frame with no file, so a core JS function
    frame.file.starts_with("node:")
        || frame.file.starts_with("bun:")
        || frame.file.starts_with("deno:")
        || frame.file.contains("node_modules/encore.dev/")
        || frame.file.contains("node_modules/@encore.dev/sdk/")
        || frame.file.is_empty()
}

/// Attempts to extract a stack frame from a line of text.
///
/// All frames in javascript engines are in one of the formats of (after whitespaces):
/// - "at <function> (<file>:<line>:<column>)"
/// - "at <file>:<line>:<column>"
fn extract_frame(line: &str) -> Option<StackFrame> {
    let line = line.trim_start().trim_end();
    if !line.starts_with("at ") {
        return None;
    }
    let line = line[2..].trim_start();

    let (function, file, line, column) = if line.ends_with(')') {
        match line.rsplit_once('(') {
            Some((function, rest)) => {
                let (file, line, column) = match extract_file_line_col(rest.strip_suffix(')')?) {
                    Some((file, line, column)) => (file, line, column),
                    None => return None,
                };

                (Some(function.trim()), file, line, column)
            }
            None => return None,
        }
    } else {
        extract_file_line_col(line).map(|(file, line, column)| (None, file, line, column))?
    };

    // Format the file path to be relative to the current working directory
    let file = match std::env::current_dir() {
        Ok(cwd) => {
            let prefix = format!("{}/", cwd.to_string_lossy());
            file.strip_prefix(prefix.as_str()).unwrap_or(file.as_str())
        }
        Err(_) => file.as_str(),
    };

    Some(StackFrame {
        file: file.to_string(),
        line,
        column,
        module: None,
        function: function.map(|s| s.to_string()),
    })
}

fn extract_file_line_col(string: &str) -> Option<(String, u32, Option<u32>)> {
    let string = string.strip_prefix("file://").unwrap_or(string);
    let (file, rest) = string.split_once(':')?;

    match rest.split_once(':') {
        Some((line, column)) => Some((
            file.trim().to_string(),
            line.parse::<u32>().ok()?,
            Some(column.parse::<u32>().ok()?),
        )),
        None => Some((file.trim().to_string(), rest.parse::<u32>().ok()?, None)),
    }
}
