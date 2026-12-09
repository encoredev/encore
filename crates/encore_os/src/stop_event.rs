//! The stop a supervisor asks of a process on Windows without its console:
//! a named event the process waits on.
//!
//! Windows has no SIGTERM. Ctrl-Break, which [`crate::process`] sends in its
//! place, reaches a process only through its console, and some runtimes end
//! on it whatever handlers they have (Bun does). So the supervisor creates
//! two events for each child, and names the first in [`ENV`]
//! ([`crate::signal::STOP_EVENT_ENV`]):
//!
//! - the stop event, which it sets to ask the child to stop. It stays set
//!   (manual reset), so every process waiting on it wakes, however many.
//! - the listening event, `<name>-listening`, which a process sets once it
//!   waits on the stop event, telling the supervisor to ask with the event
//!   rather than with Ctrl-Break.
//!
//! A listening process also holds a mark of its own while it lives, the event
//! `<name>-listening-<pid>`, which the system removes with its last handle
//! when the process exits. By it the supervisor tells which processes of the
//! tree took the event, and so when only those that didn't are left, which
//! it then sends Ctrl-Break: never to one that listens, which may end on it.
//!
//! The supervisor asks once, and the stop event stays set, so a process
//! takes it once too: a wait registered once the request has reached this
//! process (`TAKEN`) is not woken by it, as a signal handler registered
//! after a signal is not called for it. Such a wait is a host's watch for a
//! second request (the Rust gateway's), which the first must not satisfy.

use std::future::Future;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::sync::oneshot;
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, RegisterWaitForSingleObject,
    SYNCHRONIZATION_SYNCHRONIZE, SetEvent, UnregisterWaitEx, WT_EXECUTEONLYONCE,
    WaitForSingleObject,
};

use crate::signal::STOP_EVENT_ENV as ENV;

/// The supervisor's end: the events of one child.
pub(crate) struct Requester {
    name: String,
    stop: OwnedHandle,
    listening: OwnedHandle,
}

impl Requester {
    /// Creates a child's events, under a name no other process has.
    pub(crate) fn create() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        // In the session's namespace, as the child runs in this session. The
        // Go SDK reads the ID first in it to tell whether this process
        // started it, and so whether it leads a process group of its own.
        let name = format!(
            "Local\\encore-stop-{}-{}-{nanos:08x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        );
        let stop = create_event(&name)?;
        let listening = create_event(&listening_name(&name))?;
        Ok(Self {
            name,
            stop,
            listening,
        })
    }

    /// The name to give the child in [`ENV`].
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Whether a process waits on the stop event.
    pub(crate) fn listened(&self) -> bool {
        // SAFETY: the handle is live; a zero timeout only polls.
        unsafe { WaitForSingleObject(self.listening.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    /// Whether the process `pid` waits on the stop event: it holds its mark
    /// until it exits.
    pub(crate) fn listened_by(&self, pid: u32) -> bool {
        open_event(&mark_name(&self.name, pid), SYNCHRONIZATION_SYNCHRONIZE).is_ok()
    }

    /// Asks the processes waiting on the stop event to stop.
    pub(crate) fn request(&self) -> io::Result<()> {
        // SAFETY: the handle is live.
        if unsafe { SetEvent(self.stop.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Whether the stop request has reached this process: set before any wait
/// on it is woken.
static TAKEN: AtomicBool = AtomicBool::new(false);

/// The listening end, in the process asked to stop.
pub(crate) struct Listener {
    name: String,
    stop: OwnedHandle,
}

impl Listener {
    /// Opens the stop event [`ENV`] names, or returns `None` if this process
    /// has none, or has taken its request already: the supervisor asks once.
    /// Opening it tells the supervisor nothing: registering a wait on it does,
    /// once the wait is in place.
    pub(crate) fn from_env() -> io::Result<Option<Self>> {
        if TAKEN.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let Some(name) = std::env::var_os(ENV) else {
            return Ok(None);
        };
        let name = name.to_string_lossy().into_owned();
        if name.is_empty() {
            return Ok(None);
        }
        Self::open(name).map(Some)
    }

    fn open(name: String) -> io::Result<Self> {
        let stop = open_event(&name, SYNCHRONIZATION_SYNCHRONIZE)?;
        Ok(Self { name, stop })
    }

    /// Blocks the calling thread until the stop is requested.
    pub(crate) fn wait(self) -> io::Result<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let _registration = self.register(move || {
            let _ = tx.send(());
        })?;
        // The sender is dropped unsent only when the wait is: not before this
        // returns.
        rx.recv().map_err(io::Error::other)
    }

    /// Resolves once the stop is requested. Waits in the system's thread pool,
    /// with no thread of its own; dropping the future ends the wait.
    pub(crate) fn requested(self) -> io::Result<impl Future<Output = ()> + Send + 'static> {
        let (tx, rx) = oneshot::channel::<()>();
        let registration = self.register(move || {
            let _ = tx.send(());
        })?;
        Ok(async move {
            let _registration = registration;
            // The sender is dropped unsent only when the wait is: never here.
            let _ = rx.await;
        })
    }

    /// Registers `on_requested` to run, in the system's thread pool, once the
    /// stop is requested, and then tells the supervisor this process waits.
    /// In that order: a supervisor told so asks with the event alone, so a
    /// process that fails to wait must not have told it, and is sent
    /// Ctrl-Break.
    fn register(self, on_requested: impl FnOnce() + Send + 'static) -> io::Result<Registration> {
        let context: Box<Context> = Box::new(Mutex::new(Some(Box::new(on_requested))));
        let context = Box::into_raw(context);
        let mut wait: HANDLE = std::ptr::null_mut();
        // SAFETY: `context` stays valid until the wait is unregistered, which
        // `Registration` does, waiting for a callback in progress, before it
        // frees it; the event handle outlives the wait the same way.
        if unsafe {
            RegisterWaitForSingleObject(
                &mut wait,
                self.stop.as_raw_handle(),
                Some(on_requested_callback),
                context.cast(),
                INFINITE,
                WT_EXECUTEONLYONCE,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            // SAFETY: not registered, so this is the only owner.
            drop(unsafe { Box::from_raw(context) });
            return Err(error);
        }
        let registration = Registration {
            wait,
            context,
            _stop: self.stop,
        };
        // Should this fail, dropping the registration ends the wait.
        announce(&self.name)?;
        Ok(registration)
    }
}

/// Tells the supervisor that this process waits on the stop event `name`.
fn announce(name: &str) -> io::Result<()> {
    mark(name)?;
    let listening = open_event(&listening_name(name), EVENT_MODIFY_STATE)?;
    // SAFETY: the handle is live and opened to modify the event's state.
    if unsafe { SetEvent(listening.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Has this process hold its mark for the stop event `name` until it exits.
fn mark(name: &str) -> io::Result<()> {
    static MARKS: Mutex<Vec<(String, OwnedHandle)>> = Mutex::new(Vec::new());
    let mut marks = MARKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if marks.iter().any(|(marked, _)| marked == name) {
        return Ok(());
    }
    let (handle, _) = create_or_open_event(&mark_name(name, std::process::id()))?;
    marks.push((name.to_owned(), handle));
    Ok(())
}

type Context = Mutex<Option<Box<dyn FnOnce() + Send>>>;

unsafe extern "system" fn on_requested_callback(context: *mut std::ffi::c_void, _timed_out: bool) {
    // SAFETY: the context outlives the registered wait; see `register`.
    let context = unsafe { &*context.cast::<Context>() };
    // Before any wait is woken, so that what a woken one starts (a watch for
    // a second request) finds the first taken.
    TAKEN.store(true, Ordering::SeqCst);
    if let Some(on_requested) = context.lock().ok().and_then(|mut f| f.take()) {
        on_requested();
    }
}

/// A registered wait and what it uses, released in that order when dropped.
struct Registration {
    wait: HANDLE,
    context: *mut Context,
    _stop: OwnedHandle,
}

// SAFETY: the wait handle and the context may be used from any thread; the
// context is only freed once the wait is unregistered.
unsafe impl Send for Registration {}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: unregisters the wait registered in `register`, blocking
        // until a callback in progress returns, before freeing its context.
        unsafe {
            UnregisterWaitEx(self.wait, INVALID_HANDLE_VALUE);
            drop(Box::from_raw(self.context));
        }
    }
}

fn listening_name(name: &str) -> String {
    format!("{name}-listening")
}

fn mark_name(name: &str, pid: u32) -> String {
    format!("{name}-listening-{pid}")
}

fn wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Creates an unset, manual-reset event named `name`, which no process may
/// have created before.
fn create_event(name: &str) -> io::Result<OwnedHandle> {
    let (handle, existed) = create_or_open_event(name)?;
    if existed {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a stop event of that name exists already",
        ));
    }
    Ok(handle)
}

/// Creates an unset, manual-reset event named `name`, or opens it if it
/// exists, saying which.
fn create_or_open_event(name: &str) -> io::Result<(OwnedHandle, bool)> {
    let name = wide(name);
    // SAFETY: `name` is a NUL-terminated wide string; null attributes give a
    // non-inheritable handle with the default security, this user's.
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: reads this thread's last error, which CreateEventW set.
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    // SAFETY: the handle was just created or opened and is owned here.
    Ok((unsafe { OwnedHandle::from_raw_handle(handle) }, existed))
}

fn open_event(name: &str, access: u32) -> io::Result<OwnedHandle> {
    let name = wide(name);
    // SAFETY: `name` is a NUL-terminated wide string.
    let handle = unsafe { OpenEventW(access, 0, name.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just opened and is owned here.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process tells the supervisor it listens only once its wait is in
    /// place: opening the event tells it nothing, registering the wait does.
    #[test]
    fn a_listener_is_announced_once_its_wait_is_registered() {
        let requester = Requester::create().unwrap();
        let listener = Listener::open(requester.name().to_owned()).unwrap();
        assert!(!requester.listened());
        assert!(!requester.listened_by(std::process::id()));
        let requested = listener.requested().unwrap();
        assert!(requester.listened());
        assert!(requester.listened_by(std::process::id()));
        drop(requested);
    }
}
