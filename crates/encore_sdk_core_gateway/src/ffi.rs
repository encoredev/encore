//! The C ABI of a gateway program's Middleware, for a binding that pulls
//! their hook events ([`encore_gateway_next`]) and answers them
//! ([`encore_gateway_reply`]): the Go SDK's `sdk.encore.dev/v2/gateway`.
//!
//! ```c
//! uint32_t id;
//! encore_gateway_register(rt, "{\"name\":\"auth\",\"interest\":{…}}", &id, &err);
//! encore_gateway_serve(rt, &err);            // returns once listening
//! for (;;) {                                  // on a few threads
//!     EncoreBuf batch;
//!     int rc = encore_gateway_next(rt, 64, 1000, &batch, &err);
//!     if (rc == ENCORE_GATEWAY_CLOSED) break;
//!     if (rc == ENCORE_GATEWAY_TIMEOUT) continue;
//!     // each event awaiting a reply:
//!     encore_gateway_reply(rt, event_id, reply, reply_len, &err);
//!     encore_buf_free(batch);
//! }
//! ```
//!
//! The encodings of a batch and a reply are documented in
//! `crates/encore_sdk_core_gateway/src/packed.rs`; the conventions — status
//! codes, `out_err`, ownership — are the SDK core's (`FFI.md`).
//!
//! A process serves one gateway: these functions share one set of
//! Middleware, whichever runtime handle they are passed.

// Every function here is an `unsafe` C entry point whose safety contract its
// doc states; its body is one unsafe context, as before edition 2024.
#![allow(unsafe_op_in_unsafe_fn)]

use std::ffi::{c_char, c_int};
use std::sync::OnceLock;
use std::time::Duration;

use encore_gateway::program::ProgramEnv;
use encore_sdk_core::ffi::{
    ENCORE_ERR, ENCORE_OK, EncoreBuf, EncoreRuntime, buf_from_vec, bytes, cstr, guard, runtime_ref,
    set_err,
};

use crate::host::{Host, Next};

/// [`encore_gateway_next`]: no event came within the timeout.
pub const ENCORE_GATEWAY_TIMEOUT: c_int = 1;
/// [`encore_gateway_next`]: the gateway has stopped and every event has
/// been taken; none will come.
pub const ENCORE_GATEWAY_CLOSED: c_int = 2;
/// [`encore_gateway_reply`]: no hook waits for the event any more; it
/// timed out, and the reply is dropped. Not an error.
pub const ENCORE_GATEWAY_EXPIRED: c_int = 1;

/// The process's gateway program.
fn host() -> &'static Host {
    static HOST: OnceLock<Host> = OnceLock::new();
    HOST.get_or_init(Host::new)
}

/// Registers a Middleware, after those registered before, and writes its id
/// to `*out_id`: the id its hook events name.
///
/// `spec_json` states it, with its Interest:
/// `{"name": "auth", "interest": {"hooks": ["request"], "match": …, "reads":
/// …}, "timeoutMs": 2000, "maxConcurrency": 100, "onError": "failOpen"}`.
/// Its name and interest are checked by [`encore_gateway_serve`].
///
/// Fails once the gateway is served.
///
/// # Safety
/// `rt` must be a valid runtime handle, `spec_json` a valid C string, and
/// `out_id` writable. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_gateway_register(
    rt: *mut EncoreRuntime,
    spec_json: *const c_char,
    out_id: *mut u32,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(_rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(spec) = cstr(spec_json, out_err, "middleware spec") else {
            return ENCORE_ERR;
        };
        if out_id.is_null() {
            set_err(out_err, "encore: out_id must not be null");
            return ENCORE_ERR;
        }
        match host().register(spec) {
            Ok(id) => {
                *out_id = id;
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("encore: {err}"));
                ENCORE_ERR
            }
        }
    })
}

/// Serves the gateway this process hosts, where `ENCORE_GATEWAY_LISTEN`
/// says, with the Middleware registered, until the runtime's graceful
/// shutdown: when it begins, the gateway stops taking requests, and cleanup
/// waits for those it took and their `complete` events. A gateway owning the
/// container's external port drains first, holding the shutdown back until
/// `encore_shutdown_force_cleanup` or its drain budget ends the drain
/// ([`Host::serve`]). Returns once the gateway is listening.
///
/// Fails when the runtime config hosts no gateway, a Middleware is invalid
/// (a name not kebab-case or repeated, an Interest that does not compile),
/// or the address cannot be listened on; and on a second call.
///
/// # Safety
/// `rt` must be a valid runtime handle. `out_err` must be NULL or point to a
/// writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_gateway_serve(
    rt: *mut EncoreRuntime,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let env = match ProgramEnv::from_env() {
            Ok(env) => env,
            Err(err) => {
                set_err(out_err, format!("encore: {err}"));
                return ENCORE_ERR;
            }
        };
        let core = rt.rt();
        match host().serve(
            core.config_proto(),
            &env,
            rt.handle(),
            core.resources().serving(),
        ) {
            Ok(listen) => {
                ::log::debug!("serving the gateway on {listen}");
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("encore: {err}"));
                ENCORE_ERR
            }
        }
    })
}

/// Blocks until at least one hook event is queued, or `timeout_ms` passes,
/// and takes up to `max_events` of them as one packed batch, written to
/// `*out_batch`, which the caller releases with `encore_buf_free`.
///
/// Returns `ENCORE_OK` with a batch, [`ENCORE_GATEWAY_TIMEOUT`] without
/// one, or [`ENCORE_GATEWAY_CLOSED`] once the gateway has stopped and every
/// event has been taken. Safe to call from several threads at once: the
/// batches' sequence numbers order their events.
///
/// # Safety
/// `rt` must be a valid runtime handle and `out_batch` must point to a
/// writable [`EncoreBuf`]. `out_err` must be NULL or point to a writable
/// `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_gateway_next(
    rt: *mut EncoreRuntime,
    max_events: u32,
    timeout_ms: u64,
    out_batch: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        if rt.is_null() {
            set_err(out_err, "encore: runtime handle must not be null");
            return ENCORE_ERR;
        }
        if out_batch.is_null() {
            set_err(out_err, "encore: out_batch must not be null");
            return ENCORE_ERR;
        }
        match host().next(max_events as usize, Duration::from_millis(timeout_ms)) {
            Next::Batch(batch) => {
                *out_batch = buf_from_vec(batch);
                ENCORE_OK
            }
            Next::Timeout => ENCORE_GATEWAY_TIMEOUT,
            Next::Closed => ENCORE_GATEWAY_CLOSED,
        }
    })
}

/// Answers the `request` or `response` event `event_id` with the packed
/// reply `(reply, reply_len)`. Does not block.
///
/// Returns [`ENCORE_GATEWAY_EXPIRED`] when no hook waits for the event any
/// more. A reply that does not decode fails the hook, as an error, and is
/// `ENCORE_ERR`.
///
/// # Safety
/// `rt` must be a valid runtime handle and `(reply, reply_len)` a valid
/// byte range. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_gateway_reply(
    rt: *mut EncoreRuntime,
    event_id: u64,
    reply: *const u8,
    reply_len: usize,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        if rt.is_null() {
            set_err(out_err, "encore: runtime handle must not be null");
            return ENCORE_ERR;
        }
        match host().reply(event_id, bytes(reply, reply_len)) {
            Ok(true) => ENCORE_OK,
            Ok(false) => ENCORE_GATEWAY_EXPIRED,
            Err(err) => {
                set_err(out_err, format!("encore: {err}"));
                ENCORE_ERR
            }
        }
    })
}
