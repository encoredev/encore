//! Runtime lifecycle: construction and freeing.

use std::ffi::c_char;
use std::sync::Arc;

use prost::Message;

use super::abi::*;
use crate::Runtime;
use crate::encore::runtime::v1 as runtimepb;

/// Create a runtime from the ambient Encore environment.
///
/// Reads the runtime configuration from the standard Encore environment
/// variables (`ENCORE_RUNTIME_CONFIG`, `ENCORE_INFRA_CONFIG_PATH`, …), exactly
/// as the first-party Encore runtimes do. This is the simplest entry point when
/// the process is launched by Encore's supervisor.
///
/// On success returns a non-NULL [`EncoreRuntime`] handle and writes nothing to
/// `out_err`. On failure returns NULL and, if `out_err` is non-NULL, writes an
/// owned error string the caller must release with [`encore_string_free`].
///
/// # Safety
/// `out_err` must be NULL or a valid pointer to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_runtime_new_from_env(
    out_err: *mut *mut c_char,
) -> *mut EncoreRuntime {
    super::ensure_initialized();
    let result = std::panic::catch_unwind(|| {
        Runtime::builder()
            // In `encore test` / `encore exec` mode (ENCORE_TEST / ENCORE_EXEC
            // set) these connect to the daemon and supply the config over the
            // orchestration stream; no-ops otherwise, so the env-var path below
            // applies as usual.
            .with_test_mode_from_env()
            .with_exec_mode_from_env()
            .with_runtime_config_from_env()
            .build()
    });
    match result {
        Ok(Ok(rt)) => Box::into_raw(Box::new(EncoreRuntime::new(Arc::new(rt)))),
        Ok(Err(err)) => {
            set_err(
                out_err,
                format!("encore: failed to initialize runtime: {err:#}"),
            );
            std::ptr::null_mut()
        }
        Err(_) => {
            set_err(out_err, "encore: panic while initializing runtime");
            std::ptr::null_mut()
        }
    }
}

/// Create a runtime from explicit, caller-supplied configuration.
///
/// `runtime_config` / `runtime_config_len` is a serialized
/// `encore.runtime.v1.RuntimeConfig` protobuf.
///
/// On success returns a non-NULL handle. On failure returns NULL and writes an
/// owned error string to `out_err` (when non-NULL).
///
/// # Safety
/// `(runtime_config, runtime_config_len)` must describe a valid,
/// fully-initialized byte range (or be `(NULL, 0)` for an empty message).
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_runtime_new_from_config(
    runtime_config: *const u8,
    runtime_config_len: usize,
    out_err: *mut *mut c_char,
) -> *mut EncoreRuntime {
    super::ensure_initialized();

    let cfg_bytes = bytes(runtime_config, runtime_config_len);

    let cfg = match runtimepb::RuntimeConfig::decode(cfg_bytes) {
        Ok(cfg) => cfg,
        Err(err) => {
            set_err(
                out_err,
                format!("encore: invalid runtime config proto: {err}"),
            );
            return std::ptr::null_mut();
        }
    };

    let result = std::panic::catch_unwind(|| Runtime::builder().with_runtime_config(cfg).build());
    match result {
        Ok(Ok(rt)) => Box::into_raw(Box::new(EncoreRuntime::new(Arc::new(rt)))),
        Ok(Err(err)) => {
            set_err(
                out_err,
                format!("encore: failed to initialize runtime: {err:#}"),
            );
            std::ptr::null_mut()
        }
        Err(_) => {
            set_err(out_err, "encore: panic while initializing runtime");
            std::ptr::null_mut()
        }
    }
}

/// Block the calling thread until the process receives a shutdown signal, then
/// gracefully drain pubsub subscriptions, flush observability data, and call
/// `exit(0)`.
///
/// This is the "run forever" entry point for processes whose lifetime is owned
/// entirely by the Encore runtime. Hosts that manage their own shutdown
/// lifecycle (such as the Go SDK, which has its own signal handling) should
/// instead drive the shutdown with [`super::shutdown`] and never call this
/// function. **This function does not return.**
///
/// # Safety
/// `rt` must be a valid runtime handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_runtime_run_blocking(rt: *mut EncoreRuntime) {
    let Some(rt) = rt.as_ref() else {
        return;
    };
    rt.rt().run_blocking();
}

/// Free a runtime handle created by one of the `encore_runtime_new_*`
/// constructors. Passing NULL is a no-op. After this call the handle and every
/// resource handle derived from it are invalid.
///
/// # Safety
/// `rt` must be a handle returned by this library and not already freed, and no
/// other thread may use it concurrently with this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_runtime_free(rt: *mut EncoreRuntime) {
    if !rt.is_null() {
        drop(Box::from_raw(rt));
    }
}
