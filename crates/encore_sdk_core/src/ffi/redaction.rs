use std::ffi::{c_char, c_int};

use super::abi::*;

/// Redact telemetry with the effective runtime policy. The owned output must
/// be released with `encore_buf_free`.
///
/// # Safety
/// The runtime and slices must be valid for the call; out must be writable.
/// out_err must be null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_redact(
    rt: *mut EncoreRuntime,
    spec: EncoreBytesRef,
    payload: EncoreBytesRef,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        if out.is_null()
            || (spec.data.is_null() && spec.len != 0)
            || (payload.data.is_null() && payload.len != 0)
        {
            set_err(out_err, "encore: invalid redaction buffers");
            return ENCORE_ERR;
        }
        match crate::redaction_binding::apply(
            rt.rt().redactor(),
            bytes(spec.data, spec.len),
            bytes(payload.data, payload.len),
        ) {
            Ok(result) => {
                *out = buf_from_vec(result);
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, err);
                ENCORE_ERR
            }
        }
    })
}
