// Each `unsafe fn` here is a napi conversion, called on the JS thread with its
// live env; its body is one unsafe context, as before edition 2024.
#![allow(unsafe_op_in_unsafe_fn)]

use std::{cell::Cell, str::FromStr};

use crate::runtime::Runtime;
use encore_sdk_core::api::{Decimal, PValue, PValues};
use malachite::{Integer, Natural, rational::Rational};
use napi::{
    JsDate, JsObject, JsString, JsUnknown, NapiRaw, NapiValue, Result, bindgen_prelude::*, sys,
};
use serde_json::Number;

pub fn parse_pvalue(val: JsUnknown) -> Result<PValue> {
    let val = PVal::from_unknown(val)?;
    Ok(val.0)
}

pub fn parse_pvalues(val: JsUnknown) -> Result<Option<PValues>> {
    if val
        .get_type()
        .is_ok_and(|t| t == napi::ValueType::Undefined || t == napi::ValueType::Null)
    {
        return Ok(None);
    }

    let val = PVals::from_unknown(val)?;
    Ok(Some(val.0))
}

pub fn pvalue_to_js(env: Env, val: &PValue) -> Result<JsUnknown> {
    let env = env.raw();

    unsafe {
        // Safety: the memory representation is the same for &PValue and &PVal.
        let pv = std::mem::transmute::<&PValue, &PVal>(val);
        let val = ToNapiValue::to_napi_value(env, pv)?;
        JsUnknown::from_raw(env, val)
    }
}

#[derive(Clone, Debug)]
pub struct PVal(pub PValue);
#[derive(Clone, Debug)]
pub struct PVals(pub PValues);

// Matches serde_json's default recursion limit, which already bounds how
// deeply nested any payload that round-trips through the platform can be.
const MAX_PARSE_DEPTH: usize = 128;

thread_local! {
    // Depth of the PVal::from_napi_value recursion on this thread.
    //
    // Per-thread counting is correct because a conversion is a synchronous
    // call tree that cannot migrate threads mid-recursion: napi value handles
    // are env-bound raw pointers (!Send), so they cannot leave the JS thread
    // that produced them. Each Node worker thread converts independently and
    // gets its own counter. If a property getter re-enters the runtime during
    // traversal (e.g. publishes from a getter), the conversions nest LIFO and
    // share this counter, which is what we want: it is the thread's native
    // stack they jointly consume.
    static PARSE_DEPTH: Cell<usize> = const { Cell::new(0) };
}

// Bounds the recursion when converting JS values. Without it, a circular
// object overflows the native stack and crashes the process: the recursion
// never enters JS, so V8's stack-limit check can't turn it into a RangeError
// the way it does for JSON.stringify.
//
// The marker makes the guard !Send: it must drop on the thread whose counter
// it incremented.
struct DepthGuard(std::marker::PhantomData<*const ()>);

impl DepthGuard {
    fn enter() -> Result<Self> {
        let depth = PARSE_DEPTH.with(|d| {
            let depth = d.get() + 1;
            d.set(depth);
            depth
        });
        // The guard must exist before the depth check so the increment is
        // undone when we return the error.
        let guard = DepthGuard(std::marker::PhantomData);
        if depth > MAX_PARSE_DEPTH {
            return Err(Error::new(
                Status::InvalidArg,
                format!(
                    "value exceeds the maximum nesting depth of {MAX_PARSE_DEPTH}; does it contain a circular reference?"
                ),
            ));
        }
        Ok(guard)
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        PARSE_DEPTH.with(|d| d.set(d.get() - 1));
    }
}

impl ToNapiValue for PVal {
    unsafe fn to_napi_value(env: sys::napi_env, val: Self) -> Result<sys::napi_value> {
        match val.0 {
            PValue::Null => unsafe { Null::to_napi_value(env, Null) },
            PValue::Bool(b) => unsafe { bool::to_napi_value(env, b) },
            PValue::Number(n) => unsafe { Number::to_napi_value(env, n.to_owned()) },
            PValue::Decimal(d) => {
                let env2 = Env::from_raw(env);
                let decimal_js = Runtime::create_decimal(env2, &d.to_string())?;
                unsafe { Ok(decimal_js.raw()) }
            }
            PValue::String(s) => unsafe { ToNapiValue::to_napi_value(env, s) },
            PValue::Array(arr) => {
                let env2 = Env::from_raw(env);
                let mut out = env2.create_array(arr.len() as u32)?;

                for (i, v) in arr.into_iter().enumerate() {
                    out.set(i as u32, PVal(v))?;
                }

                unsafe { Array::to_napi_value(env, out) }
            }
            PValue::Object(obj) => unsafe { ToNapiValue::to_napi_value(env, PVals(obj)) },
            PValue::DateTime(dt) => {
                let env2 = Env::from_raw(env);
                let ts = dt.timestamp_millis();
                let dt = env2.create_date(ts as f64)?;
                JsDate::to_napi_value(env, dt)
            }
        }
    }
}

impl ToNapiValue for &PVal {
    unsafe fn to_napi_value(env: sys::napi_env, val: Self) -> Result<sys::napi_value> {
        match &val.0 {
            PValue::Null => unsafe { Null::to_napi_value(env, Null) },
            PValue::Bool(b) => unsafe { bool::to_napi_value(env, *b) },
            PValue::Number(n) => unsafe { Number::to_napi_value(env, n.to_owned()) },
            PValue::Decimal(d) => {
                let env2 = Env::from_raw(env);
                let decimal_js = Runtime::create_decimal(env2, &d.to_string())?;
                unsafe { Ok(decimal_js.raw()) }
            }
            PValue::String(s) => unsafe { ToNapiValue::to_napi_value(env, s) },
            PValue::Array(arr) => {
                let env2 = Env::from_raw(env);
                let mut out = env2.create_array(arr.len() as u32)?;

                for (i, v) in arr.iter().enumerate() {
                    // Safety: the memory representation is the same for &PValue and &PVal.
                    let pv = unsafe { std::mem::transmute::<&PValue, &PVal>(v) };
                    out.set(i as u32, pv)?;
                }

                unsafe { Array::to_napi_value(env, out) }
            }
            PValue::Object(obj) => unsafe {
                // Safety: the memory representation is the same for &PValue and &PVal.
                let pv = std::mem::transmute::<&PValues, &PVals>(obj);
                ToNapiValue::to_napi_value(env, pv)
            },
            PValue::DateTime(dt) => {
                let env2 = Env::from_raw(env);
                let ts = dt.timestamp_millis();
                let dt = env2.create_date(ts as f64)?;
                JsDate::to_napi_value(env, dt)
            }
        }
    }
}

impl FromNapiValue for PVal {
    unsafe fn from_napi_value(env: sys::napi_env, napi_val: sys::napi_value) -> Result<Self> {
        // All recursion (arrays via Vec<PVal>, objects via PVals/obj_get_pval)
        // passes through here, so this single guard bounds the whole traversal.
        let _guard = DepthGuard::enter()?;
        let ty = type_of!(env, napi_val)?;
        let val = PVal(match ty {
            ValueType::Boolean => PValue::Bool(unsafe { bool::from_napi_value(env, napi_val)? }),
            ValueType::Number => PValue::Number(unsafe { Number::from_napi_value(env, napi_val)? }),
            ValueType::String => PValue::String(unsafe { String::from_napi_value(env, napi_val)? }),
            ValueType::Object => {
                let mut is_arr = false;
                check_status!(
                    unsafe { sys::napi_is_array(env, napi_val, &mut is_arr) },
                    "Failed to detect whether given js is an array"
                )?;

                if is_arr {
                    PValue::Array(unsafe {
                        let vals = Vec::<PVal>::from_napi_value(env, napi_val)?;
                        // Transmute Vec<PVal> to Vec<PValue> since that's what PValue::Array expects.
                        // This is safe because PVal is a newtype around PValue.
                        std::mem::transmute::<Vec<PVal>, Vec<PValue>>(vals)
                    })
                } else {
                    // Is it a date?
                    let mut is_date = false;
                    check_status!(
                        unsafe { sys::napi_is_date(env, napi_val, &mut is_date) },
                        "Failed to detect whether given js is a date"
                    )?;
                    if is_date {
                        let dt = JsDate::from_napi_value(env, napi_val)?;
                        let millis = dt.value_of()?;
                        let ts = timestamp_to_dt(millis)?;
                        PValue::DateTime(ts)
                    } else {
                        // Check if it's a Decimal instance by checking for __encore_decimal property
                        let obj = JsObject::from_napi_value(env, napi_val)?;

                        if obj.has_property("__encore_decimal")? {
                            let value_str = obj
                                .get::<&str, JsString>("value")?
                                .ok_or_else(|| {
                                    Error::new(
                                        Status::InvalidArg,
                                        "Decimal object missing 'value' property".to_owned(),
                                    )
                                })?
                                .into_utf8()?
                                .into_owned()?;
                            PValue::Decimal(Decimal::from_str(&value_str).map_err(|e| {
                                Error::new(
                                    Status::InvalidArg,
                                    format!("Failed to parse Decimal value: {}", e),
                                )
                            })?)
                        } else {
                            PValue::Object(unsafe { PVals::from_napi_value(env, napi_val)?.0 })
                        }
                    }
                }
            }
            ValueType::BigInt => {
                let bi = BigInt::from_napi_value(env, napi_val)?;
                let n = Natural::from_owned_limbs_asc(bi.words);
                let i = Integer::from_sign_and_abs(!bi.sign_bit, n);
                let r = Rational::from_integers(i, 1.into());
                PValue::Decimal(r.into())
            }
            ValueType::Null => PValue::Null,
            ValueType::Function => {
                return Err(Error::new(
                    Status::InvalidArg,
                    "JavaScript functions cannot be serialized".to_owned(),
                ));
            }
            ValueType::Undefined => {
                return Err(Error::new(
                    Status::InvalidArg,
                    "undefined cannot be serialized".to_owned(),
                ));
            }
            ValueType::Symbol => {
                return Err(Error::new(
                    Status::InvalidArg,
                    "JavaScript symbols cannot be serialized".to_owned(),
                ));
            }
            ValueType::External => {
                return Err(Error::new(
                    Status::InvalidArg,
                    "external JavaScript objects cannot be serialized".to_owned(),
                ));
            }
            _ => {
                return Err(Error::new(
                    Status::InvalidArg,
                    "unsupported JavaScript value cannot be serialized".to_owned(),
                ));
            }
        });

        Ok(val)
    }
}

impl ToNapiValue for PVals {
    unsafe fn to_napi_value(raw_env: sys::napi_env, val: Self) -> Result<sys::napi_value> {
        let env = Env::from_raw(raw_env);
        let mut obj = env.create_object()?;

        for (k, v) in val.0.into_iter() {
            obj.set(k, PVal(v))?;
        }

        unsafe { JsObject::to_napi_value(raw_env, obj) }
    }
}

impl ToNapiValue for &PVals {
    unsafe fn to_napi_value(raw_env: sys::napi_env, val: Self) -> Result<sys::napi_value> {
        let env = Env::from_raw(raw_env);
        let mut obj = env.create_object()?;

        for (k, v) in val.0.iter() {
            // Safety: the memory representation is the same for &PValue and &PVal.
            let pv = unsafe { std::mem::transmute::<&PValue, &PVal>(v) };
            obj.set(k, pv)?;
        }

        unsafe { JsObject::to_napi_value(raw_env, obj) }
    }
}

impl FromNapiValue for PVals {
    unsafe fn from_napi_value(env: sys::napi_env, napi_val: sys::napi_value) -> Result<Self> {
        assert_type_of!(env, napi_val, ValueType::Object)?;
        let obj = JsObject::from_napi_value(env, napi_val)?;

        let mut map = PVals(PValues::new());
        for key in JsObject::keys(&obj)?.into_iter() {
            if let Some(val) = obj_get_pval(env, napi_val, &key)? {
                map.0.insert(key, val);
            }
        }

        Ok(map)
    }
}

fn timestamp_to_dt(millis: f64) -> Result<chrono::DateTime<chrono::FixedOffset>> {
    let millis = millis.trunc() as i64;
    // `from_timestamp_millis` handles negative (pre-1970) values correctly.
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|dt| dt.fixed_offset())
        .ok_or_else(|| {
            Error::new(
                Status::InvalidArg,
                format!("timestamp {millis}ms is outside the supported range"),
            )
        })
}

// This is an inlined version of JsObject::get that distinguishes between null and undefined.
fn obj_get_pval<K: AsRef<str>>(
    env: sys::napi_env,
    obj: sys::napi_value,
    field: K,
) -> Result<Option<PValue>> {
    let c_field = std::ffi::CString::new(field.as_ref())?;

    unsafe {
        let mut ret = std::ptr::null_mut();

        check_status!(
            sys::napi_get_named_property(env, obj, c_field.as_ptr(), &mut ret),
            "Failed to get property with field `{}`",
            field.as_ref(),
        )?;

        let ty = type_of!(env, ret)?;

        if ty == ValueType::Undefined {
            return Ok(None);
        }

        let pval = PVal::from_napi_value(env, ret)?;
        Ok(Some(pval.0))
    }
}
