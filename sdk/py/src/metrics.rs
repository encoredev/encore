//! The host meters `encore.metrics`' OTel meter provider records through:
//! instruments registered once, each measurement crossing with its
//! attributes as a Python mapping, read here; and the collector running the
//! observable instruments' callbacks.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use encore_sdk_core::telemetry::metrics::{
    Attributes, HostInstrument, HostMeters, InstrumentDescriptor, InstrumentKind, NumberKind,
    NumberValue, Observations,
};
use encore_sdk_core::telemetry::opentelemetry::{
    Array, InstrumentationScope, Key, KeyValue, StringValue, Value,
};
use encore_sdk_core::telemetry::{SpanContext, SpanContextExt};
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

/// What the OTel meter provider records through: the runtime's meter
/// provider, or nothing when metrics are not exported.
#[pyclass(frozen)]
pub struct Meters {
    meters: HostMeters,
}

impl Meters {
    pub fn new(meters: HostMeters) -> Self {
        Self { meters }
    }
}

#[pymethods]
impl Meters {
    /// Whether instruments record.
    #[getter]
    fn enabled(&self) -> bool {
        self.meters.enabled()
    }

    /// Registers the instrument `name` of `kind` (`counter`,
    /// `up_down_counter`, `histogram`, `gauge`, `observable_counter`,
    /// `observable_up_down_counter`, `observable_gauge`), recording `f64`s,
    /// in the meter `scope_name`. `boundaries`: a histogram's advisory
    /// explicit bucket boundaries. An instrument identical to one
    /// registered shares its aggregation; an invalid one (name, unit)
    /// records nothing, as does every one when metrics are not exported.
    #[pyo3(signature = (
        scope_name,
        scope_version,
        scope_schema_url,
        scope_attrs,
        kind,
        name,
        unit,
        description,
        boundaries,
    ) -> "Instrument")]
    #[allow(clippy::too_many_arguments)]
    fn instrument(
        &self,
        scope_name: String,
        scope_version: Option<String>,
        scope_schema_url: Option<String>,
        scope_attrs: Option<&Bound<'_, PyAny>>,
        kind: &str,
        name: String,
        unit: String,
        description: String,
        boundaries: Option<Vec<f64>>,
    ) -> PyResult<Instrument> {
        let kind = match kind {
            "counter" => InstrumentKind::Counter,
            "up_down_counter" => InstrumentKind::UpDownCounter,
            "histogram" => InstrumentKind::Histogram,
            "gauge" => InstrumentKind::Gauge,
            "observable_counter" => InstrumentKind::ObservableCounter,
            "observable_up_down_counter" => InstrumentKind::ObservableUpDownCounter,
            "observable_gauge" => InstrumentKind::ObservableGauge,
            other => {
                return Err(PyValueError::new_err(format!(
                    "unknown instrument kind {other:?}"
                )));
            }
        };
        let mut scope = InstrumentationScope::builder(scope_name);
        if let Some(version) = scope_version.filter(|v| !v.is_empty()) {
            scope = scope.with_version(version);
        }
        if let Some(url) = scope_schema_url.filter(|u| !u.is_empty()) {
            scope = scope.with_schema_url(url);
        }
        let attrs = attributes(scope_attrs)?;
        if !attrs.is_empty() {
            scope = scope.with_attributes(attrs);
        }
        let d = InstrumentDescriptor {
            kind,
            number: NumberKind::F64,
            name,
            unit,
            description,
            boundaries,
        };
        Ok(Instrument {
            inner: self.meters.instrument(scope.build(), &d),
        })
    }

    /// Sets the collector, once: raises `RuntimeError` when one is set,
    /// which stays. `collect()` runs every observable instrument's
    /// callbacks and returns their observations, each `(instrument id,
    /// value, attributes)`. Called once per collection, on a thread of the
    /// runtime's, which takes the GIL; a collection waits for it at most a
    /// second. Its exceptions are unraisable.
    #[pyo3(signature = (collect) -> "None")]
    fn set_collector(&self, collect: Py<PyAny>) -> PyResult<()> {
        self.meters
            .try_set_collector(move |out| {
                // None once the interpreter is exiting.
                crate::aio::attach(|py| {
                    if let Err(err) = observe(py, &collect, out) {
                        err.write_unraisable(py, None);
                    }
                });
            })
            .map_err(|err| PyRuntimeError::new_err(format!("metrics: {err}")))
    }
}

/// Runs `collect`, adding what it returns to `out`.
fn observe(py: Python<'_>, collect: &Py<PyAny>, out: &mut Observations) -> PyResult<()> {
    let observed = collect.call0(py)?;
    for item in observed.bind(py).try_iter()? {
        let (id, value, attrs): (u32, f64, Option<Bound<'_, PyAny>>) = item?.extract()?;
        let attrs = attributes(attrs.as_ref())?;
        out.observe(id, NumberValue::F64(value), Attributes::Values(&attrs));
    }
    Ok(())
}

/// An instrument registered with [`Meters::instrument`].
#[pyclass(frozen)]
pub struct Instrument {
    inner: HostInstrument,
}

#[pymethods]
impl Instrument {
    /// Identifies an observable instrument's observations.
    #[getter]
    fn id(&self) -> u32 {
        self.inner.id()
    }

    /// Records `value` with `attrs` (a mapping of attribute names to
    /// strings, bools, ints, floats, or sequences of one of them; others
    /// are dropped), taken in the span `span` (its 25-byte context), which
    /// a sampled span keeps as an exemplar. Nothing for an observable
    /// instrument.
    #[pyo3(signature = (value, attrs=None, span=None) -> "None")]
    fn record(
        &self,
        value: f64,
        attrs: Option<&Bound<'_, PyAny>>,
        span: Option<&[u8]>,
    ) -> PyResult<()> {
        let attrs = attributes(attrs)?;
        let span = span.and_then(SpanContext::from_bytes);
        self.inner.record(
            NumberValue::F64(value),
            Attributes::Values(&attrs),
            span.as_ref(),
        );
        Ok(())
    }
}

/// The attributes of a mapping: each string key with a value an attribute
/// can hold.
fn attributes(attrs: Option<&Bound<'_, PyAny>>) -> PyResult<Vec<KeyValue>> {
    let Some(attrs) = attrs.filter(|a| !a.is_none()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(attrs.len().unwrap_or_default());
    let mut push = |key: Bound<'_, PyAny>, value: Bound<'_, PyAny>| -> PyResult<()> {
        let Ok(key) = key.cast_into::<PyString>() else {
            return Ok(());
        };
        if let Some(value) = attribute_value(&value)? {
            out.push(KeyValue::new(attribute_key(key)?, value));
        }
        Ok(())
    };
    if let Ok(dict) = attrs.cast::<PyDict>() {
        for (key, value) in dict.iter() {
            push(key, value)?;
        }
    } else {
        for item in attrs.call_method0("items")?.try_iter()? {
            let (key, value) = item?.extract()?;
            push(key, value)?;
        }
    }
    Ok(out)
}

/// How many attribute names [`attribute_key`] keeps.
const KEYS_CAPACITY: usize = 4096;

/// An attribute name, and the Python string it was read from.
type KeptKey = (Py<PyString>, Key);

/// Attribute names by the Python string they were read from, which each
/// keeps alive: its address is not reused while it is kept, and a string
/// does not change.
static KEYS: LazyLock<Mutex<HashMap<usize, KeptKey>>> = LazyLock::new(Mutex::default);

/// The attribute name `key`. Names are mostly the same few literals, each one
/// Python string: reading one once saves encoding it at every measurement.
fn attribute_key(key: Bound<'_, PyString>) -> PyResult<Key> {
    let id = key.as_ptr() as usize;
    let mut keys = KEYS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, k)) = keys.get(&id) {
        return Ok(k.clone());
    }
    let k = Key::from(Arc::<str>::from(key.to_cow()?.as_ref()));
    if keys.len() < KEYS_CAPACITY {
        keys.insert(id, (key.unbind(), k.clone()));
    }
    Ok(k)
}

/// An attribute's value: a string, bool, int, float, or a sequence of one
/// of them. `None` for any other, an int beyond `i64`, and a mixed or
/// empty sequence.
fn attribute_value(value: &Bound<'_, PyAny>) -> PyResult<Option<Value>> {
    if let Ok(s) = value.cast::<PyString>() {
        return Ok(Some(Value::String(s.to_cow()?.into_owned().into())));
    }
    // A bool is an int too.
    if let Ok(b) = value.cast::<PyBool>() {
        return Ok(Some(Value::Bool(b.is_true())));
    }
    if value.is_instance_of::<PyInt>() {
        return Ok(value.extract::<i64>().ok().map(Value::I64));
    }
    if let Ok(f) = value.cast::<PyFloat>() {
        return Ok(Some(Value::F64(f.value())));
    }
    if value.is_instance_of::<PyList>() || value.is_instance_of::<PyTuple>() {
        return array(value);
    }
    Ok(None)
}

/// A homogeneous sequence's array.
fn array(seq: &Bound<'_, PyAny>) -> PyResult<Option<Value>> {
    let items: Vec<Value> = seq
        .try_iter()?
        .map(|item| attribute_value(&item?))
        .collect::<PyResult<Option<Vec<Value>>>>()?
        .unwrap_or_default();
    let array = match items.first() {
        Some(Value::String(_)) => items
            .into_iter()
            .map(|v| match v {
                Value::String(s) => Some(s),
                _ => None,
            })
            .collect::<Option<Vec<StringValue>>>()
            .map(Array::String),
        Some(Value::Bool(_)) => items
            .into_iter()
            .map(|v| match v {
                Value::Bool(b) => Some(b),
                _ => None,
            })
            .collect::<Option<Vec<bool>>>()
            .map(Array::Bool),
        Some(Value::I64(_)) => items
            .into_iter()
            .map(|v| match v {
                Value::I64(i) => Some(i),
                _ => None,
            })
            .collect::<Option<Vec<i64>>>()
            .map(Array::I64),
        Some(Value::F64(_)) => items
            .into_iter()
            .map(|v| match v {
                Value::F64(f) => Some(f),
                _ => None,
            })
            .collect::<Option<Vec<f64>>>()
            .map(Array::F64),
        _ => None,
    };
    Ok(array.map(Value::Array))
}
