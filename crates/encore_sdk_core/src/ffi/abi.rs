//! Core ABI primitives shared by every Encore SDK C-API module.
//!
//! This module defines the calling conventions, ownership rules, and helper
//! types that the rest of the FFI surface builds on. Anything in here that is
//! marked `#[unsafe(no_mangle)] pub extern "C"` is part of the stable C ABI and is
//! reflected into the generated `include/encore_sdk_core.h` header.
//!
//! # Calling conventions
//!
//! * **Status codes.** Fallible functions return an [`EncoreStatus`] (`int`).
//!   [`ENCORE_OK`] (`0`) means success. [`ENCORE_ERR`] (`-1`) means failure;
//!   on failure the function writes an owned, NUL-terminated error string to
//!   the `out_err` out-parameter (when non-NULL). A handful of functions return
//!   additional positive status codes with operation-specific meaning (for
//!   example a Redis error reply, `ENCORE_REDIS_ERROR_REPLY`).
//!
//! * **Error strings.** Errors are reported through an `out_err: char**`
//!   out-parameter, never through global or thread-local state. This is
//!   deliberate: a cgo call may be scheduled onto any OS thread, and Go may run
//!   the call and a subsequent "fetch last error" call on *different* threads,
//!   so thread-local error state is unsound. The caller owns the returned
//!   string and must release it with [`encore_string_free`].
//!
//! * **Ownership.** Every pointer or buffer returned by the library is owned by
//!   the caller and must be released with the matching `*_free` function
//!   ([`encore_string_free`], [`encore_buf_free`], or the per-handle `*_free`
//!   functions). Conversely, every pointer the caller
//!   passes *in* is borrowed only for the duration of the call; the library
//!   copies anything it needs to retain. Passing a null handle/pointer where one
//!   is required yields [`ENCORE_ERR`] rather than a crash.
//!
//! * **Threading.** Handles are safe to use concurrently from multiple threads
//!   unless documented otherwise. Blocking functions run the underlying async
//!   work on the runtime's internal Tokio thread pool and block the calling
//!   thread until it completes; they must not be called from a thread that is
//!   itself executing inside the runtime's async context. Those that take an
//!   [`EncoreCompletion`] can instead return at once and report their result
//!   through a callback, holding no thread while they wait.

use std::ffi::{CStr, CString, c_char, c_int};
use std::future::Future;
use std::panic::AssertUnwindSafe;

use crate::Runtime;
use std::sync::Arc;

/// Status code returned by fallible C-API functions. See [`ENCORE_OK`] etc.
pub type EncoreStatus = c_int;

/// The operation succeeded.
pub const ENCORE_OK: EncoreStatus = 0;

/// The operation failed. When this is returned, the function's `out_err`
/// out-parameter (if non-NULL) has been set to an owned error string that the
/// caller must release with [`encore_string_free`].
pub const ENCORE_ERR: EncoreStatus = -1;

/// An owned, heap-allocated byte buffer handed across the FFI boundary.
///
/// The bytes are *not* NUL-terminated and may contain interior NUL bytes;
/// always use [`EncoreBuf::len`] to determine the length. Release with
/// [`encore_buf_free`]. A zeroed value (`{NULL, 0, 0}`) represents "no buffer".
#[repr(C)]
pub struct EncoreBuf {
    /// Pointer to the first byte, or NULL if empty.
    pub data: *mut u8,
    /// Number of valid bytes pointed to by `data`.
    pub len: usize,
    /// Allocation capacity; used internally by [`encore_buf_free`]. Do not
    /// modify.
    pub cap: usize,
}

impl EncoreBuf {
    /// An empty buffer (`{NULL, 0, 0}`).
    pub fn empty() -> Self {
        EncoreBuf {
            data: std::ptr::null_mut(),
            len: 0,
            cap: 0,
        }
    }
}

/// A borrowed (caller-owned) view of a byte slice passed *into* the library.
///
/// Used for the byte fields of a log record. The library never retains the
/// pointer beyond the duration of the call.
#[repr(C)]
pub struct EncoreBytesRef {
    /// Pointer to the first byte. May be NULL only when `len == 0`.
    pub data: *const u8,
    /// Number of bytes.
    pub len: usize,
}

/// Wraps a raw `*mut c_void` (typically a Go-side `unsafe.Pointer` or handle)
/// so it can be moved into Tokio tasks and stored in `Send + Sync` callbacks.
///
/// Safety: the wrapped pointer is opaque to Rust and is only ever passed back
/// to the foreign callback that supplied it. The foreign side is responsible
/// for keeping whatever it points at alive for as long as the registration is
/// active.
#[derive(Clone, Copy)]
pub(crate) struct SendPtr(pub *mut std::ffi::c_void);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

/// Opaque handle to an initialized Encore runtime.
///
/// Created with one of the `encore_runtime_new_*` constructors and released
/// with `encore_runtime_free`. The handle is internally reference-counted and
/// safe to share across threads. All resource accessors (pubsub topics, cache
/// clients, buckets, …) ultimately resolve through this handle.
pub struct EncoreRuntime {
    pub(crate) inner: Arc<Runtime>,
}

impl EncoreRuntime {
    pub(crate) fn new(inner: Arc<Runtime>) -> Self {
        EncoreRuntime { inner }
    }

    /// Borrow the underlying [`Runtime`].
    pub fn rt(&self) -> &Arc<Runtime> {
        &self.inner
    }

    /// The runtime's Tokio handle, used to drive async work to completion.
    pub fn handle(&self) -> &tokio::runtime::Handle {
        self.inner.tokio_handle()
    }
}

// ---------------------------------------------------------------------------
// Pointer / string / buffer helpers: this crate's, and those of the variants
// of the library built on it (the gateway variant, `encore-sdk-core-gateway`),
// so their functions follow the same conventions.
// ---------------------------------------------------------------------------

/// Borrow an `EncoreRuntime` from a raw pointer, setting `out_err` and
/// returning `None` if it is null.
///
/// # Safety
/// `rt` must be NULL or a valid runtime handle that outlives the borrow, and
/// `out_err` NULL or point to a writable `char*`.
pub unsafe fn runtime_ref<'a>(
    rt: *mut EncoreRuntime,
    out_err: *mut *mut c_char,
) -> Option<RuntimeRef<'a>> {
    match rt.as_ref() {
        Some(r) => Some(RuntimeRef {
            _ctx: r.handle().enter(),
            rt: r,
        }),
        None => {
            set_err(out_err, "encore: runtime handle must not be null");
            None
        }
    }
}

/// A borrowed runtime with its Tokio context entered for the duration of the
/// call.
///
/// # Why entering matters on every call, not just the async ones
///
/// A resource is built the first time it is named, and a provider's constructor
/// may `tokio::spawn` its own background task — NSQ's producer does, to serialize
/// publishes onto one connection. `tokio::spawn` reads the runtime from
/// *thread-local* context, and an FFI call arrives on a foreign thread that has
/// none, so the first publish of a process panicked inside the constructor
/// (`there is no reactor running`) rather than anywhere near the async work.
///
/// Entering here rather than at each call site is deliberate: which resolutions
/// build something lazily is a fact about the providers, not about the FFI, and a
/// list of entry points to remember would be wrong the moment a provider gained a
/// background task.
///
/// Safe to hold across [`block_on`]: that spawns onto the handle and waits on a
/// channel rather than entering the runtime on this thread, so there is no nested
/// runtime to conflict with.
pub struct RuntimeRef<'a> {
    rt: &'a EncoreRuntime,
    _ctx: tokio::runtime::EnterGuard<'a>,
}

impl std::ops::Deref for RuntimeRef<'_> {
    type Target = EncoreRuntime;

    fn deref(&self) -> &Self::Target {
        self.rt
    }
}

/// Convert a borrowed C string to a Rust `&str`, reporting a descriptive error
/// (named by `what`) through `out_err` on null or invalid UTF-8.
///
/// # Safety
/// `ptr` must be NULL or a NUL-terminated string that outlives the borrow,
/// and `out_err` NULL or point to a writable `char*`.
pub unsafe fn cstr<'a>(
    ptr: *const c_char,
    out_err: *mut *mut c_char,
    what: &str,
) -> Option<&'a str> {
    if ptr.is_null() {
        set_err(out_err, format!("encore: {what} must not be null"));
        return None;
    }
    match CStr::from_ptr(ptr).to_str() {
        Ok(s) => Some(s),
        Err(_) => {
            set_err(out_err, format!("encore: {what} is not valid UTF-8"));
            None
        }
    }
}

/// Like [`cstr`] but treats a null pointer as `None` without error (for
/// optional string arguments).
pub(crate) unsafe fn opt_cstr<'a>(
    ptr: *const c_char,
    out_err: *mut *mut c_char,
    what: &str,
) -> Result<Option<&'a str>, ()> {
    if ptr.is_null() {
        return Ok(None);
    }
    match CStr::from_ptr(ptr).to_str() {
        Ok(s) => Ok(Some(s)),
        Err(_) => {
            set_err(out_err, format!("encore: {what} is not valid UTF-8"));
            Err(())
        }
    }
}

/// Borrow a byte slice from a `(ptr, len)` pair. A null pointer with non-zero
/// length is treated as empty.
///
/// # Safety
/// `ptr` must be NULL or point to `len` readable bytes that outlive the
/// borrow.
pub unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(ptr, len)
    }
}

/// Allocate an owned C string from anything string-like. Any interior NUL byte
/// truncates the string at that point (the value is informational only).
pub(crate) fn owned_cstring(s: impl Into<Vec<u8>>) -> *mut c_char {
    let bytes = s.into();
    let cs = CString::new(bytes).unwrap_or_else(|e| {
        let nul = e.nul_position();
        let mut v = e.into_vec();
        v.truncate(nul);
        // Safe: truncated before the first interior NUL.
        CString::new(v).unwrap_or_default()
    });
    cs.into_raw()
}

/// Write an owned error string to `out_err` if it is non-null.
///
/// # Safety
/// `out_err` must be NULL or point to a writable `char*`, as every exported
/// function requires of its own `out_err`.
pub unsafe fn set_err(out_err: *mut *mut c_char, msg: impl Into<Vec<u8>>) {
    if !out_err.is_null() {
        *out_err = owned_cstring(msg);
    }
}

/// Move a `Vec<u8>` into an owned [`EncoreBuf`] (the buffer takes ownership of
/// the allocation; release with [`encore_buf_free`]).
pub fn buf_from_vec(mut v: Vec<u8>) -> EncoreBuf {
    if v.is_empty() {
        return EncoreBuf::empty();
    }
    let data = v.as_mut_ptr();
    let len = v.len();
    let cap = v.capacity();
    std::mem::forget(v);
    EncoreBuf { data, len, cap }
}

/// Run `f`, converting any panic into an [`ENCORE_ERR`] result rather than
/// letting it unwind across the FFI boundary (which would be undefined
/// behavior). Used to wrap every fallible exported function body.
///
/// # Safety
/// As for [`set_err`]: `out_err` must be NULL or point to a writable `char*`.
pub unsafe fn guard<F>(out_err: *mut *mut c_char, f: F) -> EncoreStatus
where
    F: FnOnce() -> EncoreStatus,
{
    match std::panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(code) => code,
        Err(_) => {
            set_err(out_err, "encore: panic in native call");
            ENCORE_ERR
        }
    }
}

/// Drive an async task to completion from a synchronous (non-async) thread.
///
/// The future is spawned onto the runtime's Tokio thread pool and the calling
/// thread blocks on a standard channel until it resolves. Unlike
/// [`tokio::runtime::Handle::block_on`], this is safe to call from a
/// `spawn_blocking` worker (it never enters the runtime on the current thread),
/// which matters because foreign subscription handlers may call back into the
/// library while running on such a thread.
///
/// The future must be `Send + 'static`; callers move owned (typically
/// `Arc`-cloned) handles into the async block to satisfy this.
pub(crate) fn block_on<F>(handle: &tokio::runtime::Handle, fut: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    handle.spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx.recv()
        .expect("encore ffi: runtime task dropped before producing a result")
}

/// The call was started and will finish asynchronously: see
/// [`EncoreCompletion`].
pub const ENCORE_PENDING: EncoreStatus = -2;

/// The function an asynchronous call calls when it has finished: once, on
/// one of the runtime's threads, after writing its out parameters, with the
/// status the call would have returned. It must return promptly (wake
/// whatever waits for the call, and no more): the thread runs other calls.
pub type EncoreCompleteFn = unsafe extern "C" fn(user_data: *mut std::ffi::c_void, status: c_int);

/// How a call that can block reports its result: by returning it, blocking
/// the calling thread until it has one, or asynchronously.
///
/// With `complete` NULL (a zeroed value), the call blocks.
///
/// Otherwise it returns at once. If it returns [`ENCORE_PENDING`], it has
/// started, and calls `complete(user_data, status)` once it has finished and
/// written its out parameters, which must therefore stay valid and writable
/// until then: memory the caller owns that the library may write from any
/// thread (for cgo, C memory, not Go memory). Any other status is the
/// call's result, its out parameters written, and `complete` is not called.
/// What the call reads from its other arguments it reads before returning.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EncoreCompletion {
    /// An [`EncoreCompleteFn`], or NULL to block.
    pub complete: Option<unsafe extern "C" fn(user_data: *mut std::ffi::c_void, status: c_int)>,
    pub user_data: *mut std::ffi::c_void,
}

impl EncoreCompletion {
    /// The completion that has a call block.
    pub const BLOCK: EncoreCompletion = EncoreCompletion {
        complete: None,
        user_data: std::ptr::null_mut(),
    };
}

/// Something only ever used as a call's contract allows from other threads:
/// an asynchronous call's out parameters, written once it finishes.
struct AssertSend<T>(T);
unsafe impl<T> Send for AssertSend<T> {}

/// Completes an asynchronous call once, when dropped: with the status set,
/// or with [`ENCORE_ERR`] if the call ended without one, as when its task
/// panicked or the runtime shut down before it finished.
struct Completer {
    complete: EncoreCompleteFn,
    user_data: SendPtr,
    out_err: AssertSend<*mut *mut c_char>,
    status: Option<EncoreStatus>,
}

impl Drop for Completer {
    fn drop(&mut self) {
        let status = match self.status {
            Some(status) => status,
            None => {
                // Safety: as the call's own out_err; see EncoreCompletion.
                unsafe {
                    set_err(
                        self.out_err.0,
                        "encore: the call ended without a result: it panicked, or the runtime shut down",
                    )
                };
                ENCORE_ERR
            }
        };
        // Safety: the caller's callback, called once, as EncoreCompletion says.
        unsafe { (self.complete)(self.user_data.0, status) };
    }
}

/// A call that waits, between its wakes: no task of the runtime's, only what
/// to make one of when what it waits for wakes it. A call is most often woken
/// once, by a task of the runtime's that has its answer, such as its
/// connection's, and then runs on that task's thread, right after it.
struct Parked {
    state: std::sync::Mutex<ParkState>,
    handle: tokio::runtime::Handle,
}

enum ParkState {
    /// Polled by the call itself, on the calling thread.
    Polling,
    /// Woken while so polled: for the call to hand to the runtime.
    Woken,
    /// Waiting to be woken, with what the runtime runs then.
    Waiting(std::pin::Pin<Box<dyn Future<Output = ()> + Send>>),
    /// Handed to the runtime, or done.
    Spawned,
}

impl Parked {
    fn state(&self) -> std::sync::MutexGuard<'_, ParkState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl std::task::Wake for Parked {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let task = {
            let mut state = self.state();
            match std::mem::replace(&mut *state, ParkState::Spawned) {
                ParkState::Polling | ParkState::Woken => {
                    *state = ParkState::Woken;
                    return;
                }
                ParkState::Waiting(task) => task,
                ParkState::Spawned => return,
            }
        };
        // Outside the lock: a runtime shutting down drops the task here,
        // which completes the call.
        self.handle.spawn(task);
    }
}

/// Runs `fut` on the runtime and reports its output, which `write` writes to
/// the call's out parameters, returning the call's status: blocking, or
/// asynchronously, as `done` says (see [`EncoreCompletion`]).
///
/// `fut` is first polled on the calling thread, in the runtime's context: a
/// call that need not wait finishes there, and returns its status at once,
/// without waking a runtime thread nor completing through `done`. One that
/// must has done what it can meanwhile, as sent its request. It becomes a
/// task of the runtime's only once what it waits for wakes it: see
/// [`Parked`].
///
/// # Safety
/// `write` may run on another thread once this has returned, so what it
/// writes to must be out parameters [`EncoreCompletion`] lets it write then,
/// as must `out_err`, the call's. `fut` must hold nothing borrowed from the
/// call's arguments.
pub(crate) unsafe fn complete<F, W>(
    handle: &tokio::runtime::Handle,
    done: EncoreCompletion,
    out_err: *mut *mut c_char,
    fut: F,
    write: W,
) -> EncoreStatus
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
    W: FnOnce(F::Output) -> EncoreStatus + 'static,
{
    let mut fut = Box::pin(fut);
    let Some(complete) = done.complete else {
        {
            let _runtime = handle.enter();
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            // The future moves to a task if it waits: its resources take the
            // task's waker as it polls them again there.
            if let std::task::Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
                return write(out);
            }
        }
        return write(block_on(handle, fut));
    };

    let parked = Arc::new(Parked {
        state: std::sync::Mutex::new(ParkState::Polling),
        handle: handle.clone(),
    });
    {
        let _runtime = handle.enter();
        let waker = std::task::Waker::from(parked.clone());
        let mut cx = std::task::Context::from_waker(&waker);
        if let std::task::Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return write(out);
        }
    }
    let mut completer = Completer {
        complete,
        user_data: SendPtr(done.user_data),
        out_err: AssertSend(out_err),
        status: None,
    };
    let write = AssertSend(write);
    let task = Box::pin(async move {
        let out = fut.await;
        let write = write;
        completer.status = Some(guard(completer.out_err.0, move || (write.0)(out)));
        drop(completer);
    });
    let woken = {
        let mut state = parked.state();
        match *state {
            // Woken as it was polled, or since.
            ParkState::Woken => {
                *state = ParkState::Spawned;
                Some(task)
            }
            _ => {
                *state = ParkState::Waiting(task);
                None
            }
        }
    };
    if let Some(task) = woken {
        handle.spawn(task);
    }
    ENCORE_PENDING
}

// ---------------------------------------------------------------------------
// Exported memory-management functions.
// ---------------------------------------------------------------------------

/// Free a string previously returned by the library (including `out_err`
/// error strings). Passing NULL is a no-op.
///
/// # Safety
/// `s` must be a pointer returned by this library and not already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_string_free(s: *mut c_char) {
    if !s.is_null() {
        drop(CString::from_raw(s));
    }
}

/// Free a buffer previously returned by the library. Passing a zeroed buffer
/// (`{NULL, 0, 0}`) is a no-op.
///
/// # Safety
/// `buf` must have been produced by this library and not already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_buf_free(buf: EncoreBuf) {
    if !buf.data.is_null() {
        drop(Vec::from_raw_parts(buf.data, buf.len, buf.cap));
    }
}

#[cfg(test)]
mod completion_tests {
    use super::*;
    use std::sync::mpsc;

    /// The statuses a test's calls completed with, sent where user_data
    /// points.
    unsafe extern "C" fn record(user_data: *mut std::ffi::c_void, status: c_int) {
        let tx = &*(user_data as *const mpsc::Sender<c_int>);
        tx.send(status).unwrap();
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn a_zeroed_completion_blocks_for_the_result() {
        let rt = runtime();
        let mut out = 0u64;
        let out_ptr: *mut u64 = &mut out;
        let done = EncoreCompletion {
            complete: None,
            user_data: std::ptr::null_mut(),
        };
        let status = unsafe {
            complete(
                rt.handle(),
                done,
                std::ptr::null_mut(),
                async { 7u64 },
                move |v| {
                    *out_ptr = v;
                    ENCORE_OK
                },
            )
        };
        assert_eq!(status, ENCORE_OK);
        assert_eq!(out, 7);
    }

    /// A call that need not wait finishes as it is made: its status is
    /// returned, and it does not complete through the callback.
    #[test]
    fn a_call_that_need_not_wait_returns_its_status_at_once() {
        let rt = runtime();
        let (tx, rx) = mpsc::channel::<c_int>();
        let mut out = 0u64;
        let out_ptr: *mut u64 = &mut out;
        let done = EncoreCompletion {
            complete: Some(record),
            user_data: &tx as *const _ as *mut std::ffi::c_void,
        };
        let status = unsafe {
            complete(
                rt.handle(),
                done,
                std::ptr::null_mut(),
                async { 7u64 },
                move |v| {
                    *out_ptr = v;
                    3
                },
            )
        };
        assert_eq!(status, 3);
        assert_eq!(out, 7);
        assert!(rx.try_recv().is_err(), "completed through the callback");
    }

    #[test]
    fn an_async_call_writes_its_outputs_then_completes_once() {
        let rt = runtime();
        let (tx, rx) = mpsc::channel::<c_int>();
        let out = Box::into_raw(Box::new(0u64));
        let out_ptr = AssertSend(out);
        let done = EncoreCompletion {
            complete: Some(record),
            user_data: &tx as *const _ as *mut std::ffi::c_void,
        };
        let status = unsafe {
            complete(
                rt.handle(),
                done,
                std::ptr::null_mut(),
                async {
                    tokio::task::yield_now().await;
                    7u64
                },
                move |v| {
                    let out = out_ptr;
                    *out.0 = v;
                    3
                },
            )
        };
        assert_eq!(status, ENCORE_PENDING);
        assert_eq!(rx.recv().unwrap(), 3);
        // The thread that completed the call is done with `tx` once joined.
        drop(rt);
        assert_eq!(unsafe { *out }, 7);
        assert!(rx.try_recv().is_err(), "completed more than once");
        drop(unsafe { Box::from_raw(out) });
    }

    /// A call that waits is no task of the runtime's until what it waits for
    /// wakes it, and then completes as any other.
    #[test]
    fn a_waiting_call_runs_once_it_is_woken() {
        let rt = runtime();
        let (tx, rx) = mpsc::channel::<c_int>();
        let (send, recv) = tokio::sync::oneshot::channel::<u64>();
        let out = Box::into_raw(Box::new(0u64));
        let out_ptr = AssertSend(out);
        let done = EncoreCompletion {
            complete: Some(record),
            user_data: &tx as *const _ as *mut std::ffi::c_void,
        };
        let status = unsafe {
            complete(
                rt.handle(),
                done,
                std::ptr::null_mut(),
                async move { recv.await.unwrap() },
                move |v| {
                    let out = out_ptr;
                    *out.0 = v;
                    ENCORE_OK
                },
            )
        };
        assert_eq!(status, ENCORE_PENDING);
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "completed before it was woken"
        );
        send.send(9).unwrap();
        assert_eq!(rx.recv().unwrap(), ENCORE_OK);
        drop(rt);
        assert_eq!(unsafe { *out }, 9);
        assert!(rx.try_recv().is_err(), "completed more than once");
        drop(unsafe { Box::from_raw(out) });
    }

    /// A call still waiting when the runtime shuts down completes with an
    /// error: the runtime wakes what waits on its timers, its sockets and
    /// its tasks.
    #[test]
    fn a_waiting_call_completes_with_an_error_when_the_runtime_shuts_down() {
        let rt = runtime();
        let (tx, rx) = mpsc::channel::<c_int>();
        let err = Box::into_raw(Box::new(std::ptr::null_mut::<c_char>()));
        let done = EncoreCompletion {
            complete: Some(record),
            user_data: &tx as *const _ as *mut std::ffi::c_void,
        };
        let status = unsafe {
            complete(
                rt.handle(),
                done,
                err,
                async { tokio::time::sleep(std::time::Duration::from_secs(3600)).await },
                |()| ENCORE_OK,
            )
        };
        assert_eq!(status, ENCORE_PENDING);
        drop(rt);
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            ENCORE_ERR
        );
        let msg = unsafe { CString::from_raw(*err) };
        assert!(
            msg.to_str().unwrap().contains("without a result"),
            "{msg:?}"
        );
        drop(unsafe { Box::from_raw(err) });
    }

    #[test]
    fn an_async_call_that_panics_completes_with_an_error() {
        let rt = runtime();
        let (tx, rx) = mpsc::channel::<c_int>();
        let err = Box::into_raw(Box::new(std::ptr::null_mut::<c_char>()));
        let done = EncoreCompletion {
            complete: Some(record),
            user_data: &tx as *const _ as *mut std::ffi::c_void,
        };
        let status = unsafe {
            complete(
                rt.handle(),
                done,
                err,
                async {
                    tokio::task::yield_now().await;
                    panic!("boom")
                },
                |()| ENCORE_OK,
            )
        };
        assert_eq!(status, ENCORE_PENDING);
        assert_eq!(rx.recv().unwrap(), ENCORE_ERR);
        drop(rt);
        let msg = unsafe { CString::from_raw(*err) };
        assert!(
            msg.to_str().unwrap().contains("without a result"),
            "{msg:?}"
        );
        drop(unsafe { Box::from_raw(err) });
    }
}
