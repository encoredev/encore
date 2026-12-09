//! Mapping `encore_sdk_core` errors to Python exceptions: an `EncoreError`
//! (subclass of `RuntimeError`), and for what a database reports,
//! `encore.storage.postgres.DatabaseError` or
//! `encore.storage.clickhouse.DatabaseError`, subclasses of it.

use std::fmt::Display;

use encore_sdk_core::clickhouse;
use encore_sdk_core::postgres::{self, DatabaseError};
use pyo3::create_exception;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyType};

use crate::aio::attach;

create_exception!(_encore_runtime, EncoreError, PyRuntimeError);

/// Convert any displayable error into an [`EncoreError`] Python exception.
pub fn to_pyerr<E: Display>(e: E) -> PyErr {
    EncoreError::new_err(e.to_string())
}

/// `encore.storage.postgres.DatabaseError`, the error a database reported.
fn database_error_type(py: Python<'_>) -> PyResult<&Bound<'_, PyType>> {
    static DATABASE_ERROR: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    DATABASE_ERROR.import(py, "encore.storage.postgres", "DatabaseError")
}

/// Convert a database call's error into a Python exception: an
/// `encore.storage.postgres.DatabaseError` for one the server reported or a
/// failure to reach it, and an [`EncoreError`] for the caller's mistakes,
/// such as a parameter of the wrong type.
///
/// The core's `tokio_postgres::Error`s, from `Pool::acquire` and
/// `Cursor::next`, convert into a [`postgres::Error`] with `.into()`.
pub fn pg_to_pyerr(e: postgres::Error) -> PyErr {
    match e.database_error() {
        Some(db) => database_pyerr(&db),
        None => to_pyerr(e),
    }
}

/// `db` as an `encore.storage.postgres.DatabaseError`; an [`EncoreError`]
/// with its message should that class not be importable or the interpreter
/// be exiting.
fn database_pyerr(db: &DatabaseError) -> PyErr {
    let made = attach(|py| -> PyResult<PyErr> {
        let kwargs = PyDict::new(py);
        kwargs.set_item("code", db.code.as_str())?;
        kwargs.set_item("sql_state", &db.sql_state)?;
        kwargs.set_item("severity", &db.severity)?;
        kwargs.set_item("message", &db.message)?;
        kwargs.set_item("detail", &db.details.detail)?;
        kwargs.set_item("hint", &db.details.hint)?;
        kwargs.set_item("schema_name", &db.details.schema_name)?;
        kwargs.set_item("table_name", &db.details.table_name)?;
        kwargs.set_item("column_name", &db.details.column_name)?;
        kwargs.set_item("data_type_name", &db.details.data_type_name)?;
        kwargs.set_item("constraint_name", &db.details.constraint_name)?;
        let err = database_error_type(py)?.call((db.to_string(),), Some(&kwargs))?;
        Ok(PyErr::from_value(err))
    });
    match made {
        Some(Ok(err)) => err,
        _ => to_pyerr(db),
    }
}

/// `encore.storage.clickhouse.DatabaseError`, every error of a ClickHouse
/// call.
fn clickhouse_error_type(py: Python<'_>) -> PyResult<&Bound<'_, PyType>> {
    static DATABASE_ERROR: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    DATABASE_ERROR.import(py, "encore.storage.clickhouse", "DatabaseError")
}

/// A ClickHouse call's error as an `encore.storage.clickhouse.DatabaseError`,
/// whose `kind` says which; an [`EncoreError`] with its message should that
/// class not be importable or the interpreter be exiting.
pub fn ch_to_pyerr(e: clickhouse::Error) -> PyErr {
    let (kind, code, name) = match &e {
        clickhouse::Error::Server { code, name, .. } => (
            "server",
            Some(*code).filter(|c| *c != 0),
            Some(name.as_str()).filter(|n| !n.is_empty()),
        ),
        clickhouse::Error::Unavailable(_) => ("unavailable", None, None),
        clickhouse::Error::Canceled => ("canceled", None, None),
        clickhouse::Error::Decode(_) => ("decode", None, None),
        clickhouse::Error::InvalidArgument(_) => ("invalid_argument", None, None),
        clickhouse::Error::NoRows => ("no_rows", None, None),
        clickhouse::Error::TooManyRows => ("too_many_rows", None, None),
    };
    let made = attach(|py| -> PyResult<PyErr> {
        let kwargs = PyDict::new(py);
        kwargs.set_item("kind", kind)?;
        kwargs.set_item("code", code)?;
        kwargs.set_item("name", name)?;
        let err = clickhouse_error_type(py)?.call((e.to_string(),), Some(&kwargs))?;
        Ok(PyErr::from_value(err))
    });
    match made {
        Some(Ok(err)) => err,
        _ => to_pyerr(e),
    }
}

/// A ClickHouse argument the call can't use, such as a parameter of a type
/// that can't be sent.
pub fn ch_invalid(message: impl Into<String>) -> PyErr {
    ch_to_pyerr(clickhouse::Error::InvalidArgument(message.into()))
}

/// A ClickHouse value Python can't hold.
pub fn ch_decode(message: impl Into<String>) -> PyErr {
    ch_to_pyerr(clickhouse::Error::Decode(message.into()))
}
