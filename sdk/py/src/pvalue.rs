//! Conversion between Python objects and `encore_sdk_core` values (`PValue` /
//! `postgres::RowValue`), the PyO3 analogue of sdk/ts's `pvalue.rs`.
//!
//! Rows map Postgres types to the Python types asyncpg and psycopg use:
//! `numeric` to `decimal.Decimal` with the column's scale (`Decimal('7.00')`,
//! and `Decimal('NaN')`/`Decimal('Infinity')`), `timestamptz` to an aware
//! `datetime.datetime` in UTC, `timestamp` to a naive one, `date` and `time`
//! to `datetime.date` and `datetime.time`, `bytea` to `bytes`, arrays to lists
//! of their elements' types, and `interval` to `datetime.timedelta`, a month
//! counted as 30 days. `uuid`, `inet` and `cidr` are strings, and JSON is
//! decoded to `dict`/`list`/`str`/`int`/`float`/`bool`/`None`. A type the
//! core doesn't decode (`money`, `timetz`, ranges, `bit`, `xml`, an
//! extension's) is a `str` in the server's text form, and an array of one a
//! list of such strings.
//!
//! Query parameters accept the same types: `None`, `bool`, `int`, `float`,
//! `str`, `bytes`/`bytearray`, `decimal.Decimal`, `datetime.datetime` (a
//! naive one is a `timestamp`, taken as UTC in a `timestamptz` column),
//! `datetime.date`, `datetime.time` without a `tzinfo`, `datetime.timedelta`
//! and `encore.storage.postgres.Interval` (an `interval`), `list`/`tuple` (an
//! array, or JSON) and `dict` (JSON). A `str` bound to a type the core doesn't
//! encode, or to an `interval`, goes as text for the server to parse.

use std::collections::BTreeMap;

use chrono::{FixedOffset, NaiveDateTime, TimeZone};
use encore_sdk_core::api::{DateTime, Decimal, PValue, PValues};
use encore_sdk_core::postgres::RowValue;
use pyo3::IntoPyObjectExt;
use pyo3::exceptions::PyOverflowError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyDate, PyDateTime, PyDelta, PyDict, PyList, PyTime, PyTuple,
    PyType, PyTzInfoAccess,
};

use crate::error::to_pyerr;

/// Python's `decimal.Decimal` class.
fn decimal_type(py: Python<'_>) -> PyResult<&Bound<'_, PyType>> {
    static DECIMAL: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    DECIMAL.import(py, "decimal", "Decimal")
}

/// `encore.storage.postgres.Interval`, an exact interval.
fn interval_type(py: Python<'_>) -> PyResult<&Bound<'_, PyType>> {
    static INTERVAL: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    INTERVAL.import(py, "encore.storage.postgres", "Interval")
}

/// A `datetime.timedelta` as an `interval`: its days, and its seconds and
/// microseconds as microseconds, as asyncpg binds one.
fn timedelta_to_interval(delta: &Bound<'_, PyDelta>) -> PyResult<RowValue> {
    let days: i32 = delta.getattr("days")?.extract()?;
    let seconds: i64 = delta.getattr("seconds")?.extract()?;
    let micros: i64 = delta.getattr("microseconds")?.extract()?;
    Ok(RowValue::Interval {
        months: 0,
        days,
        micros: seconds * 1_000_000 + micros,
    })
}

/// An `encore.storage.postgres.Interval` as an `interval`.
fn exact_interval(obj: &Bound<'_, PyAny>) -> PyResult<RowValue> {
    fn field<'py, T: for<'a> FromPyObject<'a, 'py>>(
        obj: &Bound<'py, PyAny>,
        name: &str,
        range: &str,
    ) -> PyResult<T> {
        obj.getattr(name)?.extract().map_err(|_| {
            PyOverflowError::new_err(format!("Interval.{name} must be an int within {range}"))
        })
    }
    Ok(RowValue::Interval {
        months: field(obj, "months", "a 32-bit integer")?,
        days: field(obj, "days", "a 32-bit integer")?,
        micros: field(obj, "microseconds", "a 64-bit integer")?,
    })
}

/// An `interval` as a `datetime.timedelta`, a month counted as 30 days, as
/// asyncpg and psycopg read one.
fn interval_to_timedelta(
    py: Python<'_>,
    months: i32,
    days: i32,
    micros: i64,
) -> PyResult<Bound<'_, PyAny>> {
    // A timedelta's days are at most 999999999 in magnitude.
    const MAX_DAYS: i64 = 999_999_999;
    let total = i64::from(months) * 30 + i64::from(days) + micros.div_euclid(86_400_000_000);
    if !(-MAX_DAYS..=MAX_DAYS).contains(&total) {
        return Err(PyOverflowError::new_err(format!(
            "interval ({months} months, {days} days, {micros} microseconds) exceeds \
             datetime.timedelta range; cast it to text in the query to read it"
        )));
    }
    let delta = chrono::Duration::days(total)
        + chrono::Duration::microseconds(micros.rem_euclid(86_400_000_000));
    delta.into_bound_py_any(py)
}

/// Convert a Python object into a SQL query parameter. `bytes`/`bytearray`
/// map to the raw-bytes column type and dates and times without a zone to
/// their Postgres types; lists and tuples holding any of those become arrays
/// of them. Everything else goes through [`py_to_pvalue`].
pub fn py_to_rowvalue(obj: &Bound<'_, PyAny>) -> PyResult<RowValue> {
    if let Ok(b) = obj.cast::<PyBytes>() {
        return Ok(RowValue::Bytes(b.as_bytes().to_vec()));
    }
    if let Ok(b) = obj.cast::<PyByteArray>() {
        return Ok(RowValue::Bytes(b.to_vec()));
    }
    // `datetime` is a subclass of `date`, so it must be checked first.
    if let Ok(dt) = obj.cast::<PyDateTime>() {
        if dt.get_tzinfo().is_none() {
            return Ok(RowValue::Timestamp(dt.extract()?));
        }
        return Ok(RowValue::PVal(PValue::DateTime(aware_datetime(dt)?)));
    }
    if let Ok(date) = obj.cast::<PyDate>() {
        return Ok(RowValue::Date(date.extract()?));
    }
    if let Ok(time) = obj.cast::<PyTime>() {
        if time.get_tzinfo().is_some() {
            return Err(to_pyerr(
                "datetime.time with tzinfo is not supported: PostgreSQL 'time' has no timezone",
            ));
        }
        return Ok(RowValue::Time(time.extract()?));
    }
    if let Ok(delta) = obj.cast::<PyDelta>() {
        return timedelta_to_interval(delta);
    }
    let items = if let Ok(list) = obj.cast::<PyList>() {
        Some(list.iter().collect::<Vec<_>>())
    } else if let Ok(tuple) = obj.cast::<PyTuple>() {
        Some(tuple.iter().collect())
    } else {
        None
    };
    if let Some(items) = items {
        let vals: Vec<RowValue> = items.iter().map(py_to_rowvalue).collect::<PyResult<_>>()?;
        // A list of JSON-shaped values stays a `PValue`, which can also be bound
        // to a JSON column.
        if vals.iter().all(|v| matches!(v, RowValue::PVal(_))) {
            let vals = vals.into_iter().filter_map(|v| match v {
                RowValue::PVal(v) => Some(v),
                _ => None,
            });
            return Ok(RowValue::PVal(PValue::Array(vals.collect())));
        }
        return Ok(RowValue::Array(vals));
    }
    if obj.is_instance(interval_type(obj.py())?)? {
        return exact_interval(obj);
    }
    Ok(RowValue::PVal(py_to_pvalue(obj)?))
}

/// An aware `datetime` as a [`DateTime`] with its UTC offset. `utcoffset()`
/// works for any `tzinfo`, `zoneinfo.ZoneInfo` included, where extracting a
/// chrono `DateTime` needs a fixed-offset `datetime.timezone`.
fn aware_datetime(dt: &Bound<'_, PyDateTime>) -> PyResult<DateTime> {
    let py = dt.py();
    let offset: chrono::Duration = dt.call_method0("utcoffset")?.extract()?;
    if offset.subsec_nanos() != 0 {
        return Err(to_pyerr(
            "UTC offsets with fractional seconds are not supported",
        ));
    }
    let offset = i32::try_from(offset.num_seconds())
        .ok()
        .and_then(FixedOffset::east_opt)
        .ok_or_else(|| to_pyerr("UTC offset out of range"))?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("tzinfo", py.None())?;
    let local: NaiveDateTime = dt.call_method("replace", (), Some(&kwargs))?.extract()?;
    offset
        .from_local_datetime(&local)
        .single()
        .ok_or_else(|| to_pyerr("datetime out of range"))
}

/// Convert a Python object into a [`PValue`]: a JSON-shaped value, or a
/// `decimal.Decimal` or aware `datetime`, which JSON holds as strings.
pub fn py_to_pvalue(obj: &Bound<'_, PyAny>) -> PyResult<PValue> {
    if obj.is_none() {
        return Ok(PValue::Null);
    }
    // `bool` is a subclass of `int`, so it must be checked first.
    if let Ok(b) = obj.cast::<PyBool>() {
        return Ok(PValue::Bool(b.is_true()));
    }
    // Before `float`: `Decimal` converts to one, losing precision.
    if obj.is_instance(decimal_type(obj.py())?)? {
        let s: String = obj.str()?.extract()?;
        let d: Decimal = s.parse().map_err(to_pyerr)?;
        return Ok(PValue::Decimal(d));
    }
    if let Ok(dt) = obj.cast::<PyDateTime>()
        && dt.get_tzinfo().is_some()
    {
        return Ok(PValue::DateTime(aware_datetime(dt)?));
    }
    if let Ok(i) = obj.extract::<i64>() {
        return Ok(PValue::Number(i.into()));
    }
    if let Ok(f) = obj.extract::<f64>() {
        let n = serde_json::Number::from_f64(f)
            .ok_or_else(|| to_pyerr("non-finite float cannot be serialized"))?;
        return Ok(PValue::Number(n));
    }
    if let Ok(s) = obj.extract::<String>() {
        return Ok(PValue::String(s));
    }
    if let Ok(list) = obj.cast::<PyList>() {
        let mut out = Vec::with_capacity(list.len());
        for item in list.iter() {
            out.push(py_to_pvalue(&item)?);
        }
        return Ok(PValue::Array(out));
    }
    if let Ok(tuple) = obj.cast::<PyTuple>() {
        let mut out = Vec::with_capacity(tuple.len());
        for item in tuple.iter() {
            out.push(py_to_pvalue(&item)?);
        }
        return Ok(PValue::Array(out));
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        let mut map: PValues = BTreeMap::new();
        for (k, v) in dict.iter() {
            let key: String = k.extract()?;
            map.insert(key, py_to_pvalue(&v)?);
        }
        return Ok(PValue::Object(map));
    }
    Err(to_pyerr(format!(
        "unsupported Python value of type {}",
        obj.get_type().name()?,
    )))
}

/// Convert a [`PValue`] into a Python object.
pub fn pvalue_to_py<'py>(py: Python<'py>, val: &PValue) -> PyResult<Bound<'py, PyAny>> {
    match val {
        PValue::Null => Ok(py.None().into_bound(py)),
        PValue::Bool(b) => b.into_bound_py_any(py),
        PValue::Number(n) => number_to_py(py, n),
        PValue::String(s) => s.into_bound_py_any(py),
        PValue::Decimal(d) => decimal_type(py)?.call1((d.to_string(),)),
        PValue::DateTime(dt) => dt.into_bound_py_any(py),
        PValue::Array(arr) => {
            let items: Vec<Bound<'py, PyAny>> = arr
                .iter()
                .map(|v| pvalue_to_py(py, v))
                .collect::<PyResult<_>>()?;
            Ok(PyList::new(py, items)?.into_any())
        }
        PValue::Object(obj) => {
            let dict = PyDict::new(py);
            for (k, v) in obj {
                dict.set_item(k, pvalue_to_py(py, v)?)?;
            }
            Ok(dict.into_any())
        }
    }
}

/// Convert a SQL [`RowValue`] into a Python object. Recursive so array elements
/// keep their own representation — a `bytea[]` column becomes a list of `bytes`
/// rather than of `str`.
pub fn rowvalue_to_py<'py>(py: Python<'py>, val: &RowValue) -> PyResult<Bound<'py, PyAny>> {
    match val {
        RowValue::PVal(v) => pvalue_to_py(py, v),
        RowValue::Bytes(b) => Ok(PyBytes::new(py, b).into_any()),
        RowValue::Uuid(u) => u.to_string().into_bound_py_any(py),
        RowValue::Inet(i) => i.to_string().into_bound_py_any(py),
        RowValue::Cidr(c) => c.to_string().into_bound_py_any(py),
        RowValue::Timestamp(ts) => ts.into_bound_py_any(py),
        RowValue::Date(d) => d.into_bound_py_any(py),
        RowValue::Time(t) => t.into_bound_py_any(py),
        RowValue::Interval {
            months,
            days,
            micros,
        } => interval_to_timedelta(py, *months, *days, *micros),
        RowValue::Array(vals) => {
            let list = PyList::empty(py);
            for v in vals {
                list.append(rowvalue_to_py(py, v)?)?;
            }
            Ok(list.into_any())
        }
    }
}

fn number_to_py<'py>(py: Python<'py>, n: &serde_json::Number) -> PyResult<Bound<'py, PyAny>> {
    if let Some(i) = n.as_i64() {
        i.into_bound_py_any(py)
    } else if let Some(u) = n.as_u64() {
        u.into_bound_py_any(py)
    } else if let Some(f) = n.as_f64() {
        f.into_bound_py_any(py)
    } else {
        Err(to_pyerr("number out of range"))
    }
}
