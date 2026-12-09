//! Graceful shutdown, for a host that receives the shutdown signals itself.
//!
//! The runtime owns the shutdown: its deadline, draining Pub/Sub, closing the
//! infrastructure, flushing telemetry, and the outcome. The host tells it when
//! to begin and when the app has drained its own work, and waits on its
//! phases, as the Rust SDK does in-process:
//!
//! ```c
//! encore_shutdown_begin(rt, cooperative, &err);  // on SIGTERM / SIGINT
//! // ...drain the app's own work, until ENCORE_SHUTDOWN_CLEANUP at the latest...
//! encore_shutdown_mark_application_drained(rt);
//! int code;
//! encore_shutdown_wait(rt, ENCORE_SHUTDOWN_COMPLETED, &code, &err);
//! exit(code);
//! ```
//!
//! A host that cannot wait any longer, say on a second signal, calls
//! [`encore_shutdown_force_cleanup`] to stop waiting for whatever is still
//! draining.
//!
//! On Windows, which has no SIGTERM, the daemon asks a process to stop
//! through an event, which a host waits for on a thread of its own with
//! [`encore_stop_requested_wait`], and takes as it takes SIGTERM.

use std::ffi::{c_char, c_int};

use super::abi::*;
use crate::shutdown::{ShutdownError, ShutdownPhase, ShutdownResult};

/// Pub/Sub has stopped fetching messages; those in flight are draining.
pub const ENCORE_SHUTDOWN_STARTED: u8 = 1;
/// Draining is over, the app's own included when the shutdown is cooperative,
/// or the deadline passed: the infrastructure is being closed.
pub const ENCORE_SHUTDOWN_CLEANUP: u8 = 2;
/// Cleanup is done; the outcome is known.
pub const ENCORE_SHUTDOWN_COMPLETED: u8 = 3;

/// The shutdown completed within its deadline.
pub const ENCORE_SHUTDOWN_RESULT_SUCCESS: u8 = 1;
/// The deadline passed before draining was over or cleanup was done.
pub const ENCORE_SHUTDOWN_RESULT_TIMEOUT: u8 = 2;
/// Cleanup failed.
pub const ENCORE_SHUTDOWN_RESULT_FAILED: u8 = 3;

/// Begin the graceful shutdown, and arm a safety net that exits the process
/// if it is still running long after the shutdown deadline. Only the first
/// call has an effect; it chooses whether the shutdown is `cooperative`: if
/// so, cleanup waits for [`encore_shutdown_mark_application_drained`], or the
/// deadline.
///
/// # Safety
/// `rt` must be a valid runtime handle. `out_err` must be NULL or point to a
/// writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_shutdown_begin(
    rt: *mut EncoreRuntime,
    cooperative: bool,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let core = rt.rt();
        let _guard = rt.handle().enter();
        if core.shutdown_controller().phase() == ShutdownPhase::NotStarted {
            crate::shutdown::arm_force_exit(
                core.shutdown_config().clone(),
                core.resources().serving(),
            );
        }
        core.shutdown_controller().begin(cooperative);
        ENCORE_OK
    })
}

/// Tell the runtime the app has drained its own work, so a cooperative
/// shutdown's cleanup may proceed.
///
/// # Safety
/// `rt` must be a valid runtime handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_shutdown_mark_application_drained(rt: *mut EncoreRuntime) {
    if let Some(rt) = rt.as_ref() {
        rt.rt().shutdown_controller().mark_application_drained();
    }
}

/// Block until the shutdown has reached `phase`: one of
/// [`ENCORE_SHUTDOWN_STARTED`], [`ENCORE_SHUTDOWN_CLEANUP`] and
/// [`ENCORE_SHUTDOWN_COMPLETED`]. For the last, `*out_code` (when non-NULL) is
/// the process exit code: 0 when the shutdown completed within its deadline,
/// else 1.
///
/// Fails if the shutdown has not begun.
///
/// # Safety
/// `rt` must be a valid runtime handle. `out_code` must be NULL or point to a
/// writable `int`. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_shutdown_wait(
    rt: *mut EncoreRuntime,
    phase: u8,
    out_code: *mut c_int,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let core = rt.rt().clone();
        let result: Result<Option<ShutdownResult>, ShutdownError> = match phase {
            ENCORE_SHUTDOWN_STARTED => block_on(rt.handle(), async move {
                core.shutdown_controller().started().await.map(|_| None)
            }),
            ENCORE_SHUTDOWN_CLEANUP => block_on(rt.handle(), async move {
                core.shutdown_controller().cleanup().await.map(|_| None)
            }),
            ENCORE_SHUTDOWN_COMPLETED => block_on(rt.handle(), async move {
                core.shutdown_controller().completed().await.map(Some)
            }),
            _ => {
                set_err(out_err, format!("encore: unknown shutdown phase {phase}"));
                return ENCORE_ERR;
            }
        };
        match result {
            Ok(result) => {
                if let (Some(result), false) = (result, out_code.is_null()) {
                    *out_code = result.code();
                }
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("encore: {err}"));
                ENCORE_ERR
            }
        }
    })
}

/// Stop waiting for what is still draining, the app's own work and Pub/Sub
/// handlers alike, and proceed to cleanup now. Handlers still running are not
/// stopped, and the outcome is not changed by itself. Repeated calls are
/// harmless.
///
/// In a gateway program that owns the container's external port, whose
/// gateway drains before the shutdown proceeds, the first call ends that
/// drain instead: the gateway stops taking requests and finishes those it
/// took, as on the second signal to the container's gateway process.
///
/// Fails if the shutdown has not begun.
///
/// # Safety
/// `rt` must be a valid runtime handle. `out_err` must be NULL or point to a
/// writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_shutdown_force_cleanup(
    rt: *mut EncoreRuntime,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        match rt.rt().shutdown_controller().force_cleanup() {
            Ok(()) => ENCORE_OK,
            Err(err) => {
                set_err(out_err, format!("encore: {err}"));
                ENCORE_ERR
            }
        }
    })
}

/// The shutdown's outcome: one of [`ENCORE_SHUTDOWN_RESULT_SUCCESS`],
/// [`ENCORE_SHUTDOWN_RESULT_TIMEOUT`] and [`ENCORE_SHUTDOWN_RESULT_FAILED`], or
/// 0 while it is not yet known. A timeout is known as soon as the deadline
/// passes, before cleanup is done.
///
/// # Safety
/// `rt` must be NULL or a valid runtime handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_shutdown_result(rt: *mut EncoreRuntime) -> u8 {
    let Some(rt) = rt.as_ref() else {
        return 0;
    };
    match rt.rt().shutdown_controller().state().result {
        None => 0,
        Some(ShutdownResult::Success) => ENCORE_SHUTDOWN_RESULT_SUCCESS,
        Some(ShutdownResult::Timeout) => ENCORE_SHUTDOWN_RESULT_TIMEOUT,
        Some(ShutdownResult::Failed) => ENCORE_SHUTDOWN_RESULT_FAILED,
    }
}

/// Block the calling thread until the process that started this one asks it
/// to stop, then write 1 to `*out_requested`: on Windows, where there is no
/// SIGTERM, by setting the event `ENCORE_STOP_EVENT` names. Write 0 at once
/// when there is no such request to wait for: on Unix, where the stop is
/// SIGTERM, and when the process was started without a stop event (not by
/// the daemon, or by one from before it).
///
/// Waiting tells the daemon that the process takes the event as its stop, so
/// that it asks through the event alone, and not with Ctrl-Break: call it only
/// to take a request as SIGTERM is taken, beginning the shutdown. Call it on
/// a thread of its own (a goroutine, a Python thread); it does not need the
/// runtime, and every call waits for the same request.
///
/// # Safety
/// `out_requested` must point to a writable `int`. `out_err` must be NULL or
/// point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_stop_requested_wait(
    out_requested: *mut c_int,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        if out_requested.is_null() {
            set_err(out_err, "encore: out_requested is NULL");
            return ENCORE_ERR;
        }
        match encore_os::signal::wait_stop_request() {
            Ok(requested) => {
                *out_requested = c_int::from(requested);
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("encore: wait for the stop request: {err}"));
                ENCORE_ERR
            }
        }
    })
}
