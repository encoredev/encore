//! The `Secret` Python class, the PyO3 analogue of sdk/ts's `secret.rs`. Secret
//! resolution is synchronous (the value is cached by the core), so this needs no
//! async bridge.

use std::sync::Arc;

use pyo3::prelude::*;

use crate::error::to_pyerr;

#[pyclass]
pub struct Secret {
    secret: Arc<encore_sdk_core::secrets::Secret>,
}

impl Secret {
    pub fn new(secret: Arc<encore_sdk_core::secrets::Secret>) -> Self {
        Self { secret }
    }
}

#[pymethods]
impl Secret {
    /// The secret's value as a UTF-8 string.
    #[pyo3(signature = () -> "str")]
    fn get(&self) -> PyResult<String> {
        let bytes = self.secret.get().map_err(to_pyerr)?;
        String::from_utf8(bytes.to_vec()).map_err(to_pyerr)
    }

    /// The secret's raw value as bytes.
    #[pyo3(signature = () -> "bytes")]
    fn get_bytes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyBytes>> {
        let bytes = self.secret.get().map_err(to_pyerr)?;
        Ok(pyo3::types::PyBytes::new(py, bytes))
    }
}
