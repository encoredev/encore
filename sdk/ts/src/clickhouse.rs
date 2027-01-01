//! ClickHouse databases, for `@encore.dev/sdk/storage/clickhouse`: the core's
//! [`clickhouse::Database`] with its values converted to and from JS.
//!
//! JS values become [`Value`]s on the JS thread, when a [`ClickHouseParams`]
//! or [`ClickHouseInsertRows`] is made, so the calls that take them can run
//! off it. Rows come back in batches: what has arrived, up to a limit, per
//! call, so a row costs no round trip of its own.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex};

use encore_sdk_core::clickhouse::{self, Column, Error, Summary, Type, Value, infer_type};
use futures::FutureExt as _;
use malachite::{Integer, Natural};
use napi::bindgen_prelude::{Buffer, ToNapiValue};
use napi::{
    Env, JsBigInt, JsDate, JsFunction, JsObject, JsString, JsTypedArray, JsUnknown, NapiRaw,
    ValueType, sys,
};
use napi_derive::napi;
use tokio::sync::Mutex;

use crate::telemetry::parent_context;

/// Which of a database's users a call is made as. See [`clickhouse::Access`].
#[napi]
pub enum ClickHouseAccess {
    Read,
    Write,
    Admin,
}

impl From<ClickHouseAccess> for clickhouse::Access {
    fn from(access: ClickHouseAccess) -> Self {
        match access {
            ClickHouseAccess::Read => Self::Read,
            ClickHouseAccess::Write => Self::Write,
            ClickHouseAccess::Admin => Self::Admin,
        }
    }
}

/// A ClickHouse database: each call says which access it is made with, as
/// the SDK's handles hold it.
#[napi]
pub struct ClickHouseDatabase {
    db: Arc<clickhouse::Database>,
}

impl ClickHouseDatabase {
    pub(crate) fn new(db: Arc<clickhouse::Database>) -> Self {
        Self { db }
    }
}

/// What a statement did, from the server's `X-ClickHouse-Summary`. Counts
/// are numbers: no count reaches 2^53.
#[napi(object)]
pub struct ClickHouseSummary {
    pub query_id: String,
    pub rows_read: f64,
    pub bytes_read: f64,
    pub rows_written: f64,
    pub bytes_written: f64,
}

impl From<Summary> for ClickHouseSummary {
    fn from(s: Summary) -> Self {
        Self {
            query_id: s.query_id,
            rows_read: s.read_rows as f64,
            bytes_read: s.read_bytes as f64,
            rows_written: s.written_rows as f64,
            bytes_written: s.written_bytes as f64,
        }
    }
}

/// A call's settings, as the SDK passes them: values already text.
fn settings_of(settings: Option<HashMap<String, String>>) -> Vec<(String, String)> {
    settings
        .map(|s| s.into_iter().collect())
        .unwrap_or_default()
}

#[napi]
impl ClickHouseDatabase {
    /// A URL for another ClickHouse client to connect to the database with,
    /// as `access`'s user: `http[s]://user:password@host:port/database`.
    #[napi]
    pub fn connection_string(&self, access: ClickHouseAccess) -> napi::Result<String> {
        self.db.connection_string(access.into()).map_err(ch_err)
    }

    /// Runs a query, its parameters `params`, and streams its rows.
    #[napi]
    pub async fn query(
        &self,
        access: ClickHouseAccess,
        sql: String,
        params: &ClickHouseParams,
        settings: Option<HashMap<String, String>>,
        query_id: Option<String>,
        source: Option<Buffer>,
    ) -> napi::Result<ClickHouseCursor> {
        let q = query_of(sql, params, settings, query_id);
        let rows = self
            .db
            .query_in(access.into(), q, &parent_context(source))
            .await
            .map_err(ch_err)?;
        Ok(ClickHouseCursor {
            query_id: rows.query_id().to_string(),
            rows: Mutex::new(Some(rows)),
        })
    }

    /// Runs a statement, discarding any rows it returns.
    #[napi]
    pub async fn exec(
        &self,
        access: ClickHouseAccess,
        sql: String,
        params: &ClickHouseParams,
        settings: Option<HashMap<String, String>>,
        query_id: Option<String>,
        source: Option<Buffer>,
    ) -> napi::Result<ClickHouseSummary> {
        let q = query_of(sql, params, settings, query_id);
        let summary = self
            .db
            .exec_in(access.into(), q, &parent_context(source))
            .await
            .map_err(ch_err)?;
        Ok(summary.into())
    }

    /// Inserts `rows` into `table` (`table` or `db.table`).
    #[napi]
    pub async fn insert(
        &self,
        access: ClickHouseAccess,
        table: String,
        rows: &ClickHouseInsertRows,
        settings: Option<HashMap<String, String>>,
        query_id: Option<String>,
        source: Option<Buffer>,
    ) -> napi::Result<ClickHouseSummary> {
        let (columns, rows) = std::mem::take(&mut *rows.inner.lock().unwrap());
        let insert = clickhouse::Insert {
            table,
            columns,
            rows,
            settings: settings_of(settings),
            query_id,
        };
        let summary = self
            .db
            .insert_in(access.into(), insert, &parent_context(source))
            .await
            .map_err(ch_err)?;
        Ok(summary.into())
    }
}

fn query_of(
    sql: String,
    params: &ClickHouseParams,
    settings: Option<HashMap<String, String>>,
    query_id: Option<String>,
) -> clickhouse::Query {
    let mut q = clickhouse::Query::new(sql);
    q.params = std::mem::take(&mut *params.values.lock().unwrap());
    q.settings = settings_of(settings);
    q.query_id = query_id;
    q
}

/// A query's parameters, converted from JS, with the type each is bound as
/// when the SQL doesn't say: what a tagged template's `{pN:Type}` names.
#[napi]
pub struct ClickHouseParams {
    values: StdMutex<Vec<(String, Value)>>,
    types: Vec<String>,
}

#[napi]
impl ClickHouseParams {
    /// Converts the values of the parameters `names`, in order.
    #[napi(constructor)]
    pub fn new(env: Env, names: Vec<String>, values: Vec<JsUnknown>) -> napi::Result<Self> {
        if names.len() != values.len() {
            return Err(invalid(format!(
                "parameter count mismatch: got {} names for {} values",
                names.len(),
                values.len()
            )));
        }
        let js = Globals::new(&env)?;
        let mut params = Vec::with_capacity(names.len());
        let mut types = Vec::with_capacity(names.len());
        for (name, val) in names.into_iter().zip(values) {
            let (value, declared) = js.param(val, &format!("parameter {name}"))?;
            types.push(declared.unwrap_or_else(|| infer_type(&value)));
            params.push((name, value));
        }
        Ok(Self {
            values: StdMutex::new(params),
            types,
        })
    }

    /// The type of each parameter: the one `typed()` gave it, or the one its
    /// value is inferred to have.
    #[napi]
    pub fn types(&self) -> Vec<String> {
        self.types.clone()
    }
}

/// Rows to insert, converted from JS: the columns are the union of the rows'
/// keys, in the order they are first seen. A row without one of them leaves
/// it out, so it gets the column's default.
#[napi]
pub struct ClickHouseInsertRows {
    inner: StdMutex<(Vec<String>, clickhouse::InsertRows)>,
}

#[napi]
impl ClickHouseInsertRows {
    #[napi(constructor)]
    pub fn new(env: Env, rows: Vec<JsUnknown>) -> napi::Result<Self> {
        let js = Globals::new(&env)?;
        let mut columns: Vec<String> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut out = Vec::with_capacity(rows.len());
        for (i, row) in rows.into_iter().enumerate() {
            let entries = js
                .row_entries(row)
                .map_err(|e| invalid(format!("row {i}: {}", strip_prefix(&e.reason))))?;
            let mut values = vec![None; columns.len()];
            for (key, val) in entries {
                let at = *index.entry(key.clone()).or_insert_with(|| {
                    columns.push(key.clone());
                    values.push(None);
                    columns.len() - 1
                });
                values[at] = Some(js.param(val, &format!("row {i}, column {key}"))?.0);
            }
            out.push(values);
        }
        for row in &mut out {
            row.resize(columns.len(), None);
        }
        Ok(Self {
            inner: StdMutex::new((columns, out)),
        })
    }
}

/// The reason of an `invalid` error without its prefix, to say more before it.
fn strip_prefix(reason: &str) -> String {
    match reason
        .strip_prefix(DATABASE_ERROR_PREFIX)
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
    {
        Some(json) => json["message"].as_str().unwrap_or_default().to_string(),
        None => reason.to_string(),
    }
}

/// A query's rows, streamed.
#[napi]
pub struct ClickHouseCursor {
    rows: Mutex<Option<clickhouse::Rows>>,
    query_id: String,
}

/// How many rows one `next` returns when not told.
const DEFAULT_BATCH: u32 = 1024;

#[napi]
impl ClickHouseCursor {
    /// The query's id on the server.
    #[napi(getter)]
    pub fn query_id(&self) -> String {
        self.query_id.clone()
    }

    /// The next rows: at least one, and as many more as have arrived, up to
    /// `max`; null once there are none. Each row is an object keyed by
    /// column name.
    #[napi(ts_return_type = "Promise<Array<Record<string, any>> | null>")]
    pub async fn next(&self, max: Option<u32>) -> napi::Result<Option<RowBatch>> {
        let max = max.unwrap_or(DEFAULT_BATCH).max(1) as usize;
        let mut guard = self.rows.lock().await;
        let Some(rows) = guard.as_mut() else {
            return Ok(None);
        };
        let columns = rows.columns().clone();
        let first = match rows.next().await {
            Ok(Some(row)) => row,
            Ok(None) => {
                guard.take();
                return Ok(None);
            }
            Err(e) => {
                guard.take();
                return Err(ch_err(e));
            }
        };
        let mut batch = vec![first];
        // The rows already decoded or received: `Rows::next` keeps what it
        // read when it is dropped pending.
        while batch.len() < max {
            match rows.next().now_or_never() {
                Some(Ok(Some(row))) => batch.push(row),
                Some(Ok(None)) => {
                    guard.take();
                    break;
                }
                // Reported by the next call, after these rows.
                Some(Err(_)) | None => break,
            }
        }
        Ok(Some(RowBatch {
            columns,
            rows: batch,
        }))
    }

    /// Stops reading: a read-only query stops on the server too.
    #[napi]
    pub async fn close(&self) {
        self.rows.lock().await.take();
    }
}

/// Rows as JS objects keyed by column name. Made on the JS thread when a
/// `next` resolves.
pub struct RowBatch {
    columns: Arc<[Column]>,
    rows: Vec<Vec<Value>>,
}

impl ToNapiValue for RowBatch {
    unsafe fn to_napi_value(raw: sys::napi_env, batch: Self) -> napi::Result<sys::napi_value> {
        // SAFETY: napi calls this on the JS thread with its live env.
        let env = unsafe { Env::from_raw(raw) };
        let mut out = env.create_array_with_length(batch.rows.len())?;
        for (i, row) in batch.rows.into_iter().enumerate() {
            let mut obj = env.create_object()?;
            for (col, val) in batch.columns.iter().zip(row) {
                obj.set_named_property(&col.name, value_to_js(&env, val, Some(&col.ty))?)?;
            }
            out.set_element(i as u32, obj)?;
        }
        Ok(unsafe { out.raw() })
    }
}

/// `Number.MAX_SAFE_INTEGER`: integers up to it in magnitude are JS numbers.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// A decoded value as JS, `ty` its column's type (or the part of it the value
/// is of): see the design's TS mapping.
fn value_to_js(env: &Env, val: Value, ty: Option<&Type>) -> napi::Result<JsUnknown> {
    let ty = match ty {
        Some(Type::Nullable(t)) => Some(&**t),
        t => t,
    };
    Ok(match val {
        Value::Null => env.get_null()?.into_unknown(),
        Value::Bool(b) => env.get_boolean(b)?.into_unknown(),
        Value::Int(i) if i.unsigned_abs() <= MAX_SAFE_INTEGER => {
            env.create_int64(i)?.into_unknown()
        }
        Value::Int(i) => bigint(env, i < 0, &[i.unsigned_abs()])?,
        Value::UInt(u) if u <= MAX_SAFE_INTEGER => env.create_double(u as f64)?.into_unknown(),
        Value::UInt(u) => bigint(env, false, &[u])?,
        Value::Int128(i) => {
            let abs = i.unsigned_abs();
            bigint(env, i < 0, &[abs as u64, (abs >> 64) as u64])?
        }
        Value::UInt128(u) => bigint(env, false, &[u as u64, (u >> 64) as u64])?,
        Value::BigInt(text) => match Integer::from_str(&text) {
            Ok(n) => {
                let neg = n < 0;
                let limbs = Natural::try_from(if neg { -n } else { n })
                    .map(|abs| abs.to_limbs_asc())
                    .unwrap_or_default();
                bigint(env, neg, &limbs)?
            }
            Err(_) => env.create_string(&text)?.into_unknown(),
        },
        Value::Float32(f) => env.create_double(f64::from(f))?.into_unknown(),
        Value::Float64(f) => env.create_double(f)?.into_unknown(),
        Value::Decimal(s) | Value::Enum(s) => env.create_string(&s)?.into_unknown(),
        Value::String(bytes) => match (ty, String::from_utf8(bytes)) {
            (_, Ok(s)) => env.create_string(&s)?.into_unknown(),
            (Some(Type::FixedString(_)), Err(e)) => env
                .create_buffer_with_data(e.into_bytes())?
                .into_raw()
                .into_unknown(),
            (_, Err(e)) => env
                .create_string(&String::from_utf8_lossy(e.as_bytes()))?
                .into_unknown(),
        },
        Value::Uuid(u) => env
            .create_string(&u.hyphenated().to_string())?
            .into_unknown(),
        Value::Date(days) => {
            let text = match Value::as_naive_date(days) {
                Some(d) => d.format("%Y-%m-%d").to_string(),
                None => days.to_string(),
            };
            env.create_string(&text)?.into_unknown()
        }
        v @ (Value::DateTime { .. } | Value::DateTime64 { .. }) => {
            let (secs, nanos) = v.epoch().unwrap_or_default();
            let millis = secs as f64 * 1000.0 + f64::from(nanos / 1_000_000);
            env.create_date(millis)?.into_unknown()
        }
        Value::Time(secs) => env.create_double(secs as f64)?.into_unknown(),
        Value::Time64 { ticks, precision } => env
            .create_double(ticks as f64 / 10f64.powi(i32::from(precision)))?
            .into_unknown(),
        Value::Ipv4(ip) => env.create_string(&ip.to_string())?.into_unknown(),
        Value::Ipv6(ip) => env.create_string(&ip.to_string())?.into_unknown(),
        Value::Array(items) => {
            let elem = match ty {
                Some(Type::Array(t)) => Some(&**t),
                _ => None,
            };
            let mut arr = env.create_array_with_length(items.len())?;
            for (i, v) in items.into_iter().enumerate() {
                arr.set_element(i as u32, value_to_js(env, v, elem)?)?;
            }
            arr.into_unknown()
        }
        Value::Tuple(items) => {
            let types = match ty {
                Some(Type::Tuple(ts)) => Some(ts),
                _ => None,
            };
            let mut arr = env.create_array_with_length(items.len())?;
            for (i, v) in items.into_iter().enumerate() {
                let t = types.and_then(|ts| ts.get(i)).map(|(_, t)| t);
                arr.set_element(i as u32, value_to_js(env, v, t)?)?;
            }
            arr.into_unknown()
        }
        Value::Map(entries) => {
            let (kt, vt) = match ty {
                Some(Type::Map(k, v)) => (Some(&**k), Some(&**v)),
                _ => (None, None),
            };
            let string_keys = match kt {
                Some(Type::String | Type::FixedString(_)) => true,
                Some(_) => false,
                None => entries.iter().all(|(k, _)| matches!(k, Value::String(_))),
            };
            if string_keys {
                let mut obj = env.create_object()?;
                for (k, v) in entries {
                    let key = match k {
                        Value::String(b) => String::from_utf8_lossy(&b).into_owned(),
                        other => other.display_text(),
                    };
                    obj.set_named_property(&key, value_to_js(env, v, vt)?)?;
                }
                obj.into_unknown()
            } else {
                // `new Map(entries)`.
                let mut pairs = env.create_array_with_length(entries.len())?;
                for (i, (k, v)) in entries.into_iter().enumerate() {
                    let mut pair = env.create_array_with_length(2)?;
                    pair.set_element(0, value_to_js(env, k, kt)?)?;
                    pair.set_element(1, value_to_js(env, v, vt)?)?;
                    pairs.set_element(i as u32, pair)?;
                }
                let ctor: JsFunction = env.get_global()?.get_named_property("Map")?;
                ctor.new_instance(&[pairs])?.into_unknown()
            }
        }
        Value::Json(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(json) => env.to_js_value(&json)?,
            Err(_) => env.create_string(&text)?.into_unknown(),
        },
    })
}

fn bigint(env: &Env, negative: bool, words: &[u64]) -> napi::Result<JsUnknown> {
    env.create_bigint_from_words(negative, words.to_vec())?
        .into_unknown()
}

/// How deeply a parameter's arrays and objects may nest: one holding itself
/// would otherwise overflow the stack.
const MAX_DEPTH: usize = 128;

/// The marker `typed()`'s wrapper has on its prototype (`database.ts`).
const TYPED_MARKER: &str = "__encore_clickhouse_type";

/// The marker the SDK's `Decimal` has on its prototype (`types/mod.ts`).
const DECIMAL_MARKER: &str = "__encore_decimal";

/// The JS globals converting values needs.
struct Globals {
    env: Env,
    map: JsFunction,
    array_from: JsFunction,
}

impl Globals {
    fn new(env: &Env) -> napi::Result<Self> {
        let global = env.get_global()?;
        let array = global
            .get_named_property::<JsFunction>("Array")?
            .coerce_to_object()?;
        Ok(Self {
            env: *env,
            map: global.get_named_property("Map")?,
            array_from: array.get_named_property("from")?,
        })
    }

    /// A parameter's (or inserted column's) value, and the type `typed()`
    /// gave it, if it did. `what` names it in errors: `parameter p0`.
    fn param(&self, val: JsUnknown, what: &str) -> napi::Result<(Value, Option<String>)> {
        if val.get_type()? == ValueType::Object {
            // Safety: checked to be an object.
            let obj: JsObject = unsafe { val.cast() };
            if obj.has_property(TYPED_MARKER)? && !obj.has_own_property(TYPED_MARKER)? {
                let type_name = obj
                    .get_named_property::<JsString>("type")?
                    .into_utf8()?
                    .into_owned()?;
                // The name goes into the SQL, `{name:Type}`: it must be a type.
                let ty = Type::parse(&type_name)
                    .ok()
                    .filter(|_| !type_name.contains(['{', '}']))
                    .ok_or_else(|| {
                        invalid(format!(
                            "{what}: {type_name:?} is not a valid ClickHouse type"
                        ))
                    })?;
                let value = self.value(obj.get_named_property("value")?, 0)?;
                return Ok((coerce(value, &ty), Some(type_name)));
            }
        }
        let value = self
            .value(val, 0)
            .map_err(|e| invalid(format!("{what}: {}", strip_prefix(&e.reason))))?;
        Ok((value, None))
    }

    /// A row's keys and values: an object's own enumerable properties, or a
    /// `Map`'s entries with string keys. Undefined values are left out.
    fn row_entries(&self, row: JsUnknown) -> napi::Result<Vec<(String, JsUnknown)>> {
        if row.get_type()? != ValueType::Object || row.is_array()? {
            return Err(invalid(
                "insert row must be an object or Map keyed by column name",
            ));
        }
        // Safety: checked to be an object.
        let obj: JsObject = unsafe { row.cast() };
        let mut out = Vec::new();
        if obj.instanceof(&self.map)? {
            for (k, v) in self.map_entries(obj)? {
                if k.get_type()? != ValueType::String {
                    return Err(invalid("insert row Map keys must be column name strings"));
                }
                if v.get_type()? == ValueType::Undefined {
                    continue;
                }
                let key = k.coerce_to_string()?.into_utf8()?.into_owned()?;
                out.push((key, v));
            }
            return Ok(out);
        }
        for key in JsObject::keys(&obj)? {
            let v: JsUnknown = obj.get_named_property(&key)?;
            if v.get_type()? != ValueType::Undefined {
                out.push((key, v));
            }
        }
        Ok(out)
    }

    fn map_entries(&self, map: JsObject) -> napi::Result<Vec<(JsUnknown, JsUnknown)>> {
        let pairs: JsObject = self.array_from.call(None, &[map])?.coerce_to_object()?;
        let len = pairs.get_array_length()?;
        let mut out = Vec::with_capacity(len as usize);
        for i in 0..len {
            let pair: JsObject = pairs.get_element(i)?;
            out.push((pair.get_element(0)?, pair.get_element(1)?));
        }
        Ok(out)
    }

    /// A JS value as a ClickHouse value: see the design's inferred types.
    fn value(&self, val: JsUnknown, depth: usize) -> napi::Result<Value> {
        if depth >= MAX_DEPTH {
            return Err(invalid(format!(
                "value exceeds maximum nesting depth of {MAX_DEPTH} (possible circular reference)"
            )));
        }
        Ok(match val.get_type()? {
            ValueType::Null | ValueType::Undefined => Value::Null,
            ValueType::Boolean => Value::Bool(val.coerce_to_bool()?.get_value()?),
            ValueType::Number => {
                let n = val.coerce_to_number()?.get_double()?;
                if n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER as f64 {
                    Value::Int(n as i64)
                } else {
                    Value::Float64(n)
                }
            }
            ValueType::String => Value::from(val.coerce_to_string()?.into_utf8()?.into_owned()?),
            ValueType::BigInt => {
                // Safety: checked to be a bigint.
                let mut big: JsBigInt = unsafe { val.cast() };
                let (negative, words) = big.get_words()?;
                bigint_value(negative, &words)?
            }
            ValueType::Object => self.object(val, depth)?,
            other => {
                return Err(invalid(format!(
                    "values of type {other:?} cannot be used as ClickHouse values"
                )));
            }
        })
    }

    fn object(&self, val: JsUnknown, depth: usize) -> napi::Result<Value> {
        if val.is_date()? {
            // Safety: checked to be a date.
            let date: JsDate = unsafe { val.cast() };
            let millis = date.value_of()?;
            if !millis.is_finite() {
                return Err(invalid("invalid Date cannot be used as a ClickHouse value"));
            }
            return Ok(Value::timestamp_micros(millis as i64 * 1000));
        }
        if val.is_typedarray()? {
            // Safety: checked to be a typed array.
            let arr: JsTypedArray = unsafe { val.cast() };
            let arr = arr.into_value()?;
            if !matches!(
                arr.typedarray_type,
                napi::TypedArrayType::Uint8 | napi::TypedArrayType::Uint8Clamped
            ) {
                return Err(invalid(
                    "only Uint8Array typed arrays can be used as ClickHouse values",
                ));
            }
            // An empty array's data pointer may be null, which `as_ref`
            // makes a slice of.
            if arr.length == 0 {
                return Ok(Value::String(Vec::new()));
            }
            let bytes: &[u8] = arr.as_ref();
            return Ok(Value::String(bytes.to_vec()));
        }
        let mut is_arraybuffer = false;
        // Safety: `val` is a live value of `env`.
        napi::check_status!(unsafe {
            sys::napi_is_arraybuffer(self.env.raw(), val.raw(), &mut is_arraybuffer)
        })?;
        if is_arraybuffer {
            // Safety: checked to be an ArrayBuffer.
            let buf: napi::JsArrayBuffer = unsafe { val.cast() };
            return Ok(Value::String(buf.into_value()?.to_vec()));
        }
        if val.is_array()? {
            // Safety: checked to be an array.
            let arr: JsObject = unsafe { val.cast() };
            let items = (0..arr.get_array_length()?)
                .map(|i| self.value(arr.get_element(i)?, depth + 1))
                .collect::<napi::Result<_>>()?;
            return Ok(Value::Array(items));
        }
        // Safety: checked to be an object.
        let obj: JsObject = unsafe { val.cast() };
        if obj.has_property(TYPED_MARKER)? && !obj.has_own_property(TYPED_MARKER)? {
            let type_name = obj
                .get_named_property::<JsString>("type")?
                .into_utf8()?
                .into_owned()?;
            let value = self.value(obj.get_named_property("value")?, depth + 1)?;
            return Ok(match Type::parse(&type_name) {
                Ok(ty) => coerce(value, &ty),
                Err(_) => value,
            });
        }
        if obj.has_property(DECIMAL_MARKER)? {
            let text = obj.get_named_property::<JsString>("value")?;
            return Ok(Value::Decimal(text.into_utf8()?.into_owned()?));
        }
        if obj.instanceof(&self.map)? {
            let entries = self
                .map_entries(obj)?
                .into_iter()
                .map(|(k, v)| Ok((self.value(k, depth + 1)?, self.value(v, depth + 1)?)))
                .collect::<napi::Result<_>>()?;
            return Ok(Value::Map(entries));
        }
        let mut entries = Vec::new();
        for key in JsObject::keys(&obj)? {
            let v: JsUnknown = obj.get_named_property(&key)?;
            if v.get_type()? == ValueType::Undefined {
                continue;
            }
            entries.push((Value::from(key), self.value(v, depth + 1)?));
        }
        Ok(Value::Map(entries))
    }
}

/// A JS bigint's value: `Int64` if it fits, then `UInt64`, 128 bits, and up
/// to 256 bits as decimal text.
fn bigint_value(negative: bool, words: &[u64]) -> napi::Result<Value> {
    let len = words.iter().rposition(|w| *w != 0).map_or(0, |i| i + 1);
    let words = &words[..len];
    if words.len() <= 2 {
        let abs = u128::from(words.first().copied().unwrap_or(0))
            | u128::from(words.get(1).copied().unwrap_or(0)) << 64;
        return Ok(if negative {
            if abs <= 1 << 63 {
                Value::Int((abs as i64).wrapping_neg())
            } else if abs <= 1 << 127 {
                Value::Int128((abs as i128).wrapping_neg())
            } else {
                Value::BigInt(format!("-{abs}"))
            }
        } else if abs <= i64::MAX as u128 {
            Value::Int(abs as i64)
        } else if abs <= u128::from(u64::MAX) {
            Value::UInt(abs as u64)
        } else if abs <= i128::MAX as u128 {
            Value::Int128(abs as i128)
        } else {
            Value::UInt128(abs)
        });
    }
    if words.len() > 4 {
        return Err(invalid(
            "bigint wider than 256 bits cannot be used as a ClickHouse value",
        ));
    }
    let abs = Natural::from_owned_limbs_asc(words.to_vec());
    Ok(Value::BigInt(if negative {
        format!("-{abs}")
    } else {
        abs.to_string()
    }))
}

/// `value` made into what `ty` takes where the text of its JS form isn't:
/// a `Date` bound as a `DateTime` (whole seconds) or as a `Date`/`Date32`
/// (its UTC day).
fn coerce(value: Value, ty: &Type) -> Value {
    match (value, ty) {
        (v, Type::Nullable(t)) => coerce(v, t),
        (Value::Array(items), Type::Array(t)) => {
            Value::Array(items.into_iter().map(|v| coerce(v, t)).collect())
        }
        (Value::Map(entries), Type::Map(k, v)) => Value::Map(
            entries
                .into_iter()
                .map(|(kv, vv)| (coerce(kv, k), coerce(vv, v)))
                .collect(),
        ),
        (Value::Tuple(items), Type::Tuple(ts)) | (Value::Array(items), Type::Tuple(ts)) => {
            Value::Tuple(
                items
                    .into_iter()
                    .enumerate()
                    .map(|(i, v)| match ts.get(i) {
                        Some((_, t)) => coerce(v, t),
                        None => v,
                    })
                    .collect(),
            )
        }
        (v @ Value::DateTime64 { .. }, Type::DateTime(_)) => {
            let (secs, _) = v.epoch().unwrap_or_default();
            Value::DateTime { secs, tz: None }
        }
        (v @ Value::DateTime64 { .. }, Type::Date | Type::Date32) => {
            let (secs, _) = v.epoch().unwrap_or_default();
            Value::Date(secs.div_euclid(86_400) as i32)
        }
        (v, _) => v,
    }
}

/// Begins the reason of an error that is a ClickHouse `DatabaseError`, which
/// the rest of the reason holds as JSON. The SDK's `storage/clickhouse`
/// throws such an error as a `DatabaseError` (see `errors.ts`, which has the
/// same prefix).
const DATABASE_ERROR_PREFIX: &str = "encore:clickhouse.DatabaseError:";

/// `err` as a JS error, which the SDK throws as a `DatabaseError`.
fn ch_err(err: Error) -> napi::Error {
    let kind = match &err {
        Error::Server { .. } => "server",
        Error::Unavailable(_) => "unavailable",
        Error::Canceled => "canceled",
        Error::Decode(_) => "decode",
        Error::InvalidArgument(_) => "invalid_argument",
        Error::NoRows => "no_rows",
        Error::TooManyRows => "too_many_rows",
    };
    let (code, name) = match &err {
        Error::Server { code, name, .. } => (*code, name.as_str()),
        _ => (0, ""),
    };
    let json = serde_json::json!({
        "message": err.to_string(),
        "kind": kind,
        "code": code,
        "codeName": name,
    });
    napi::Error::new(
        napi::Status::GenericFailure,
        format!("{DATABASE_ERROR_PREFIX}{json}"),
    )
}

/// An argument the call can't use, as a `DatabaseError` of kind
/// `invalid_argument`.
fn invalid(message: impl Into<String>) -> napi::Error {
    let mut err = ch_err(Error::InvalidArgument(message.into()));
    err.status = napi::Status::InvalidArg;
    err
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bigints_take_the_narrowest_type() {
        let v = |neg, words: &[u64]| bigint_value(neg, words).unwrap();
        assert_eq!(v(false, &[5]), Value::Int(5));
        assert_eq!(v(true, &[1 << 63]), Value::Int(i64::MIN));
        assert_eq!(v(false, &[1 << 63]), Value::UInt(1 << 63));
        assert_eq!(v(false, &[0, 1]), Value::Int128(1 << 64));
        assert_eq!(v(true, &[0, 1 << 63]), Value::Int128(i128::MIN));
        assert_eq!(v(false, &[0, 1 << 63]), Value::UInt128(1 << 127));
        assert_eq!(
            v(false, &[0, 0, 1]),
            Value::BigInt("340282366920938463463374607431768211456".into())
        );
        assert_eq!(infer_type(&v(true, &[0, 0, 1])), "Int256");
        assert!(bigint_value(false, &[0, 0, 0, 0, 1]).is_err());
        assert_eq!(v(false, &[7, 0, 0]), Value::Int(7));
    }

    #[test]
    fn dates_coerce_to_declared_types() {
        let t = Value::timestamp_micros(-1_500_000);
        assert_eq!(
            coerce(t.clone(), &Type::parse("DateTime").unwrap()),
            Value::DateTime { secs: -2, tz: None }
        );
        assert_eq!(
            coerce(t.clone(), &Type::parse("Nullable(Date32)").unwrap()),
            Value::Date(-1)
        );
        assert_eq!(
            coerce(
                Value::Array(vec![t.clone()]),
                &Type::parse("Array(Date)").unwrap()
            ),
            Value::Array(vec![Value::Date(-1)])
        );
        assert_eq!(coerce(t.clone(), &Type::parse("DateTime64(3)").unwrap()), t);
    }

    #[test]
    fn errors_are_prefixed_json() {
        let err = ch_err(Error::Server {
            code: 60,
            name: "UNKNOWN_TABLE".into(),
            message: "Code: 60. DB::Exception: no. (UNKNOWN_TABLE)".into(),
        });
        let json = err.reason.strip_prefix(DATABASE_ERROR_PREFIX).unwrap();
        let got: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(
            got,
            serde_json::json!({
                "message": "Code: 60. DB::Exception: no. (UNKNOWN_TABLE)",
                "kind": "server",
                "code": 60,
                "codeName": "UNKNOWN_TABLE",
            })
        );
        assert_eq!(strip_prefix(&invalid("bad").reason), "bad");
    }
}
