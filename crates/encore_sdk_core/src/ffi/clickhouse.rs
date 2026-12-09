//! ClickHouse databases: queries, statements and inserts over the runtime's
//! ClickHouse clients, and connection strings for other clients.
//!
//! A database handle ([`encore_clickhouse_open`]) is cheap and never
//! connects by itself: every call is one HTTP request, made as the user of
//! the access level the call names (an `ENCORE_CLICKHOUSE_ACCESS_*`
//! constant). See the crate's `clickhouse` module.
//!
//! # Encodings
//!
//! Values cross the boundary as tagged [`Value`]s, both ways: the host
//! encodes parameters and inserted rows, and decodes rows. All integers are
//! little-endian, and a `str` or `bytes` is a `u32` length followed by that
//! many bytes (a `str` is UTF-8):
//!
//! ```text
//! value    = tag:u8 …
//!   0 Null
//!   1 Bool        u8 (0 or 1)
//!   2 Int         i64             Int8–Int64, Interval*
//!   3 UInt        u64             UInt8–UInt64
//!   4 Int128      i128
//!   5 UInt128     u128
//!   6 BigInt      str             Int256/UInt256, decimal text
//!   7 Float32     f32
//!   8 Float64     f64
//!   9 Decimal     str             exact text, such as "-12.30"
//!  10 String      bytes           String/FixedString, not necessarily UTF-8
//!  11 Uuid        16 bytes        RFC 4122 byte order
//!  12 Date        i32             days since 1970-01-01
//!  13 DateTime    secs:i64 tz:str          tz empty: none
//!  14 DateTime64  ticks:i64 precision:u8 tz:str
//!  15 Time        i64             seconds
//!  16 Time64      ticks:i64 precision:u8
//!  17 Enum        str             the name
//!  18 Ipv4        4 bytes         network order
//!  19 Ipv6        16 bytes        network order
//!  20 Array       count:u32 value*
//!  21 Tuple       count:u32 value*
//!  22 Map         count:u32 (key:value value:value)*
//!  23 Json        str             a JSON column's text
//!
//! params   = count:u32 (name:str value)*            empty buffer: none
//! settings = count:u32 (name:str value:str)*        empty buffer: none
//! insert   = ncols:u32 name:str* nrows:u32 (value{ncols})*
//!            where a value may also be tag 255: the row leaves the column
//!            out, and it gets its default
//! columns  = query_id:str ncols:u32 (name:str type:str)*
//! rows     = count:u32 (value{ncols})*
//! summary  = query_id:str read_rows:u64 read_bytes:u64 written_rows:u64
//!            written_bytes:u64 result_rows:u64 elapsed_ns:u64
//! server_err = code:i32 name:str
//! ```
//!
//! # Parameters
//!
//! ClickHouse binds parameters on the server: the SQL declares each as
//! `{name:Type}`, and its value is sent beside the query as text. Before a
//! value is rendered, it is fitted to the type the SQL declares for it, so a
//! host can pass its own timestamp for a `Date` or `DateTime` parameter:
//! a timestamp becomes the UTC date for `Date`/`Date32`, whole seconds for
//! `DateTime`, and the elements of arrays, tuples and maps are fitted alike.
//! A list fits a `Tuple(...)` of its length. Anything else is sent as it is,
//! for the server to parse as the declared type.
//!
//! # Errors
//!
//! A failed call returns the kind of [`encore_clickhouse::Error`] it failed
//! with, as an `ENCORE_CLICKHOUSE_*` status, and its message in `out_err`.
//! [`ENCORE_CLICKHOUSE_SERVER_ERROR`] also writes the server's exception
//! code and its name to `out_server_err`. [`ENCORE_ERR`] is a misuse of the
//! ABI: a NULL handle, a malformed encoding.
//!
//! # Waiting
//!
//! The calls that make a request ([`encore_clickhouse_query`],
//! [`encore_clickhouse_rows_next`], [`encore_clickhouse_exec`] and
//! [`encore_clickhouse_insert`]) take an [`EncoreCompletion`]: they block,
//! or report their result through a callback, their out pointers then
//! writable as it says.
//!
//! # Cancellation
//!
//! A call that waits takes a cancel handle, or NULL. Cancelling it with
//! [`encore_clickhouse_cancel`], from another thread, ends the call with
//! [`ENCORE_CLICKHOUSE_CANCELED`] at once: its request is dropped, closing
//! the connection, and a read's query stops on the server
//! (`cancel_http_readonly_queries_on_client_close`). Rows whose read was
//! cancelled are closed.

use std::collections::HashMap;
use std::ffi::{c_char, c_int};
use std::future::Future;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::abi::*;
use super::telemetry::parent_context;
use crate::clickhouse::{Access, Database, Error, Query, Rows, Type, Value};
use crate::names::EncoreName;

/// Reads: `SELECT`, `SHOW`. Made as the read user, or as a higher level's
/// with `readonly = 2`.
pub const ENCORE_CLICKHOUSE_ACCESS_READ: c_int = 0;
/// Reads and changes to rows: `INSERT`, `ALTER … UPDATE/DELETE`.
pub const ENCORE_CLICKHOUSE_ACCESS_WRITE: c_int = 1;
/// Anything on the database, its schema included.
pub const ENCORE_CLICKHOUSE_ACCESS_ADMIN: c_int = 2;

/// The server refused or failed the query: `out_server_err` holds its
/// exception code and name, `out_err` its message.
pub const ENCORE_CLICKHOUSE_SERVER_ERROR: c_int = 1;
/// The server can't be reached, or the database isn't configured for the
/// access asked for.
pub const ENCORE_CLICKHOUSE_UNAVAILABLE: c_int = 2;
/// The call's cancel handle was cancelled.
pub const ENCORE_CLICKHOUSE_CANCELED: c_int = 3;
/// The server's response couldn't be decoded.
pub const ENCORE_CLICKHOUSE_DECODE: c_int = 4;
/// An argument the call can't use: a bad table name, a value the server
/// can't take as a parameter.
pub const ENCORE_CLICKHOUSE_INVALID_ARGUMENT: c_int = 5;

/// At most this many rows go in a batch of [`encore_clickhouse_rows_next`],
/// and a batch ends early once it holds this many bytes.
const BATCH_ROWS: usize = 256;
const BATCH_BYTES: usize = 64 * 1024;

/// Opaque handle to a ClickHouse database. Thread-safe.
pub struct EncoreClickHouseDb {
    pub(super) db: Arc<Database>,
    pub(super) handle: tokio::runtime::Handle,
}

/// Opaque handle that cancels the call it is passed to. Safe to cancel from
/// any thread while that call runs.
pub struct EncoreClickHouseCancel {
    token: CancellationToken,
}

/// Opaque handle to the rows of a running query. Its calls run one at a
/// time.
pub struct EncoreClickHouseRows {
    /// `None` once read to the end, failed or cancelled.
    rows: Option<Rows>,
    ncols: usize,
    handle: tokio::runtime::Handle,
}

/// The [`Access`] an `ENCORE_CLICKHOUSE_ACCESS_*` constant names, setting
/// `out_err` if it is none of them.
unsafe fn access_of(access: c_int, out_err: *mut *mut c_char) -> Option<Access> {
    match access {
        ENCORE_CLICKHOUSE_ACCESS_READ => Some(Access::Read),
        ENCORE_CLICKHOUSE_ACCESS_WRITE => Some(Access::Write),
        ENCORE_CLICKHOUSE_ACCESS_ADMIN => Some(Access::Admin),
        _ => {
            set_err(
                out_err,
                format!("encore: unknown ClickHouse access {access}"),
            );
            None
        }
    }
}

/// Writes `err` to the out parameters, returning its status.
unsafe fn fail(err: Error, out_server_err: *mut EncoreBuf, out_err: *mut *mut c_char) -> c_int {
    set_err(out_err, err.to_string());
    match err {
        Error::Server { code, name, .. } => {
            if !out_server_err.is_null() {
                *out_server_err = buf_from_vec(wire::server_error(code, &name));
            }
            ENCORE_CLICKHOUSE_SERVER_ERROR
        }
        Error::Unavailable(_) => ENCORE_CLICKHOUSE_UNAVAILABLE,
        Error::Canceled => ENCORE_CLICKHOUSE_CANCELED,
        Error::Decode(_) => ENCORE_CLICKHOUSE_DECODE,
        Error::InvalidArgument(_) => ENCORE_CLICKHOUSE_INVALID_ARGUMENT,
        Error::NoRows | Error::TooManyRows => ENCORE_ERR,
    }
}

/// `fut`, or [`Error::Canceled`] once `token` is cancelled, dropping `fut`:
/// its request with it.
async fn cancellable<T, F>(token: Option<CancellationToken>, fut: F) -> Result<T, Error>
where
    F: Future<Output = Result<T, Error>>,
{
    match token {
        None => fut.await,
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => Err(Error::Canceled),
            out = fut => out,
        },
    }
}

/// The token of the cancel handle `cancel`, if not NULL.
unsafe fn cancel_token(cancel: *mut EncoreClickHouseCancel) -> Option<CancellationToken> {
    cancel.as_ref().map(|c| c.token.clone())
}

/// Open a handle to the named database. It doesn't connect: each call is a
/// request of its own. In test mode it is the process's own instance,
/// provisioned now. A database the runtime config lacks fails each call
/// with [`ENCORE_CLICKHOUSE_UNAVAILABLE`], saying why. Release it with
/// [`encore_clickhouse_close`]. NULL with `out_err` set on failure.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be a valid C string.
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_clickhouse_open(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out_err: *mut *mut c_char,
) -> *mut EncoreClickHouseDb {
    let mut out = std::ptr::null_mut();
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "database name") else {
            return ENCORE_ERR;
        };
        let db = rt.rt().clickhouse().database(&EncoreName::from(name));
        out = Box::into_raw(Box::new(EncoreClickHouseDb {
            db,
            handle: rt.handle().clone(),
        }));
        ENCORE_OK
    });
    out
}

/// Free a database handle. Passing NULL is a no-op.
///
/// # Safety
/// `db` must be a handle returned by [`encore_clickhouse_open`] or
/// `encore_test_clickhouse`, not already freed, and not in use by another
/// call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_clickhouse_close(db: *mut EncoreClickHouseDb) {
    if !db.is_null() {
        drop(Box::from_raw(db));
    }
}

/// Write the URL to connect to the database with as `access`'s user, for a
/// ClickHouse client of the host's own, to `*out`, an owned C string:
/// `http[s]://user:password@host:port/database`. Fails with
/// [`ENCORE_CLICKHOUSE_UNAVAILABLE`] when the runtime config has no user for
/// the access.
///
/// # Safety
/// `db` must be a valid database handle. `out` must point to a writable
/// `char*`. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_clickhouse_conn_string(
    db: *mut EncoreClickHouseDb,
    access: c_int,
    out: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(db) = db.as_ref() else {
            set_err(out_err, "encore: db must not be null");
            return ENCORE_ERR;
        };
        let Some(access) = access_of(access, out_err) else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out pointer must not be null");
            return ENCORE_ERR;
        }
        match db.db.connection_string(access) {
            Ok(url) => {
                *out = owned_cstring(url);
                ENCORE_OK
            }
            Err(err) => fail(err, std::ptr::null_mut(), out_err),
        }
    })
}

/// A new cancel handle. Free it with [`encore_clickhouse_cancel_free`], once
/// no call it was passed to is running.
#[unsafe(no_mangle)]
pub extern "C" fn encore_clickhouse_cancel_new() -> *mut EncoreClickHouseCancel {
    Box::into_raw(Box::new(EncoreClickHouseCancel {
        token: CancellationToken::new(),
    }))
}

/// Cancel the call `cancel` was passed to, as the module docs describe.
///
/// # Safety
/// `cancel` must be a handle returned by [`encore_clickhouse_cancel_new`]
/// and not freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_clickhouse_cancel(cancel: *mut EncoreClickHouseCancel) {
    if let Some(c) = cancel.as_ref() {
        c.token.cancel();
    }
}

/// Free a cancel handle. Passing NULL is a no-op.
///
/// # Safety
/// `cancel` must be a handle returned by [`encore_clickhouse_cancel_new`],
/// not already freed, and not passed to a running call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_clickhouse_cancel_free(cancel: *mut EncoreClickHouseCancel) {
    if !cancel.is_null() {
        drop(Box::from_raw(cancel));
    }
}

/// The query of a call's arguments, or `Err` with `out_err` set.
#[allow(clippy::too_many_arguments)]
unsafe fn query_of(
    sql: *const u8,
    sql_len: usize,
    params: *const u8,
    params_len: usize,
    settings: *const u8,
    settings_len: usize,
    query_id: *const c_char,
    out_err: *mut *mut c_char,
) -> Option<Query> {
    let Ok(sql) = std::str::from_utf8(bytes(sql, sql_len)) else {
        set_err(out_err, "encore: the query is not UTF-8");
        return None;
    };
    let params = match wire::params(bytes(params, params_len)) {
        Ok(params) => params,
        Err(why) => {
            set_err(out_err, format!("encore: malformed parameters: {why}"));
            return None;
        }
    };
    let settings = match wire::settings(bytes(settings, settings_len)) {
        Ok(settings) => settings,
        Err(why) => {
            set_err(out_err, format!("encore: malformed settings: {why}"));
            return None;
        }
    };
    let query_id = opt_cstr(query_id, out_err, "query id").ok()?;
    let declared = fit::declared_types(sql);
    let params = params
        .into_iter()
        .map(|(name, value)| {
            let value = match declared.get(&name).and_then(|ty| Type::parse(ty).ok()) {
                Some(ty) => fit::fit(value, &ty),
                None => value,
            };
            (name, value)
        })
        .collect();
    Some(Query {
        sql: sql.to_string(),
        params,
        settings,
        query_id: query_id.filter(|id| !id.is_empty()).map(str::to_string),
    })
}

/// Run `sql` as a query with `params` and `settings` (encoded as the module
/// docs describe) and the query id `query_id` (a C string, or NULL for one
/// the server makes), as `access`'s user: on success writes its rows to
/// `*out_rows` and its columns to `*out_columns`. Its span is a child of
/// `parent` (the 25-byte span context, or NULL), and ends once its rows
/// are read, fail, or are freed.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions. `sql`, `params` and `settings` must point
/// to their lengths' readable bytes; the out pointers must be writable, as
/// `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_clickhouse_query(
    db: *mut EncoreClickHouseDb,
    access: c_int,
    parent: *const u8,
    cancel: *mut EncoreClickHouseCancel,
    sql: *const u8,
    sql_len: usize,
    params: *const u8,
    params_len: usize,
    settings: *const u8,
    settings_len: usize,
    query_id: *const c_char,
    out_rows: *mut *mut EncoreClickHouseRows,
    out_columns: *mut EncoreBuf,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(db) = db.as_ref() else {
            set_err(out_err, "encore: db must not be null");
            return ENCORE_ERR;
        };
        if out_rows.is_null() || out_columns.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        let Some(access) = access_of(access, out_err) else {
            return ENCORE_ERR;
        };
        let Some(q) = query_of(
            sql,
            sql_len,
            params,
            params_len,
            settings,
            settings_len,
            query_id,
            out_err,
        ) else {
            return ENCORE_ERR;
        };
        let token = cancel_token(cancel);
        let cx = parent_context(parent);
        let database = db.db.clone();
        let fut = async move {
            cancellable(token, async { database.query_in(access, q, &cx).await }).await
        };
        let handle = db.handle.clone();
        complete(&db.handle, done, out_err, fut, move |res| match res {
            Ok(rows) => {
                let columns = wire::columns(rows.query_id(), rows.columns());
                let ncols = rows.columns().len();
                *out_columns = buf_from_vec(columns);
                *out_rows = Box::into_raw(Box::new(EncoreClickHouseRows {
                    rows: Some(rows),
                    ncols,
                    handle,
                }));
                ENCORE_OK
            }
            Err(err) => fail(err, out_server_err, out_err),
        })
    })
}

/// Read the next batch of rows into `*out_batch`, encoded as the module docs
/// describe. Sets `*out_done` once the last row has been read; a batch can
/// hold rows and be the last. An exception the server sent mid-stream fails
/// the call, as does a cancelled read; both close the rows.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]. The rows'
/// calls run one at a time.
///
/// # Safety
/// See module-level conventions. `rows` must be a handle returned by
/// [`encore_clickhouse_query`] and not freed; the out pointers must be
/// writable, as `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_clickhouse_rows_next(
    rows: *mut EncoreClickHouseRows,
    cancel: *mut EncoreClickHouseCancel,
    out_batch: *mut EncoreBuf,
    out_done: *mut bool,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(r) = rows.as_mut() else {
            set_err(out_err, "encore: rows must not be null");
            return ENCORE_ERR;
        };
        if out_batch.is_null() || out_done.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        *out_done = false;
        let Some(mut inner) = r.rows.take() else {
            *out_batch = buf_from_vec(0u32.to_le_bytes().to_vec());
            *out_done = true;
            return ENCORE_OK;
        };
        let token = cancel_token(cancel);
        let ncols = r.ncols;
        let fut = async move {
            let res = cancellable(token, next_batch(&mut inner, ncols)).await;
            (inner, res)
        };
        let handle = r.handle.clone();
        complete(&handle, done, out_err, fut, move |(inner, res)| {
            // The rows' calls run one at a time: nothing else has them.
            let r = &mut *rows;
            match res {
                Ok((batch, last)) => {
                    *out_batch = buf_from_vec(batch);
                    *out_done = last;
                    if last {
                        let _guard = r.handle.enter();
                        drop(inner);
                    } else {
                        r.rows = Some(inner);
                    }
                    ENCORE_OK
                }
                Err(err) => {
                    let _guard = r.handle.enter();
                    drop(inner);
                    fail(err, out_server_err, out_err)
                }
            }
        })
    })
}

/// The next batch of `rows`, encoded, and whether it is the last.
async fn next_batch(rows: &mut Rows, ncols: usize) -> Result<(Vec<u8>, bool), Error> {
    let mut batch = Vec::with_capacity(1024);
    batch.extend_from_slice(&0u32.to_le_bytes());
    let mut count = 0u32;
    let mut done = false;
    while (count as usize) < BATCH_ROWS && batch.len() < BATCH_BYTES {
        match rows.next().await? {
            Some(row) => {
                debug_assert_eq!(row.len(), ncols);
                for v in &row {
                    wire::put_value(&mut batch, v);
                }
                count += 1;
            }
            None => {
                done = true;
                break;
            }
        }
    }
    batch[..4].copy_from_slice(&count.to_le_bytes());
    Ok((batch, done))
}

/// Free rows, read to their end or not. Rows freed early close their
/// response: a read's query stops on the server. Does not block. Passing
/// NULL is a no-op.
///
/// # Safety
/// `rows` must be a handle returned by [`encore_clickhouse_query`], not
/// already freed, and not in use by another call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_clickhouse_rows_free(rows: *mut EncoreClickHouseRows) {
    if rows.is_null() {
        return;
    }
    let rows = Box::from_raw(rows);
    let _guard = rows.handle.enter();
    drop(rows.rows);
}

/// Run `sql` as a statement, discarding any rows, with `params`,
/// `settings` and `query_id` as [`encore_clickhouse_query`] takes them, and
/// write what the server reports it did to `*out_summary`, encoded as the
/// module docs describe. Its span is a child of `parent`.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// As [`encore_clickhouse_query`]; `out_summary` must be writable, as `done`
/// says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_clickhouse_exec(
    db: *mut EncoreClickHouseDb,
    access: c_int,
    parent: *const u8,
    cancel: *mut EncoreClickHouseCancel,
    sql: *const u8,
    sql_len: usize,
    params: *const u8,
    params_len: usize,
    settings: *const u8,
    settings_len: usize,
    query_id: *const c_char,
    out_summary: *mut EncoreBuf,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(db) = db.as_ref() else {
            set_err(out_err, "encore: db must not be null");
            return ENCORE_ERR;
        };
        if out_summary.is_null() {
            set_err(out_err, "encore: out_summary must not be null");
            return ENCORE_ERR;
        }
        let Some(access) = access_of(access, out_err) else {
            return ENCORE_ERR;
        };
        let Some(q) = query_of(
            sql,
            sql_len,
            params,
            params_len,
            settings,
            settings_len,
            query_id,
            out_err,
        ) else {
            return ENCORE_ERR;
        };
        let token = cancel_token(cancel);
        let cx = parent_context(parent);
        let database = db.db.clone();
        let fut = async move {
            cancellable(token, async { database.exec_in(access, q, &cx).await }).await
        };
        complete(&db.handle, done, out_err, fut, move |res| match res {
            Ok(summary) => {
                *out_summary = buf_from_vec(wire::summary(&summary));
                ENCORE_OK
            }
            Err(err) => fail(err, out_server_err, out_err),
        })
    })
}

/// Insert `rows` (encoded as the module docs' `insert`) into `table` (a C
/// string: `table` or `db.table`), with `settings` and `query_id` as
/// [`encore_clickhouse_query`] takes them, and write what the server reports
/// it did to `*out_summary`. A column a row leaves out (tag 255) gets the
/// column's default, as a `Null` does in a column that isn't `Nullable`.
/// Its span is a child of `parent`.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// As [`encore_clickhouse_exec`]; `table` must be a valid C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_clickhouse_insert(
    db: *mut EncoreClickHouseDb,
    access: c_int,
    parent: *const u8,
    cancel: *mut EncoreClickHouseCancel,
    table: *const c_char,
    rows: *const u8,
    rows_len: usize,
    settings: *const u8,
    settings_len: usize,
    query_id: *const c_char,
    out_summary: *mut EncoreBuf,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(db) = db.as_ref() else {
            set_err(out_err, "encore: db must not be null");
            return ENCORE_ERR;
        };
        if out_summary.is_null() {
            set_err(out_err, "encore: out_summary must not be null");
            return ENCORE_ERR;
        }
        let Some(access) = access_of(access, out_err) else {
            return ENCORE_ERR;
        };
        let Some(table) = cstr(table, out_err, "table name") else {
            return ENCORE_ERR;
        };
        let (columns, rows) = match wire::insert(bytes(rows, rows_len)) {
            Ok(decoded) => decoded,
            Err(why) => {
                set_err(out_err, format!("encore: malformed rows: {why}"));
                return ENCORE_ERR;
            }
        };
        let settings = match wire::settings(bytes(settings, settings_len)) {
            Ok(settings) => settings,
            Err(why) => {
                set_err(out_err, format!("encore: malformed settings: {why}"));
                return ENCORE_ERR;
            }
        };
        let Ok(query_id) = opt_cstr(query_id, out_err, "query id") else {
            return ENCORE_ERR;
        };
        let insert = crate::clickhouse::Insert {
            table: table.to_string(),
            columns,
            rows,
            settings,
            query_id: query_id.filter(|id| !id.is_empty()).map(str::to_string),
        };
        let token = cancel_token(cancel);
        let cx = parent_context(parent);
        let database = db.db.clone();
        let fut = async move {
            cancellable(token, async {
                database.insert_in(access, insert, &cx).await
            })
            .await
        };
        complete(&db.handle, done, out_err, fut, move |res| match res {
            Ok(summary) => {
                *out_summary = buf_from_vec(wire::summary(&summary));
                ENCORE_OK
            }
            Err(err) => fail(err, out_server_err, out_err),
        })
    })
}

/// Fitting parameter values to the types their query declares.
mod fit {
    use super::*;

    /// The type each `{name:Type}` placeholder of `sql` declares, as written,
    /// by name; the first one's for a name declared twice. Placeholders in
    /// string literals, quoted identifiers and comments don't count.
    pub(super) fn declared_types(sql: &str) -> HashMap<String, String> {
        let b = sql.as_bytes();
        let mut out = HashMap::new();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'\'' | b'"' | b'`' => i = skip_quoted(b, i),
                b'-' if b.get(i + 1) == Some(&b'-') => i = skip_line(b, i),
                b'#' => i = skip_line(b, i),
                b'/' if b.get(i + 1) == Some(&b'*') => i = skip_block_comment(b, i),
                b'{' => match placeholder(sql, i) {
                    Some((name, ty, end)) => {
                        out.entry(name).or_insert(ty);
                        i = end;
                    }
                    None => i += 1,
                },
                _ => i += 1,
            }
        }
        out
    }

    /// The end of the quoted text starting at `start`, past its closing
    /// quote; a backslash escapes the next byte, and a doubled quote is one.
    fn skip_quoted(b: &[u8], start: usize) -> usize {
        let q = b[start];
        let mut i = start + 1;
        while i < b.len() {
            match b[i] {
                b'\\' => i += 2,
                c if c == q => {
                    if b.get(i + 1) == Some(&q) {
                        i += 2;
                    } else {
                        return i + 1;
                    }
                }
                _ => i += 1,
            }
        }
        b.len()
    }

    fn skip_line(b: &[u8], start: usize) -> usize {
        b[start..]
            .iter()
            .position(|&c| c == b'\n')
            .map_or(b.len(), |p| start + p + 1)
    }

    /// ClickHouse's block comments nest.
    fn skip_block_comment(b: &[u8], start: usize) -> usize {
        let mut depth = 0;
        let mut i = start;
        while i + 1 < b.len() {
            if b[i] == b'/' && b[i + 1] == b'*' {
                depth += 1;
                i += 2;
            } else if b[i] == b'*' && b[i + 1] == b'/' {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return i;
                }
            } else {
                i += 1;
            }
        }
        b.len()
    }

    /// The placeholder `{name:Type}` starting at `start`: its name, its type
    /// and the index past it.
    fn placeholder(sql: &str, start: usize) -> Option<(String, String, usize)> {
        let b = sql.as_bytes();
        let ws = |mut i: usize| {
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            i
        };
        let mut i = ws(start + 1);
        let name_start = i;
        if !b
            .get(i)
            .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        {
            return None;
        }
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        let name = &sql[name_start..i];
        i = ws(i);
        if b.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        let ty_start = i;
        let mut depth = 0i32;
        while i < b.len() {
            match b[i] {
                b'\'' | b'"' | b'`' => {
                    i = skip_quoted(b, i);
                    continue;
                }
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'{' => return None,
                b'}' if depth == 0 => {
                    let ty = sql[ty_start..i].trim();
                    if ty.is_empty() {
                        return None;
                    }
                    return Some((name.to_string(), ty.to_string(), i + 1));
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    /// `v` made to fit `ty` where its text form wouldn't parse as it, as the
    /// module docs describe; otherwise `v`.
    pub(super) fn fit(v: Value, ty: &Type) -> Value {
        match (v, ty) {
            (v, Type::Nullable(inner)) => fit(v, inner),
            (
                v @ (Value::DateTime { .. } | Value::DateTime64 { .. }),
                Type::Date | Type::Date32,
            ) => match v.epoch() {
                Some((secs, _)) => match i32::try_from(secs.div_euclid(86_400)) {
                    Ok(days) => Value::Date(days),
                    Err(_) => v,
                },
                None => v,
            },
            (v @ Value::DateTime64 { .. }, Type::DateTime(tz)) => match v.epoch() {
                Some((secs, _)) => Value::DateTime {
                    secs,
                    tz: tz.clone(),
                },
                None => v,
            },
            (Value::Array(items), Type::Array(elem)) => {
                Value::Array(items.into_iter().map(|v| fit(v, elem)).collect())
            }
            (Value::Array(items) | Value::Tuple(items), Type::Tuple(elems))
                if items.len() == elems.len() =>
            {
                Value::Tuple(
                    items
                        .into_iter()
                        .zip(elems)
                        .map(|(v, (_, t))| fit(v, t))
                        .collect(),
                )
            }
            (Value::Map(entries), Type::Map(k, vt)) => Value::Map(
                entries
                    .into_iter()
                    .map(|(key, val)| (fit(key, k), fit(val, vt)))
                    .collect(),
            ),
            (v, _) => v,
        }
    }
}

/// The encodings of the module docs.
mod wire {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::Arc;

    use uuid::Uuid;

    use crate::clickhouse::{Column, Summary, Value};

    /// How deep arrays, tuples and maps may nest in what a host sends.
    const MAX_DEPTH: usize = 64;

    pub(super) fn put_str(out: &mut Vec<u8>, s: &[u8]) {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
        out.extend_from_slice(s);
    }

    fn put_tz(out: &mut Vec<u8>, tz: &Option<Arc<str>>) {
        put_str(out, tz.as_deref().unwrap_or("").as_bytes());
    }

    pub(super) fn put_value(out: &mut Vec<u8>, v: &Value) {
        match v {
            Value::Null => out.push(0),
            Value::Bool(b) => out.extend_from_slice(&[1, u8::from(*b)]),
            Value::Int(i) => {
                out.push(2);
                out.extend_from_slice(&i.to_le_bytes());
            }
            Value::UInt(i) => {
                out.push(3);
                out.extend_from_slice(&i.to_le_bytes());
            }
            Value::Int128(i) => {
                out.push(4);
                out.extend_from_slice(&i.to_le_bytes());
            }
            Value::UInt128(i) => {
                out.push(5);
                out.extend_from_slice(&i.to_le_bytes());
            }
            Value::BigInt(s) => {
                out.push(6);
                put_str(out, s.as_bytes());
            }
            Value::Float32(f) => {
                out.push(7);
                out.extend_from_slice(&f.to_le_bytes());
            }
            Value::Float64(f) => {
                out.push(8);
                out.extend_from_slice(&f.to_le_bytes());
            }
            Value::Decimal(s) => {
                out.push(9);
                put_str(out, s.as_bytes());
            }
            Value::String(b) => {
                out.push(10);
                put_str(out, b);
            }
            Value::Uuid(u) => {
                out.push(11);
                out.extend_from_slice(u.as_bytes());
            }
            Value::Date(d) => {
                out.push(12);
                out.extend_from_slice(&d.to_le_bytes());
            }
            Value::DateTime { secs, tz } => {
                out.push(13);
                out.extend_from_slice(&secs.to_le_bytes());
                put_tz(out, tz);
            }
            Value::DateTime64 {
                ticks,
                precision,
                tz,
            } => {
                out.push(14);
                out.extend_from_slice(&ticks.to_le_bytes());
                out.push(*precision);
                put_tz(out, tz);
            }
            Value::Time(s) => {
                out.push(15);
                out.extend_from_slice(&s.to_le_bytes());
            }
            Value::Time64 { ticks, precision } => {
                out.push(16);
                out.extend_from_slice(&ticks.to_le_bytes());
                out.push(*precision);
            }
            Value::Enum(s) => {
                out.push(17);
                put_str(out, s.as_bytes());
            }
            Value::Ipv4(ip) => {
                out.push(18);
                out.extend_from_slice(&ip.octets());
            }
            Value::Ipv6(ip) => {
                out.push(19);
                out.extend_from_slice(&ip.octets());
            }
            Value::Array(items) | Value::Tuple(items) => {
                out.push(if matches!(v, Value::Array(_)) { 20 } else { 21 });
                out.extend_from_slice(&(items.len() as u32).to_le_bytes());
                for item in items {
                    put_value(out, item);
                }
            }
            Value::Map(entries) => {
                out.push(22);
                out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
                for (k, v) in entries {
                    put_value(out, k);
                    put_value(out, v);
                }
            }
            Value::Json(s) => {
                out.push(23);
                put_str(out, s.as_bytes());
            }
        }
    }

    pub(super) fn columns(query_id: &str, columns: &[Column]) -> Vec<u8> {
        let mut out = Vec::new();
        put_str(&mut out, query_id.as_bytes());
        out.extend_from_slice(&(columns.len() as u32).to_le_bytes());
        for c in columns {
            put_str(&mut out, c.name.as_bytes());
            put_str(&mut out, c.type_name.as_bytes());
        }
        out
    }

    pub(super) fn summary(s: &Summary) -> Vec<u8> {
        let mut out = Vec::new();
        put_str(&mut out, s.query_id.as_bytes());
        for n in [
            s.read_rows,
            s.read_bytes,
            s.written_rows,
            s.written_bytes,
            s.result_rows,
            s.elapsed_ns,
        ] {
            out.extend_from_slice(&n.to_le_bytes());
        }
        out
    }

    pub(super) fn server_error(code: i32, name: &str) -> Vec<u8> {
        let mut out = code.to_le_bytes().to_vec();
        put_str(&mut out, name.as_bytes());
        out
    }

    /// A reader of what a host encoded.
    pub(super) struct Reader<'a> {
        b: &'a [u8],
    }

    impl<'a> Reader<'a> {
        pub(super) fn new(b: &'a [u8]) -> Self {
            Reader { b }
        }

        fn take<const N: usize>(&mut self) -> Result<[u8; N], String> {
            let (head, rest) = self
                .b
                .split_first_chunk::<N>()
                .ok_or_else(|| "it ends early".to_string())?;
            self.b = rest;
            Ok(*head)
        }

        fn u8(&mut self) -> Result<u8, String> {
            Ok(self.take::<1>()?[0])
        }

        pub(super) fn u32(&mut self) -> Result<u32, String> {
            Ok(u32::from_le_bytes(self.take()?))
        }

        fn bytes(&mut self) -> Result<&'a [u8], String> {
            let len = self.u32()? as usize;
            if self.b.len() < len {
                return Err("it ends early".into());
            }
            let (head, rest) = self.b.split_at(len);
            self.b = rest;
            Ok(head)
        }

        pub(super) fn str(&mut self) -> Result<String, String> {
            String::from_utf8(self.bytes()?.to_vec()).map_err(|_| "a string is not UTF-8".into())
        }

        fn tz(&mut self) -> Result<Option<Arc<str>>, String> {
            let tz = self.str()?;
            Ok((!tz.is_empty()).then(|| Arc::from(tz)))
        }

        /// A count of items, each at least `min` bytes: one larger than what
        /// is left can't be right, and mustn't size an allocation.
        fn count(&mut self, min: usize) -> Result<usize, String> {
            let n = self.u32()? as usize;
            if n.saturating_mul(min) > self.b.len() {
                return Err("a count is larger than what follows".into());
            }
            Ok(n)
        }

        pub(super) fn value(&mut self) -> Result<Value, String> {
            self.value_at(0)
        }

        /// An inserted row's value, or none for the tag of a column the row
        /// leaves out.
        pub(super) fn cell(&mut self) -> Result<Option<Value>, String> {
            if self.b.first() == Some(&ABSENT) {
                self.u8()?;
                return Ok(None);
            }
            self.value().map(Some)
        }

        fn value_at(&mut self, depth: usize) -> Result<Value, String> {
            if depth > MAX_DEPTH {
                return Err(format!("values nest deeper than {MAX_DEPTH}"));
            }
            Ok(match self.u8()? {
                0 => Value::Null,
                1 => Value::Bool(self.u8()? != 0),
                2 => Value::Int(i64::from_le_bytes(self.take()?)),
                3 => Value::UInt(u64::from_le_bytes(self.take()?)),
                4 => Value::Int128(i128::from_le_bytes(self.take()?)),
                5 => Value::UInt128(u128::from_le_bytes(self.take()?)),
                6 => Value::BigInt(self.str()?),
                7 => Value::Float32(f32::from_le_bytes(self.take()?)),
                8 => Value::Float64(f64::from_le_bytes(self.take()?)),
                9 => Value::Decimal(self.str()?),
                10 => Value::String(self.bytes()?.to_vec()),
                11 => Value::Uuid(Uuid::from_bytes(self.take()?)),
                12 => Value::Date(i32::from_le_bytes(self.take()?)),
                13 => Value::DateTime {
                    secs: i64::from_le_bytes(self.take()?),
                    tz: self.tz()?,
                },
                14 => Value::DateTime64 {
                    ticks: i64::from_le_bytes(self.take()?),
                    precision: self.u8()?,
                    tz: self.tz()?,
                },
                15 => Value::Time(i64::from_le_bytes(self.take()?)),
                16 => Value::Time64 {
                    ticks: i64::from_le_bytes(self.take()?),
                    precision: self.u8()?,
                },
                17 => Value::Enum(self.str()?),
                18 => Value::Ipv4(Ipv4Addr::from(self.take::<4>()?)),
                19 => Value::Ipv6(Ipv6Addr::from(self.take::<16>()?)),
                tag @ (20 | 21) => {
                    let n = self.count(1)?;
                    let mut items = Vec::with_capacity(n);
                    for _ in 0..n {
                        items.push(self.value_at(depth + 1)?);
                    }
                    if tag == 20 {
                        Value::Array(items)
                    } else {
                        Value::Tuple(items)
                    }
                }
                22 => {
                    let n = self.count(2)?;
                    let mut entries = Vec::with_capacity(n);
                    for _ in 0..n {
                        let k = self.value_at(depth + 1)?;
                        let v = self.value_at(depth + 1)?;
                        entries.push((k, v));
                    }
                    Value::Map(entries)
                }
                23 => Value::Json(self.str()?),
                tag => return Err(format!("unknown value tag {tag}")),
            })
        }

        pub(super) fn end(&self) -> Result<(), String> {
            if self.b.is_empty() {
                Ok(())
            } else {
                Err("bytes follow its end".into())
            }
        }
    }

    pub(super) fn params(b: &[u8]) -> Result<Vec<(String, Value)>, String> {
        if b.is_empty() {
            return Ok(Vec::new());
        }
        let mut r = Reader::new(b);
        let n = r.count(5)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let name = r.str()?;
            if name.is_empty() {
                return Err("a parameter has no name".into());
            }
            out.push((name, r.value()?));
        }
        r.end()?;
        Ok(out)
    }

    pub(super) fn settings(b: &[u8]) -> Result<Vec<(String, String)>, String> {
        if b.is_empty() {
            return Ok(Vec::new());
        }
        let mut r = Reader::new(b);
        let n = r.count(8)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push((r.str()?, r.str()?));
        }
        r.end()?;
        Ok(out)
    }

    /// The tag of a column an inserted row leaves out.
    const ABSENT: u8 = 255;

    pub(super) fn insert(b: &[u8]) -> Result<(Vec<String>, crate::clickhouse::InsertRows), String> {
        let mut r = Reader::new(b);
        let ncols = r.count(4)?;
        let mut columns = Vec::with_capacity(ncols);
        for _ in 0..ncols {
            columns.push(r.str()?);
        }
        let nrows = r.count(ncols.max(1))?;
        let mut rows = Vec::with_capacity(nrows);
        for _ in 0..nrows {
            let mut row = Vec::with_capacity(ncols);
            for _ in 0..ncols {
                row.push(r.cell()?);
            }
            rows.push(row);
        }
        r.end()?;
        Ok((columns, rows))
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use uuid::Uuid;

    use super::*;
    use crate::clickhouse::Summary;

    fn every_kind() -> Vec<Value> {
        vec![
            Value::Null,
            Value::Bool(true),
            Value::Int(-42),
            Value::UInt(u64::MAX),
            Value::Int128(i128::MIN),
            Value::UInt128(u128::MAX),
            Value::BigInt("-123456789012345678901234567890".into()),
            Value::Float32(1.5),
            Value::Float64(-2.25),
            Value::Decimal("12.30".into()),
            Value::String(vec![0, 0xff, b'a']),
            Value::Uuid(Uuid::parse_str("6ba7b810-9dad-11d1-80b4-00c04fd430c8").unwrap()),
            Value::Date(-1),
            Value::DateTime {
                secs: 1_700_000_000,
                tz: None,
            },
            Value::DateTime64 {
                ticks: 1_700_000_000_123,
                precision: 3,
                tz: Some(Arc::from("Europe/Stockholm")),
            },
            Value::Time(-3600),
            Value::Time64 {
                ticks: 1_500,
                precision: 3,
            },
            Value::Enum("happy".into()),
            Value::Ipv4(Ipv4Addr::new(10, 0, 0, 1)),
            Value::Ipv6(Ipv6Addr::LOCALHOST),
            Value::Array(vec![Value::Int(1), Value::Null]),
            Value::Tuple(vec![Value::from("a"), Value::Bool(false)]),
            Value::Map(vec![(Value::from("k"), Value::Array(vec![]))]),
            Value::Json(r#"{"a":1}"#.into()),
        ]
    }

    #[test]
    fn values_round_trip() {
        for v in every_kind() {
            let mut b = Vec::new();
            wire::put_value(&mut b, &v);
            let mut r = wire::Reader::new(&b);
            assert_eq!(r.value().unwrap(), v);
            r.end().unwrap();
        }
    }

    #[test]
    fn values_encode_as_documented() {
        let mut b = Vec::new();
        wire::put_value(&mut b, &Value::Int(-2));
        assert_eq!(b, [&[2u8][..], &(-2i64).to_le_bytes()].concat());

        let mut b = Vec::new();
        wire::put_value(
            &mut b,
            &Value::DateTime64 {
                ticks: 5,
                precision: 6,
                tz: Some(Arc::from("UTC")),
            },
        );
        let want = [
            &[14u8][..],
            &5i64.to_le_bytes(),
            &[6],
            &3u32.to_le_bytes(),
            b"UTC",
        ]
        .concat();
        assert_eq!(b, want);

        let mut b = Vec::new();
        wire::put_value(&mut b, &Value::Array(vec![Value::Bool(true)]));
        assert_eq!(b, [&[20u8][..], &1u32.to_le_bytes(), &[1, 1]].concat());
    }

    fn encode_params(params: &[(&str, Value)]) -> Vec<u8> {
        let mut b = (params.len() as u32).to_le_bytes().to_vec();
        for (name, v) in params {
            wire::put_str(&mut b, name.as_bytes());
            wire::put_value(&mut b, v);
        }
        b
    }

    #[test]
    fn params_and_settings_decode() {
        let b = encode_params(&[("id", Value::Int(5)), ("name", Value::from("x"))]);
        let params = wire::params(&b).unwrap();
        assert_eq!(params[0], ("id".to_string(), Value::Int(5)));
        assert_eq!(params[1], ("name".to_string(), Value::from("x")));
        assert!(wire::params(&[]).unwrap().is_empty());

        let mut b = 1u32.to_le_bytes().to_vec();
        wire::put_str(&mut b, b"max_threads");
        wire::put_str(&mut b, b"2");
        assert_eq!(
            wire::settings(&b).unwrap(),
            vec![("max_threads".to_string(), "2".to_string())]
        );
        assert!(wire::settings(&[]).unwrap().is_empty());
    }

    #[test]
    fn insert_rows_decode() {
        let mut b = 2u32.to_le_bytes().to_vec();
        wire::put_str(&mut b, b"id");
        wire::put_str(&mut b, b"name");
        b.extend(2u32.to_le_bytes());
        for (id, name) in [(1, "a"), (2, "b")] {
            wire::put_value(&mut b, &Value::Int(id));
            wire::put_value(&mut b, &Value::from(name));
        }
        b.push(255);
        let (columns, rows) = wire::insert(&b[..b.len() - 1]).unwrap();
        assert_eq!(columns, ["id", "name"]);
        assert_eq!(rows[1], vec![Some(Value::Int(2)), Some(Value::from("b"))]);
        // A row that leaves a column out.
        let mut b = 1u32.to_le_bytes().to_vec();
        wire::put_str(&mut b, b"id");
        b.extend(1u32.to_le_bytes());
        b.push(255);
        let (_, rows) = wire::insert(&b).unwrap();
        assert_eq!(rows, vec![vec![None]]);
    }

    #[test]
    fn malformed_encodings_are_rejected() {
        let mut trailing = encode_params(&[("id", Value::Int(5))]);
        trailing.push(0);
        let mut bad_tag = 1u32.to_le_bytes().to_vec();
        wire::put_str(&mut bad_tag, b"id");
        bad_tag.push(99);
        let mut unnamed = 1u32.to_le_bytes().to_vec();
        wire::put_str(&mut unnamed, b"");
        unnamed.push(0);
        let huge = u32::MAX.to_le_bytes().to_vec();
        let mut short = encode_params(&[("id", Value::Int(5))]);
        short.truncate(short.len() - 1);
        for b in [&trailing, &bad_tag, &unnamed, &huge, &short] {
            assert!(wire::params(b).is_err(), "{b:?}");
        }

        // Nesting deeper than allowed.
        let mut deep = Vec::new();
        for _ in 0..100 {
            deep.push(20);
            deep.extend(1u32.to_le_bytes());
        }
        deep.push(0);
        assert!(wire::Reader::new(&deep).value().is_err());

        // A row short of a value.
        let mut b = 1u32.to_le_bytes().to_vec();
        wire::put_str(&mut b, b"id");
        b.extend(1u32.to_le_bytes());
        assert!(wire::insert(&b).is_err());
    }

    #[test]
    fn rows_and_columns_encode() {
        let cols = vec![encore_clickhouse::Column {
            name: "n".into(),
            type_name: "UInt8".into(),
            ty: Type::UInt8,
        }];
        let b = wire::columns("q1", &cols);
        let mut r = wire::Reader::new(&b);
        assert_eq!(r.str().unwrap(), "q1");
        assert_eq!(r.u32().unwrap(), 1);
        assert_eq!(r.str().unwrap(), "n");
        assert_eq!(r.str().unwrap(), "UInt8");
        r.end().unwrap();

        let s = Summary {
            query_id: "q".into(),
            written_rows: 3,
            ..Default::default()
        };
        let b = wire::summary(&s);
        assert_eq!(b.len(), 4 + 1 + 6 * 8);
        assert_eq!(&b[5 + 16..5 + 24], &3u64.to_le_bytes());

        let b = wire::server_error(60, "UNKNOWN_TABLE");
        assert_eq!(&b[..4], &60i32.to_le_bytes());
    }

    #[test]
    fn declared_types_are_found() {
        let sql = "SELECT {a:UInt8}, { b : DateTime64(3, 'UTC') }, '{c:Date}' -- {d:Date}\n\
                   /* {e:Date} /* nested */ {f:Date} */ {g:Map(String, Array(Date))}, {a:String}, \
                   `{h:Date}`, {not a placeholder}, {i:Tuple(x Date, y String)}";
        let types = fit::declared_types(sql);
        assert_eq!(types["a"], "UInt8");
        assert_eq!(types["b"], "DateTime64(3, 'UTC')");
        assert_eq!(types["g"], "Map(String, Array(Date))");
        assert_eq!(types["i"], "Tuple(x Date, y String)");
        for missing in ["c", "d", "e", "f", "h"] {
            assert!(!types.contains_key(missing), "{missing}");
        }
    }

    #[test]
    fn timestamps_fit_date_and_datetime_parameters() {
        // 2023-11-14 22:13:20.123456 UTC.
        let at = Value::timestamp_micros(1_700_000_000_123_456);
        let ty = |s: &str| Type::parse(s).unwrap();
        assert_eq!(fit::fit(at.clone(), &ty("Date")), Value::Date(19675));
        assert_eq!(
            fit::fit(at.clone(), &ty("Nullable(Date32)")),
            Value::Date(19675)
        );
        assert_eq!(
            fit::fit(at.clone(), &ty("DateTime('UTC')")),
            Value::DateTime {
                secs: 1_700_000_000,
                tz: Some(Arc::from("UTC"))
            }
        );
        assert_eq!(fit::fit(at.clone(), &ty("DateTime64(3)")), at);
        assert_eq!(
            fit::fit(Value::Array(vec![at.clone()]), &ty("Array(Date)")),
            Value::Array(vec![Value::Date(19675)])
        );
        assert_eq!(
            fit::fit(
                Value::Array(vec![at.clone(), Value::from("x")]),
                &ty("Tuple(Date, String)")
            ),
            Value::Tuple(vec![Value::Date(19675), Value::from("x")])
        );
        assert_eq!(
            fit::fit(
                Value::Map(vec![(Value::from("k"), at.clone())]),
                &ty("Map(String, Date)")
            ),
            Value::Map(vec![(Value::from("k"), Value::Date(19675))])
        );
        // Before 1970, the day is the one the instant falls on.
        assert_eq!(
            fit::fit(Value::timestamp_micros(-1), &ty("Date32")),
            Value::Date(-1)
        );
        assert_eq!(fit::fit(Value::Int(5), &ty("Date")), Value::Int(5));
    }
}
