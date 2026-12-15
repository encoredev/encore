//! App config: a config's value now, and waiting for a new one.
//!
//! A config is named by its name alone: a config name has one scope across the
//! app, so the configs given to the service this process hosts have distinct
//! names, whatever their scopes.
//!
//! The runtime validated every value it holds against the config's schema, so
//! a value read here satisfies it; the host decodes it. A host reads the
//! revision cheaply with [`encore_config_revision`] and the value, which is
//! copied out, only when the revision changed.

use std::ffi::{c_char, c_int};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use super::abi::*;
use crate::config::Config;

/// Looks the config `name` up in `rt`. `None` when the runtime has no such
/// config.
fn lookup(rt: &EncoreRuntime, name: &str) -> Option<Arc<Config>> {
    rt.rt().configs().get(name)
}

/// The revision of a config's value now: a number that grows whenever the
/// value changes, 0 for the value the process started with.
///
/// Writes `*out_found` = 1 and `*out_revision` when the runtime has the config,
/// and `*out_found` = 0 when it has none (its value is then the type's
/// defaults).
///
/// # Safety
/// `rt` must be a valid runtime handle, `name` a valid C string, `out_found`
/// and `out_revision` writable. `out_err` must be NULL or point to a writable
/// `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_config_revision(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out_found: *mut c_int,
    out_revision: *mut u64,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "config name") else {
            return ENCORE_ERR;
        };
        if out_found.is_null() || out_revision.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        match lookup(&rt, name) {
            Some(config) => {
                *out_found = 1;
                *out_revision = config.current().number;
            }
            None => {
                *out_found = 0;
                *out_revision = 0;
            }
        }
        ENCORE_OK
    })
}

/// Gives the caller a reference to the config's atomic revision counter,
/// or NULL in `*out` when the runtime has no such config. The counter starts
/// at zero. Read it only with atomic 64-bit loads, never write it, and
/// release it with [`encore_config_counter_free`] after the last read.
///
/// # Safety
/// `rt` must be a valid runtime handle, `name` a valid C string and `out`
/// writable. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_config_counter(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out: *mut *const u64,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "config name") else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out must not be null");
            return ENCORE_ERR;
        }
        // AtomicU64 has the same size and bit validity as u64 and is
        // aligned for atomic loads. Keep the allocation alive for the host.
        *out = match lookup(&rt, name) {
            Some(config) => Arc::into_raw(config.revision.clone()).cast(),
            None => std::ptr::null(),
        };
        ENCORE_OK
    })
}

/// Releases the caller's reference to a config's revision counter.
///
/// # Safety
/// `counter` must be NULL or a reference returned by [`encore_config_counter`],
/// not already released or still in use.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_config_counter_free(counter: *const u64) {
    if !counter.is_null() {
        drop(Arc::from_raw(counter.cast::<AtomicU64>()));
    }
}

/// A config's value now, as JSON, with a placeholder
/// (`{"$encore_secret": "<name>"}`) where each field that reads a
/// secret goes, and its revision.
///
/// Writes `*out_found` = 0, and nothing else, when the runtime has no such
/// config. Otherwise `*out_found` = 1, `*out_revision`, and the JSON to `*out`,
/// an owned [`EncoreBuf`] the caller releases with `encore_buf_free`.
///
/// # Safety
/// As [`encore_config_revision`]; `out` must point to a writable [`EncoreBuf`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_config_get(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out_found: *mut c_int,
    out_revision: *mut u64,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "config name") else {
            return ENCORE_ERR;
        };
        if out_found.is_null() || out_revision.is_null() || out.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        let Some(config) = lookup(&rt, name) else {
            *out_found = 0;
            return ENCORE_OK;
        };
        let revision = config.current();
        let json = match serde_json::to_vec(&revision.value) {
            Ok(json) => json,
            Err(err) => {
                set_err(out_err, format!("encore: encode config {name:?}: {err}"));
                return ENCORE_ERR;
            }
        };
        *out_found = 1;
        *out_revision = revision.number;
        *out = buf_from_vec(json);
        ENCORE_OK
    })
}

/// Waits until a config's revision is newer than `after`, or `timeout_ms`
/// passes, and writes the revision then to `*out_revision`: newer than `after`
/// when the value changed, not when the wait timed out.
///
/// Blocks the calling thread, or completes through `done`: see
/// [`EncoreCompletion`].
///
/// Fails when the runtime has no such config, which then never changes.
///
/// # Safety
/// As [`encore_config_revision`]; `out_revision` must be writable, as `done`
/// says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_config_wait(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    after: u64,
    timeout_ms: u64,
    out_revision: *mut u64,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "config name") else {
            return ENCORE_ERR;
        };
        if out_revision.is_null() {
            set_err(out_err, "encore: out_revision must not be null");
            return ENCORE_ERR;
        }
        let Some(config) = lookup(&rt, name) else {
            set_err(
                out_err,
                format!("encore: the runtime has no config {name:?}, so it never changes"),
            );
            return ENCORE_ERR;
        };
        let mut changes = config.subscribe();
        let timeout = Duration::from_millis(timeout_ms);
        let handle = rt.handle().clone();
        let fut = async move {
            let _ = tokio::time::timeout(timeout, changes.wait_for(|r| r.number > after)).await;
        };
        complete(&handle, done, out_err, fut, move |()| {
            *out_revision = config.current().number;
            ENCORE_OK
        })
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;

    use super::*;

    /// The calls themselves are covered end to end by the Go SDK's tests,
    /// which drive them over cgo against a real runtime.
    #[test]
    fn a_null_runtime_is_an_error_not_a_crash() {
        let name = CString::new("nothing").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        let status = unsafe {
            encore_config_revision(
                std::ptr::null_mut(),
                name.as_ptr(),
                &mut 0,
                &mut 0,
                &mut err,
            )
        };
        assert_eq!(status, ENCORE_ERR);
        assert!(!err.is_null());
        unsafe { encore_string_free(err) };
    }
}
