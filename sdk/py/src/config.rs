//! The `Config` Python class: one app config's value as the core holds it, and
//! waiting for the next one. The typed API, which builds the declared type
//! from the value, is the pure-Python `encore.config`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use pyo3::prelude::*;
use pyo3::types::PyString;

#[pyclass(frozen)]
pub struct Config {
    inner: Arc<encore_sdk_core::config::Config>,
    // Config.value checks the revision on every read. Share the immutable
    // JSON string across those checks, just as Python shares the typed value.
    cached: Mutex<Option<(u64, Py<PyString>)>>,
}

impl Config {
    pub fn new(inner: Arc<encore_sdk_core::config::Config>) -> Self {
        Self {
            inner,
            cached: Mutex::new(None),
        }
    }
}

#[pymethods]
impl Config {
    /// The value now: its revision, which counts up from 0 as the value
    /// changes, and the value as JSON text, with a placeholder where each
    /// secret field goes.
    #[pyo3(signature = () -> "tuple[int, str]")]
    fn current(&self, py: Python<'_>) -> (u64, Py<PyString>) {
        let revision = self.inner.current();
        {
            let cached = self.cached.lock().unwrap();
            if let Some((number, text)) = cached.as_ref()
                && *number == revision.number
            {
                return (*number, text.clone_ref(py));
            }
        }

        // Allocate outside the lock. Another reader may have installed a
        // newer revision in the meantime.
        let text = PyString::new(py, &revision.value.to_string()).unbind();
        let mut cached = self.cached.lock().unwrap();
        if cached
            .as_ref()
            .is_none_or(|(number, _)| *number < revision.number)
        {
            *cached = Some((revision.number, text.clone_ref(py)));
        }
        (revision.number, text)
    }

    /// Waits up to `timeout` seconds for a revision after `after`, and returns
    /// it as `current` does: the latest, when several came; `None` when none
    /// came. The GIL is released while it waits.
    #[pyo3(signature = (after, timeout) -> "typing.Optional[tuple[int, str]]")]
    fn wait(&self, py: Python<'_>, after: u64, timeout: f64) -> Option<(u64, String)> {
        let mut changes = self.inner.subscribe();
        let timeout = Duration::from_secs_f64(timeout.max(0.0));
        let revision = py.detach(move || {
            pyo3_async_runtimes::tokio::get_runtime().block_on(async move {
                match tokio::time::timeout(timeout, changes.wait_for(|r| r.number > after)).await {
                    Ok(Ok(revision)) => Some(revision.clone()),
                    _ => None,
                }
            })
        })?;
        Some((revision.number, revision.value.to_string()))
    }
}
