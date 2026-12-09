//! Rust futures as Python awaitables, as `pyo3_async_runtimes` makes them,
//! completed in a way that tolerates the event loop they belong to having
//! closed.
//!
//! An awaitable belongs to the loop it was created on. Some outlive it: a
//! subscription's consumer resolves when Encore shuts down, which, for an
//! app running its own loop (`asyncio.run`, uvicorn, a test client's
//! portal), is after that loop has closed. `pyo3_async_runtimes` then
//! raises `RuntimeError: Event loop is closed` completing it, and prints
//! it. Nothing can await an awaitable of a closed loop, so here it is left
//! as it is.
//!
//! The runtime's threads enter Python only through [`attach`], which lets
//! none in once the interpreter exits ([`exiting`]): one that attached as
//! the interpreter finalized could crash it.

use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::channel::oneshot;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyo3::{IntoPyObjectExt, intern};
use pyo3_async_runtimes::TaskLocals;

/// Set once the interpreter exits: no runtime thread attaches after.
static EXITING: AtomicBool = AtomicBool::new(false);

/// The runtime's threads attached, or about to.
static ATTACHED: AtomicUsize = AtomicUsize::new(0);

/// Runs `f` attached to the interpreter, as [`Python::attach`] does, unless
/// the interpreter is exiting: then `None`, without attaching. For the
/// runtime's own threads, which may outlive the interpreter.
pub(crate) fn attach<F, R>(f: F) -> Option<R>
where
    F: for<'py> FnOnce(Python<'py>) -> R,
{
    // Counted before the check: `exiting` sets the flag before it counts.
    ATTACHED.fetch_add(1, Ordering::SeqCst);
    let _attached = Attached;
    if EXITING.load(Ordering::SeqCst) {
        return None;
    }
    Python::try_attach(f)
}

/// [`attach`], failing with an error once the interpreter is exiting.
pub(crate) fn attach_or_err<F, R>(f: F) -> PyResult<R>
where
    F: for<'py> FnOnce(Python<'py>) -> PyResult<R>,
{
    attach(f).unwrap_or_else(|| Err(PyRuntimeError::new_err("the interpreter is exiting")))
}

struct Attached;

impl Drop for Attached {
    fn drop(&mut self) {
        ATTACHED.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Says the interpreter is exiting: from now on the runtime's threads don't
/// enter Python. Waits up to `timeout` seconds for those in it to leave.
/// The last thing the SDK does at exit.
#[pyfunction]
#[pyo3(signature = (timeout) -> "None")]
pub fn exiting(py: Python<'_>, timeout: f64) {
    EXITING.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::try_from_secs_f64(timeout).unwrap_or_default();
    // Detached: those waiting for the GIL take it, and leave.
    py.detach(|| {
        while ATTACHED.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    });
}

/// Runs `fut` on the SDK's tokio runtime and returns an `asyncio.Future` of
/// the running loop that resolves with its output, as
/// `pyo3_async_runtimes::tokio::future_into_py` does: cancelling the
/// awaitable drops `fut`, and `fut` runs with the loop's task locals. If
/// the loop has closed when `fut` completes, the awaitable is left pending.
pub(crate) fn future_into_py<F, T>(py: Python<'_>, fut: F) -> PyResult<Bound<'_, PyAny>>
where
    F: Future<Output = PyResult<T>> + Send + 'static,
    T: for<'py> IntoPyObject<'py> + Send + 'static,
{
    let locals = pyo3_async_runtimes::tokio::get_current_locals(py)?;
    let event_loop = locals.event_loop(py);
    let future = event_loop.call_method0(intern!(py, "create_future"))?;
    let (cancel_tx, cancel_rx) = oneshot::channel();
    future.call_method1(
        intern!(py, "add_done_callback"),
        (CancelOnDone {
            cancel: Mutex::new(Some(cancel_tx)),
        },),
    )?;
    let target = Target {
        event_loop: event_loop.unbind(),
        future: future.clone().unbind(),
    };
    pyo3_async_runtimes::tokio::get_runtime().spawn(async move {
        let result = tokio::select! {
            // Cancelled, or done some other way: nothing waits for the result.
            _ = cancel_rx => return,
            result = pyo3_async_runtimes::tokio::scope(locals, fut) => result,
        };
        // Not on a runtime thread: it waits for the GIL.
        tokio::task::spawn_blocking(move || target.complete(result));
    });
    Ok(future)
}

/// The awaitable to complete, and the loop it belongs to.
struct Target {
    event_loop: Py<PyAny>,
    future: Py<PyAny>,
}

impl Target {
    /// Hands `result` to the loop to set on the awaitable, unless the loop
    /// has closed.
    fn complete<T>(self, result: PyResult<T>)
    where
        T: for<'py> IntoPyObject<'py>,
    {
        // Unattached at exit, `self` and `result` are dropped into PyO3's
        // pool of references, which nothing empties after.
        attach(move |py| {
            let event_loop = self.event_loop.bind(py);
            if is_closed(event_loop) {
                if let Err(err) = result {
                    log_dropped(py, err.into_value(py).into_any());
                }
                return;
            }
            let future = self.future.bind(py);
            let (method, value, failed) = match result.and_then(|value| value.into_py_any(py)) {
                Ok(value) => (intern!(py, "set_result"), value, false),
                Err(err) => (
                    intern!(py, "set_exception"),
                    err.into_value(py).into_any(),
                    true,
                ),
            };
            let error = failed.then(|| value.clone_ref(py));
            let scheduled = future.getattr(method).and_then(|set| {
                event_loop.call_method1(
                    intern!(py, "call_soon_threadsafe"),
                    (SetUnlessDone, future, set, value),
                )
            });
            // The loop may close between the check and the call.
            if let Err(err) = scheduled {
                if !is_closed(event_loop) {
                    err.write_unraisable(py, Some(future));
                } else if let Some(error) = error {
                    log_dropped(py, error);
                }
            }
        });
    }
}

/// Logs the exception an awaitable failed with, as nothing can see it on
/// the awaitable: its loop has closed. A line through the runtime's log,
/// which Python's `logging` prints while the interpreter runs.
fn log_dropped(py: Python<'_>, exception: Py<PyAny>) {
    let err = PyErr::from_value(exception.into_bound(py));
    // The runtime's log filter passes `encore_` targets; this crate's module
    // path is `_encore_runtime`.
    log::error!(
        target: "encore_sdk_py::aio",
        "an operation failed after the event loop awaiting it closed: {err}"
    );
}

/// Whether `event_loop` has closed; a loop that can't say is taken to have.
pub(crate) fn is_closed(event_loop: &Bound<'_, PyAny>) -> bool {
    event_loop
        .call_method0(intern!(event_loop.py(), "is_closed"))
        .and_then(|closed| closed.is_truthy())
        .unwrap_or(true)
}

/// Sets a result on the loop's thread, unless the awaitable was cancelled
/// in the meantime.
#[pyclass(frozen)]
struct SetUnlessDone;

#[pymethods]
impl SetUnlessDone {
    fn __call__(
        &self,
        future: &Bound<'_, PyAny>,
        set: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        if !future
            .call_method0(intern!(future.py(), "done"))?
            .is_truthy()?
        {
            set.call1((value,))?;
        }
        Ok(())
    }
}

/// Drops the Rust future when the awaitable is done before it.
#[pyclass(frozen)]
struct CancelOnDone {
    cancel: Mutex<Option<oneshot::Sender<()>>>,
}

#[pymethods]
impl CancelOnDone {
    fn __call__(&self, _future: &Bound<'_, PyAny>) {
        if let Some(cancel) = take(&self.cancel) {
            let _ = cancel.send(());
        }
    }
}

/// Runs `awaitable` on the loop of `locals`, in its context, and returns a
/// Rust future of its result, as `pyo3_async_runtimes::into_future_with_locals`
/// does, without attaching when the loop drops it unrun.
pub(crate) fn into_future(
    locals: &TaskLocals,
    awaitable: Bound<'_, PyAny>,
) -> PyResult<impl Future<Output = PyResult<Py<PyAny>>> + Send + 'static + use<>> {
    let py = awaitable.py();
    let (tx, rx) = oneshot::channel();
    let kwargs = PyDict::new(py);
    kwargs.set_item(intern!(py, "context"), locals.context(py))?;
    locals.event_loop(py).call_method(
        intern!(py, "call_soon_threadsafe"),
        (RunOnLoop {
            awaitable: Mutex::new(Some(awaitable.unbind())),
            done: Mutex::new(Some(tx)),
        },),
        Some(&kwargs),
    )?;
    Ok(async move {
        rx.await.unwrap_or_else(|_| {
            Err(PyRuntimeError::new_err(
                "event loop closed before the task could run",
            ))
        })
    })
}

/// Runs an awaitable as a task of the loop it is called on, sending its
/// result.
#[pyclass(frozen)]
struct RunOnLoop {
    awaitable: Mutex<Option<Py<PyAny>>>,
    done: Mutex<Option<oneshot::Sender<PyResult<Py<PyAny>>>>>,
}

#[pymethods]
impl RunOnLoop {
    fn __call__(&self, py: Python<'_>) {
        let (Some(awaitable), Some(done)) = (take(&self.awaitable), take(&self.done)) else {
            return;
        };
        let task = py
            .import(intern!(py, "asyncio"))
            .and_then(|asyncio| asyncio.call_method1(intern!(py, "ensure_future"), (awaitable,)));
        let task = match task {
            Ok(task) => task,
            Err(err) => {
                let _ = done.send(Err(err));
                return;
            }
        };
        let send = SendResult {
            done: Mutex::new(Some(done)),
        };
        if let Err(err) = task.call_method1(intern!(py, "add_done_callback"), (send,)) {
            err.write_unraisable(py, Some(&task));
        }
    }
}

/// Sends a task's result once it is done.
#[pyclass(frozen)]
struct SendResult {
    done: Mutex<Option<oneshot::Sender<PyResult<Py<PyAny>>>>>,
}

#[pymethods]
impl SendResult {
    fn __call__(&self, task: &Bound<'_, PyAny>) {
        if let Some(done) = take(&self.done) {
            let result = task
                .call_method0(intern!(task.py(), "result"))
                .map(Bound::unbind);
            let _ = done.send(result);
        }
    }
}

fn take<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().unwrap_or_else(|p| p.into_inner()).take()
}
