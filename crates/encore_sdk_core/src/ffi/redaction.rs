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

/// Policy-filtered attributes for a server span. Release each buffer with
/// `encore_buf_free`. Empty fields are omitted from telemetry.
#[repr(C)]
pub struct EncoreHttpSpanAttrs {
    /// A matched route takes precedence over the handler's route, even if empty.
    pub matched: bool,
    pub route: EncoreBuf,
    pub path: EncoreBuf,
    pub query: EncoreBuf,
    pub user_agent: EncoreBuf,
}

/// Resolve the URL and optional User-Agent against one HTTP redaction policy.
/// An invalid User-Agent is omitted independently of URL redaction.
///
/// # Safety
/// The runtime and input slices must be valid for the call. `out` must be
/// writable and `out_err` must be null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_redact_http_span(
    rt: *mut EncoreRuntime,
    method: EncoreBytesRef,
    target: EncoreBytesRef,
    user_agent: EncoreBytesRef,
    out: *mut EncoreHttpSpanAttrs,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: missing HTTP span output");
            return ENCORE_ERR;
        }
        let http = match crate::redaction_binding::http_redactor(
            rt.rt().redactor(),
            bytes(method.data, method.len),
            bytes(target.data, target.len),
        ) {
            Ok(http) => http,
            Err(err) => {
                set_err(out_err, err);
                return ENCORE_ERR;
            }
        };
        let url = http.request_url();
        let agent = std::str::from_utf8(bytes(user_agent.data, user_agent.len))
            .ok()
            .filter(|s| !s.is_empty())
            .and_then(|s| crate::redaction_binding::parse_headers([("user-agent", s)]).ok())
            .and_then(|headers| http.request_user_agent(&headers));
        let field = |s: Option<String>| buf_from_vec(s.unwrap_or_default().into_bytes());
        *out = EncoreHttpSpanAttrs {
            matched: url.route.is_some(),
            route: field(url.route),
            path: field(url.path),
            query: field(url.query),
            user_agent: field(agent),
        };
        ENCORE_OK
    })
}
