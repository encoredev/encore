//! The API framework: the routes of the services the process serves, which a
//! host binds its handlers by (parser ADR 0023).
//!
//! Like the metadata ([`super::meta`]), the routes cross the boundary as JSON:
//! a list read once, when the program binds its handlers.

use std::ffi::{c_char, c_int};

use super::abi::*;

/// Serialize the routes of the services the process serves as a JSON array.
///
/// Each element is the serde encoding of
/// [`crate::runtime_config::ApiRoute`]:
///
/// ```json
/// {"service": "users", "path": "/users/{id}", "methods": ["GET"],
///  "endpoint": "Get", "handler": "encore.app/users.Service.Get",
///  "sensitive": false, "body_limit": 2097152,
///  "tags": {"team": "auth"}, "exposed_on": ["api"],
///  "raw": false, "stream": false}
/// ```
///
/// `path` is in matchit syntax (`{param}`, `{*rest}`), `methods` uppercase and
/// empty for every method, and `handler` the method an API framework endpoint
/// is served by, as `<import path>.<Type>.<Method>`, empty for any other
/// endpoint, and `body_limit` the most bytes such an endpoint's request body
/// may hold, `null` for no limit. A service's process lists its own routes; one running the whole
/// app (`encore exec`, or `encore test` outside any service) every hosted service's. Like
/// [`encore_app_meta_json`](super::meta::encore_app_meta_json) it reflects the
/// *effective* runtime configuration.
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
pub unsafe extern "C" fn encore_api_routes_json(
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

        match serde_json::to_vec(&rt.rt().runtime_config().routes) {
            Ok(json) => {
                *out = buf_from_vec(json);
                ENCORE_OK
            }
            Err(err) => {
                set_err(
                    out_err,
                    format!("encore: failed to serialize the API routes: {err}"),
                );
                ENCORE_ERR
            }
        }
    })
}
