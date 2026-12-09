//! The native module of `@encore.dev/framework`, Encore's TypeScript API
//! Framework (parser ADR 0010): it decodes requests.
//!
//! A [`Decoder`] is made once per request encoding of an endpoint, from the
//! encoding the generated entry describes, and decodes each request made
//! with one of its methods into the handler's argument: its parameters from
//! the path, query string, headers and cookies, coerced to their types, the
//! JSON body's fields beside them, checked against the request's schema
//! (`encore_appconfig`'s validator), its `Date` fields made `Date`s.

#![deny(clippy::all)]

use std::collections::HashMap;
use std::ptr;

use napi::bindgen_prelude::{Buffer, Null, ToNapiValue, TypeName};
use napi::{ValueType, check_status, sys};
use napi_derive::napi;
use serde_json::Value;

pub mod decode;

use decode::{Dates, DecodeError};

/// The version of the native module, which is the package's.
#[napi]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// One request encoding of an endpoint, compiled.
#[napi]
pub struct Decoder {
    inner: decode::Decoder,
}

#[napi]
impl Decoder {
    /// Compiles `encoding`, a `RequestEncoding` as JSON. Throws for one that
    /// cannot be decoded with.
    #[napi(constructor)]
    pub fn new(encoding: String) -> napi::Result<Self> {
        let encoding: decode::Encoding = serde_json::from_str(&encoding)
            .map_err(|e| napi::Error::from_reason(format!("invalid request encoding: {e}")))?;
        let inner = decode::Decoder::new(encoding)
            .map_err(|e| napi::Error::from_reason(format!("invalid request encoding: {e}")))?;
        Ok(Self { inner })
    }

    /// Decodes a request: `{ value }`, the handler's argument, or `{ error,
    /// issues }`, what the client got wrong. `rawHeaders` is Node's
    /// `IncomingMessage.rawHeaders`: names and values, alternating.
    #[napi]
    pub fn decode(
        &self,
        method: String,
        path_params: HashMap<String, String>,
        query: String,
        raw_headers: Vec<String>,
        body: Option<Buffer>,
    ) -> Outcome {
        let mut headers = Vec::with_capacity(raw_headers.len() / 2);
        let mut it = raw_headers.into_iter();
        while let (Some(k), Some(v)) = (it.next(), it.next()) {
            headers.push((k, v));
        }
        let body: &[u8] = body.as_deref().unwrap_or(&[]);
        let req = decode::Request {
            method: &method,
            path_params: &path_params,
            query: &query,
            headers: &headers,
            body,
        };
        Outcome(self.inner.decode(&req))
    }
}

/// The messages of a stream's client, compiled.
#[napi]
pub struct MessageDecoder {
    inner: decode::MessageDecoder,
}

#[napi]
impl MessageDecoder {
    /// Compiles `schema`, the JSON Schema of a message. Throws for one that
    /// cannot be decoded with.
    #[napi(constructor)]
    pub fn new(schema: String) -> napi::Result<Self> {
        let schema: Value = serde_json::from_str(&schema)
            .map_err(|e| napi::Error::from_reason(format!("invalid message schema: {e}")))?;
        let inner = decode::MessageDecoder::new(schema)
            .map_err(|e| napi::Error::from_reason(format!("invalid message schema: {e}")))?;
        Ok(Self { inner })
    }

    /// Decodes a message: `{ value }`, or `{ error, issues }`, what the
    /// client got wrong.
    #[napi]
    pub fn decode(&self, data: Buffer) -> Outcome {
        Outcome(self.inner.decode(&data))
    }
}

/// What [`Decoder::decode`] returns.
pub struct Outcome(Result<decode::Decoded, DecodeError>);

impl TypeName for Outcome {
    fn type_name() -> &'static str {
        "DecodeOutcome"
    }

    fn value_type() -> ValueType {
        ValueType::Object
    }
}

impl ToNapiValue for Outcome {
    unsafe fn to_napi_value(env: sys::napi_env, val: Self) -> napi::Result<sys::napi_value> {
        let mut out = ptr::null_mut();
        check_status!(unsafe { sys::napi_create_object(env, &mut out) })?;
        match val.0 {
            Ok(decoded) => {
                let value = unsafe {
                    JsValue::to_napi_value(
                        env,
                        JsValue {
                            value: &decoded.value,
                            dates: Some(&decoded.dates),
                        },
                    )
                }?;
                unsafe { set(env, out, "value", value) }?;
            }
            Err(err) => {
                let message = unsafe { String::to_napi_value(env, err.to_string()) }?;
                unsafe { set(env, out, "error", message) }?;
                let mut issues = ptr::null_mut();
                check_status!(unsafe {
                    sys::napi_create_array_with_length(env, err.issues.len(), &mut issues)
                })?;
                for (i, issue) in err.issues.iter().enumerate() {
                    let mut obj = ptr::null_mut();
                    check_status!(unsafe { sys::napi_create_object(env, &mut obj) })?;
                    let at = unsafe { <&str>::to_napi_value(env, issue.at.as_str()) }?;
                    unsafe { set(env, obj, "at", at) }?;
                    let msg = unsafe { <&str>::to_napi_value(env, issue.message.as_str()) }?;
                    unsafe { set(env, obj, "message", msg) }?;
                    check_status!(unsafe { sys::napi_set_element(env, issues, i as u32, obj) })?;
                }
                unsafe { set(env, out, "issues", issues) }?;
            }
        }
        Ok(out)
    }
}

/// A JSON value as a JS value, with `Date`s where `dates` says.
struct JsValue<'a> {
    value: &'a Value,
    dates: Option<&'a Dates>,
}

impl ToNapiValue for JsValue<'_> {
    unsafe fn to_napi_value(env: sys::napi_env, val: Self) -> napi::Result<sys::napi_value> {
        if let Some(Dates::Here(millis)) = val.dates {
            let mut out = ptr::null_mut();
            check_status!(unsafe { sys::napi_create_date(env, *millis, &mut out) })?;
            return Ok(out);
        }
        let dates = val.dates.filter(|d| matches!(d, Dates::Within(_)));
        match val.value {
            Value::Object(members) => {
                let mut out = ptr::null_mut();
                check_status!(unsafe { sys::napi_create_object(env, &mut out) })?;
                for (key, member) in members {
                    let child = JsValue {
                        value: member,
                        dates: dates.and_then(|d| d.child(key)),
                    };
                    let v = unsafe { JsValue::to_napi_value(env, child) }?;
                    unsafe { define(env, out, key, v) }?;
                }
                Ok(out)
            }
            Value::Array(items) => {
                let mut out = ptr::null_mut();
                check_status!(unsafe {
                    sys::napi_create_array_with_length(env, items.len(), &mut out)
                })?;
                for (i, item) in items.iter().enumerate() {
                    let child = JsValue {
                        value: item,
                        dates: dates.and_then(|d| d.child(&i.to_string())),
                    };
                    let v = unsafe { JsValue::to_napi_value(env, child) }?;
                    check_status!(unsafe { sys::napi_set_element(env, out, i as u32, v) })?;
                }
                Ok(out)
            }
            Value::String(s) => unsafe { <&str>::to_napi_value(env, s.as_str()) },
            Value::Number(n) => unsafe { f64::to_napi_value(env, n.as_f64().unwrap_or(f64::NAN)) },
            Value::Bool(b) => unsafe { bool::to_napi_value(env, *b) },
            Value::Null => unsafe { Null::to_napi_value(env, Null) },
        }
    }
}

/// Defines `key` as an own property of `obj` with `value`, as `JSON.parse`
/// does: unlike setting it, a `__proto__` member is a member, not `obj`'s
/// prototype.
unsafe fn define(
    env: sys::napi_env,
    obj: sys::napi_value,
    key: &str,
    value: sys::napi_value,
) -> napi::Result<()> {
    use sys::PropertyAttributes::{configurable, enumerable, writable};
    let property = sys::napi_property_descriptor {
        utf8name: ptr::null(),
        name: unsafe { <&str>::to_napi_value(env, key) }?,
        method: None,
        getter: None,
        setter: None,
        value,
        attributes: writable | enumerable | configurable,
        data: ptr::null_mut(),
    };
    check_status!(unsafe { sys::napi_define_properties(env, obj, 1, &property) })?;
    Ok(())
}

/// Sets the property `key` of `obj` to `value`.
unsafe fn set(
    env: sys::napi_env,
    obj: sys::napi_value,
    key: &str,
    value: sys::napi_value,
) -> napi::Result<()> {
    let key = unsafe { <&str>::to_napi_value(env, key) }?;
    check_status!(unsafe { sys::napi_set_property(env, obj, key, value) })?;
    Ok(())
}
