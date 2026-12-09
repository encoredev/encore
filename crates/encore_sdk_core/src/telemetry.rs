//! The telemetry pipeline ([`encore_telemetry`]), and what ties it to the
//! SDK's API types.

pub use encore_telemetry::*;

use opentelemetry::KeyValue;
use opentelemetry::trace::Status;

use crate::api;

/// Records how an operation ended on its span: nothing on `Ok`; on `Err`,
/// an error status with [`error_message`], an `exception` event with
/// [`exception_attributes`], and `error.type`: the exception's type, else
/// the error code. Every `ErrCode` is an error. Spans are internal
/// telemetry, so they say what the public message a client is answered
/// with leaves out.
pub fn record_api_result<T>(
    span: &mut impl opentelemetry::trace::Span,
    result: &Result<T, api::Error>,
) {
    let Err(err) = result else {
        return;
    };
    span.add_event(
        "exception",
        exception_attributes(err)
            .into_iter()
            .map(|(k, v)| KeyValue::new(k, v))
            .collect(),
    );
    let error_type = match &err.exception {
        Some(e) => e.type_name.clone(),
        None => err.code.to_string(),
    };
    span.set_attribute(KeyValue::new(semconv::attr::ERROR_TYPE, error_type));
    span.set_status(Status::error(error_message(err)));
}

/// What an API error says went wrong: the message of the exception the app
/// raised (its type, when the message is empty), else the internal
/// message, else the public one.
pub fn error_message(err: &api::Error) -> String {
    match &err.exception {
        Some(e) if e.message.is_empty() => e.type_name.clone(),
        Some(e) => e.message.clone(),
        None => err.to_string(),
    }
}

/// An API error's `exception.*` attributes: the type, message and stack
/// trace of the exception the app raised, else the error's message.
pub fn exception_attributes(err: &api::Error) -> Vec<(&'static str, String)> {
    use semconv::attr::{EXCEPTION_MESSAGE, EXCEPTION_STACKTRACE, EXCEPTION_TYPE};
    match &err.exception {
        Some(e) => {
            let mut attrs = vec![
                (EXCEPTION_TYPE, e.type_name.clone()),
                (EXCEPTION_MESSAGE, e.message.clone()),
            ];
            if let Some(stack) = &e.stacktrace {
                attrs.push((EXCEPTION_STACKTRACE, stack.clone()));
            }
            attrs
        }
        None => vec![(EXCEPTION_MESSAGE, err.to_string())],
    }
}
