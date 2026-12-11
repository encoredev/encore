//! Secrets: resolve application secret values by name.
//!
//! A secret name has one scope across the app, and the runtime gives a process
//! only the secrets of the service it hosts, so one lookup by name serves every
//! scope.

use std::ffi::{c_char, c_int};

use super::abi::*;
use crate::names::EncoreName;

/// The runtime gives the service no value of the secret, where the app runs
/// locally: only local development lacks one, before it is set. Nothing is
/// written to `out` or `out_err`; required secrets read it as the zero value,
/// and optional secrets read it as absent.
pub const ENCORE_SECRET_NOT_SET: c_int = 1;

/// The runtime gives the service no value of the secret, and the app does not
/// run locally. `out_err` is set (`secret "Name" is not set`) so a required
/// secret can report the error, while an optional secret can recognize the
/// missing-secret case and return absent without panicking.
pub const ENCORE_SECRET_MISSING: c_int = 2;

/// Resolve the value of the secret `name` given to the service this process
/// hosts, whatever its scope.
///
/// Secrets are resolved lazily and cached, exactly as the rest of the runtime
/// resolves them (embedded value, environment variable, base64/gzip decoding,
/// and JSON sub-key extraction are all handled internally). The resolved bytes
/// are written to `*out` as an owned [`EncoreBuf`] which the caller must
/// release with [`encore_buf_free`].
///
/// Returns:
/// * [`ENCORE_OK`] — the secret exists and was resolved; `*out` holds its
///   (possibly empty) value.
/// * [`ENCORE_SECRET_NOT_SET`] — the service is given no value of the secret,
///   and the app runs locally; neither `*out` nor `out_err` is set.
/// * [`ENCORE_SECRET_MISSING`] — the service is given no value of the secret,
///   and the app does not run locally; `out_err` is set.
/// * [`ENCORE_ERR`] — the secret could not be resolved; `out_err` is set.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be a valid C string. `out`
/// must point to a writable [`EncoreBuf`]. `out_err` must be NULL or point to a
/// writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_secret_get(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "secret name") else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out buffer must not be null");
            return ENCORE_ERR;
        }

        let secrets = rt.rt().secrets();
        let Some(secret) = secrets.get(EncoreName::from(name)) else {
            if secrets.unset_reads_empty() {
                return ENCORE_SECRET_NOT_SET;
            }
            set_err(out_err, format!("secret {name:?} is not set"));
            return ENCORE_SECRET_MISSING;
        };

        match secret.get() {
            Ok(value) => {
                *out = buf_from_vec(value.to_vec());
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("secret {name:?} could not be read: {err}"));
                ENCORE_ERR
            }
        }
    })
}
