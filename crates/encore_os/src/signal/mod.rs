#[cfg(unix)]
#[path = "unix.rs"]
mod imp;

#[cfg(windows)]
#[path = "windows.rs"]
mod imp;

use std::future::Future;

/// Resolves when the user interrupts this process, as Ctrl-C does in a
/// terminal: SIGINT on Unix. On Windows Ctrl-Break too, which is what
/// [`crate::process::interrupt`] sends, the one console event that reaches a
/// single process group; a process that takes only Ctrl-C is ended by it, at
/// once and with `0xc000013a` (`STATUS_CONTROL_C_EXIT`), rather than given
/// the chance to stop as it does on Ctrl-C. Call within a Tokio runtime with
/// signals enabled.
pub async fn interrupt() -> std::io::Result<()> {
    imp::interrupt().await
}

pub async fn shutdown_signal() -> std::io::Result<()> {
    listen_shutdown_signal()?.await;
    Ok(())
}

/// Registers for the shutdown signals at once; the future resolves on the
/// first one received: SIGTERM and SIGINT on Unix; on Windows Ctrl-C,
/// Ctrl-Break, closing the console, and the stop request of
/// [`listen_stop_request`], which it listens for too, unless it has reached
/// this process already. So a host that calls this again once its shutdown
/// has begun, to hear a second signal, is not woken by the request that
/// began it. Call within a Tokio runtime with signals enabled.
pub fn listen_shutdown_signal() -> std::io::Result<impl Future<Output = ()> + Send + 'static> {
    imp::listen_shutdown_signal()
}

/// The variable naming, on Windows, the event a process is asked to stop
/// through by the process that started it: see [`listen_stop_request`].
pub const STOP_EVENT_ENV: &str = "ENCORE_STOP_EVENT";

/// Registers for the stop the process that started this one asks of it on
/// Windows, and resolves once it is asked: it sets the event that
/// [`STOP_EVENT_ENV`] names, as [`crate::process::SupervisedChild::terminate_tree`]
/// does. `None` when there is nothing to listen for: on Unix, where the stop
/// is SIGTERM, when this process was given no stop event, or once the stop
/// has been requested and taken in this process: it is asked for once.
///
/// Windows has no SIGTERM, and Ctrl-Break, sent in its place, reaches a
/// process only through its console, and ends some runtimes whatever
/// handlers they have. Listening tells the process that started this one
/// that it is listened for, and so to ask through the event, and not with
/// Ctrl-Break: call this only to take the request as the signal to shut down.
/// [`listen_shutdown_signal`] does.
pub fn listen_stop_request() -> std::io::Result<Option<impl Future<Output = ()> + Send + 'static>> {
    imp::listen_stop_request()
}

/// [`listen_stop_request`], blocking the calling thread until the stop is
/// asked for, for a host that waits on threads of its own: returns `true`
/// then, and `false` at once when there is nothing to listen for.
pub fn wait_stop_request() -> std::io::Result<bool> {
    imp::wait_stop_request()
}
