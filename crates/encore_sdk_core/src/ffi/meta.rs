//! Application metadata: introspecting the environment the process is running
//! in, and the addresses of the app's services.
//!
//! The metadata is a small, read-once, deeply-nested document (nested structs,
//! a service list). Rather than mirror that shape as a tree of C
//! structs with their own ownership rules, it crosses the boundary as JSON: one
//! function, one buffer, no per-field lifetimes. Hosts decode it into their own
//! types and cache the result, which is exactly what they would do with a struct
//! tree anyway.
//!
//! The JSON is the serde encoding of [`crate::meta::AppMeta`]: snake_case field
//! names, `environment.type` / `environment.cloud` as lowercase strings, and
//! `deploy.deploy_time` as an RFC 3339 timestamp.

use std::ffi::{c_char, c_int};

use super::abi::*;

/// Serialize metadata about the running application as a JSON document.
///
/// The document describes the application's ID, the environment, the build,
/// and the deployment. The gateways and frontends are looked up by name
/// instead, through [`encore_components_json`]. It reflects
/// the *effective* runtime configuration, which matters under `encore test` and
/// `encore exec`: there the configuration is supplied by the daemon over the
/// orchestration stream rather than through the environment, so this is the only
/// place a host can obtain it.
///
/// The JSON bytes are written to `*out` as an owned [`EncoreBuf`] which the
/// caller must release with [`encore_buf_free`]. The buffer is not
/// NUL-terminated.
///
/// Returns [`ENCORE_OK`] on success, or [`ENCORE_ERR`] with `out_err` set.
///
/// # Safety
/// `rt` must be a valid runtime handle. `out` must point to a writable
/// [`EncoreBuf`]. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_app_meta_json(
    rt: *mut EncoreRuntime,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out buffer must not be null");
            return ENCORE_ERR;
        }

        match serde_json::to_vec(rt.rt().app_meta()) {
            Ok(json) => {
                *out = buf_from_vec(json);
                ENCORE_OK
            }
            Err(err) => {
                set_err(
                    out_err,
                    format!("encore: failed to serialize app metadata: {err}"),
                );
                ENCORE_ERR
            }
        }
    })
}

/// Serialize the gateways and frontends this service is given as a JSON
/// document: the serde encoding of [`crate::meta::Components`], each keyed by
/// name. Hosts decode it once and look components up by name in it.
///
/// The JSON bytes are written to `*out` as an owned [`EncoreBuf`] which the
/// caller must release with [`encore_buf_free`]. The buffer is not
/// NUL-terminated.
///
/// Returns [`ENCORE_OK`] on success, or [`ENCORE_ERR`] with `out_err` set.
///
/// # Safety
/// `rt` must be a valid runtime handle. `out` must point to a writable
/// [`EncoreBuf`]. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_components_json(
    rt: *mut EncoreRuntime,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out buffer must not be null");
            return ENCORE_ERR;
        }

        match serde_json::to_vec(rt.rt().components()) {
            Ok(json) => {
                *out = buf_from_vec(json);
                ENCORE_OK
            }
            Err(err) => {
                set_err(
                    out_err,
                    format!("encore: failed to serialize components: {err}"),
                );
                ENCORE_ERR
            }
        }
    })
}

/// Write the base URL the process reaches the named service at, for
/// service-to-service calls, to `*out` as an owned C string the caller must
/// release with [`encore_string_free`]. `*out` is NULL when the runtime knows no
/// address for the service: the app has no service of that name, or the
/// process was started without the app's service discovery.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be a valid C string. `out`
/// must point to a writable `char*`. `out_err` must be NULL or point to a
/// writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_service_url(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "service name") else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out pointer must not be null");
            return ENCORE_ERR;
        }

        *out = match rt.rt().runtime_config().services.get(name) {
            Some(url) => owned_cstring(url.as_str()),
            None => std::ptr::null_mut(),
        };
        ENCORE_OK
    })
}

/// Write how the Request Context field `name` travels, as the app declares
/// it, whichever process declares it: `*out_declared` is whether the runtime
/// config lists the field, and `*out_pubsub` and `*out_trace` its settings
/// (false when it is not listed).
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be a valid C string.
/// `out_declared`, `out_pubsub` and `out_trace` must point to writable
/// `bool`s. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_reqctx_field(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out_declared: *mut bool,
    out_pubsub: *mut bool,
    out_trace: *mut bool,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "field name") else {
            return ENCORE_ERR;
        };
        if out_declared.is_null() || out_pubsub.is_null() || out_trace.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }

        let field = rt.rt().reqctx_fields().get(name);
        *out_declared = field.is_some();
        *out_pubsub = field.is_some_and(|f| f.pubsub);
        *out_trace = field.is_some_and(|f| f.trace);
        ENCORE_OK
    })
}
