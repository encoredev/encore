//! Redis: a client per database, and any command run on it.
//!
//! A [`EncoreCacheClient`] is a connection-pooled client for one Redis
//! database. Obtain it once with [`encore_cache_client`] and reuse it for many
//! commands; release it with [`encore_cache_client_free`].
//!
//! # Commands and replies
//!
//! A command crosses the boundary encoded, which is what lets one function run
//! any of them: the caller says which of its arguments are keys, and the
//! database's key prefix is applied to those (see [`crate::cache::Command`]).
//! Replies come back encoded the same way. The encodings are
//! [`crate::cache::wire`]'s.
//!
//! A command that changes its connection's state, which would go back to the
//! pool with it, or which databases it reaches, is refused with [`ENCORE_ERR`], whose message says what to
//! use instead:
//!
//! - `WATCH` and `UNWATCH` have calls of their own, on a connection, and a
//!   transaction (`MULTI`, `EXEC`, `DISCARD`) is a batch run as one.
//! - `SUBSCRIBE` and `PSUBSCRIBE` are [`encore_cache_subscribe`], and
//!   `UNSUBSCRIBE` and `PUNSUBSCRIBE` closing the subscription it returns.
//! - `QUIT` is releasing the connection.
//! - `SELECT`, `SWAPDB`, `HELLO`, `AUTH`, `RESET`, `MONITOR`, `SSUBSCRIBE`,
//!   `SUNSUBSCRIBE`, `READONLY` and `READWRITE` are not supported: a client is
//!   for one database, on the protocol and credentials its configuration
//!   gives.
//! - Nor is a `CLIENT` subcommand that changes the connection: `REPLY`,
//!   `SETNAME`, `SETINFO`, `TRACKING`, `CACHING`, `NO-EVICT` and `NO-TOUCH`.
//!   The others, which read about connections (`CLIENT LIST`) or act on the
//!   server (`CLIENT KILL`), run.
//!
//! A command the app names itself, encoded with the raw flag, is checked
//! against Redis's command table instead, as [`Command::raw`] describes, and
//! refused with [`ENCORE_REDIS_REFUSED`].
//!
//! # Read handles
//!
//! [`encore_cache_client_access`] makes, from a database's client, the one a
//! handle that only reads runs on: on the database's read-only pool where its
//! runtime config has one, and otherwise on the client's own pool, on the
//! primary. Either way it refuses every command that writes with
//! [`ENCORE_REDIS_REFUSED`], as [`crate::cache::Client::with_access`]
//! describes.
//!
//! # Blocking commands
//!
//! A command that blocks its connection (`BLPOP`, or `XREAD` with `BLOCK`)
//! runs on a connection of its own, with no response timeout, and is refused
//! in a batch or on a connection with [`ENCORE_REDIS_REFUSED`]. Pass
//! [`encore_cache_execute`] a cancel handle to end the wait from another
//! thread: the call then returns [`ENCORE_REDIS_CANCELED`] and the connection
//! is dropped, which ends the blocked client on the server.
//!
//! # Errors
//!
//! A command the server rejects returns [`ENCORE_REDIS_ERROR_REPLY`], with its
//! message as Redis spells it in `out_err`: that is a reply, which the caller
//! may well expect (`NOSCRIPT`), rather than a failure to reach the server,
//! which is [`ENCORE_ERR`]. In a batch run with `execute_each`, each command's
//! error is its own reply instead.

use std::ffi::{c_char, c_int};
use std::sync::Arc;

use bb8_redis::redis::Value;
use opentelemetry::trace::FutureExt as _;
use tokio_util::sync::CancellationToken;

use super::abi::*;
use super::telemetry::parent_context;
use crate::cache::{self, Client, Command, wire};
use crate::names::EncoreName;

/// The server rejected the command: `out_err` holds its message.
pub const ENCORE_REDIS_ERROR_REPLY: c_int = 1;
/// A transaction did not run, because a key the connection watched changed.
pub const ENCORE_REDIS_ABORTED: c_int = 2;
/// The subscription is closed: there are no more messages.
pub const ENCORE_REDIS_CLOSED: c_int = 3;
/// The command was refused before it was sent: `out_err` says why. See
/// [`Command::raw`], and the module docs on blocking commands.
pub const ENCORE_REDIS_REFUSED: c_int = 4;
/// The call's cancel handle was cancelled before the command's reply came.
pub const ENCORE_REDIS_CANCELED: c_int = 5;

/// Opaque handle that cancels the [`encore_cache_execute`] it is passed to.
/// Safe to cancel from any thread while that call runs.
pub struct EncoreCacheCancel {
    token: CancellationToken,
}

/// A new cancel handle. Free it with [`encore_cache_cancel_free`].
#[unsafe(no_mangle)]
pub extern "C" fn encore_cache_cancel_new() -> *mut EncoreCacheCancel {
    Box::into_raw(Box::new(EncoreCacheCancel {
        token: CancellationToken::new(),
    }))
}

/// Cancel the call `cancel` was passed to, as the module docs describe.
///
/// # Safety
/// `cancel` must be a handle returned by [`encore_cache_cancel_new`] and not
/// freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_cancel(cancel: *mut EncoreCacheCancel) {
    if let Some(c) = cancel.as_ref() {
        c.token.cancel();
    }
}

/// Free a cancel handle. Passing NULL is a no-op.
///
/// # Safety
/// `cancel` must be a handle returned by [`encore_cache_cancel_new`], not
/// already freed, and not passed to a running call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_cancel_free(cancel: *mut EncoreCacheCancel) {
    if !cancel.is_null() {
        drop(Box::from_raw(cancel));
    }
}

/// Opaque handle to a connection-pooled client for one Redis database.
pub struct EncoreCacheClient {
    pub(super) client: Arc<Client>,
    pub(super) handle: tokio::runtime::Handle,
}

/// Opaque handle to a connection taken out of a client's pool, for what must
/// run on one connection: watching keys, then a transaction that depends on
/// them. Not for concurrent use: its commands run one at a time.
pub struct EncoreCacheConn {
    conn: Arc<tokio::sync::Mutex<cache::Connection>>,
    handle: tokio::runtime::Handle,
}

/// Opaque handle to an open subscription, on a connection of its own.
pub struct EncoreCacheSubscription {
    sub: Arc<tokio::sync::Mutex<cache::Subscription>>,
    /// Set by [`encore_cache_subscription_close`], which a waiting
    /// [`encore_cache_subscription_next`] returns on.
    closed: tokio::sync::watch::Sender<bool>,
    handle: tokio::runtime::Handle,
}

/// Open a connection-pooled client for the named Redis database.
///
/// The returned handle is reusable and thread-safe; release it with
/// [`encore_cache_client_free`]. On failure returns NULL and sets `out_err`.
///
/// # Safety
/// `rt` must be a valid runtime handle. `cluster` must be a valid C string.
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_client(
    rt: *mut EncoreRuntime,
    cluster: *const c_char,
    out_err: *mut *mut c_char,
) -> *mut EncoreCacheClient {
    let Some(rt) = runtime_ref(rt, out_err) else {
        return std::ptr::null_mut();
    };
    let Some(cluster) = cstr(cluster, out_err, "cluster name") else {
        return std::ptr::null_mut();
    };
    let cluster = rt.rt().cache().cluster(&EncoreName::from(cluster));
    match cluster.client() {
        Ok(client) => Box::into_raw(Box::new(EncoreCacheClient {
            client: Arc::new(client),
            handle: rt.handle().clone(),
        })),
        Err(err) => {
            set_err(
                out_err,
                format!("encore: failed to open cache client: {err:#}"),
            );
            std::ptr::null_mut()
        }
    }
}

/// A client for a handle that reads and writes: the database's own.
pub const ENCORE_REDIS_ACCESS_READ_WRITE: c_int = 0;
/// For a handle that only reads, from a read replica if the database has a
/// read-only pool on one.
pub const ENCORE_REDIS_ACCESS_READ: c_int = 1;
/// For a handle that only reads, from the primary.
pub const ENCORE_REDIS_ACCESS_READ_PRIMARY: c_int = 2;

/// The client a handle with `access` (an `ENCORE_REDIS_ACCESS_*` constant)
/// runs its commands on, made from `client`, the database's own: see the
/// module docs. A new handle, freed with [`encore_cache_client_free`] on its
/// own; it shares `client`'s pool, or the database's read-only pool. On
/// failure returns NULL and sets `out_err`.
///
/// # Safety
/// `client` must be a valid client handle. `out_err` must be NULL or point to
/// a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_client_access(
    client: *mut EncoreCacheClient,
    access: c_int,
    out_err: *mut *mut c_char,
) -> *mut EncoreCacheClient {
    let Some(client) = client.as_ref() else {
        set_err(out_err, "encore: client handle must not be null");
        return std::ptr::null_mut();
    };
    let access = match access {
        ENCORE_REDIS_ACCESS_READ_WRITE => cache::Access::ReadWrite,
        ENCORE_REDIS_ACCESS_READ => cache::Access::Read,
        ENCORE_REDIS_ACCESS_READ_PRIMARY => cache::Access::ReadPrimary,
        _ => {
            set_err(out_err, format!("encore: unknown access {access}"));
            return std::ptr::null_mut();
        }
    };
    match client.client.with_access(access) {
        Ok(reader) => Box::into_raw(Box::new(EncoreCacheClient {
            client: Arc::new(reader),
            handle: client.handle.clone(),
        })),
        Err(err) => {
            set_err(
                out_err,
                format!("encore: failed to open cache client: {err:#}"),
            );
            std::ptr::null_mut()
        }
    }
}

/// Free a cache client handle. Passing NULL is a no-op.
///
/// # Safety
/// `client` must be a handle returned by [`encore_cache_client`] and not
/// already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_client_free(client: *mut EncoreCacheClient) {
    if !client.is_null() {
        drop(Box::from_raw(client));
    }
}

/// The prefix every key of the database is stored under, or NULL if it has
/// none. Free it with [`encore_string_free`].
///
/// # Safety
/// `client` must be a valid client handle, or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_key_prefix(client: *mut EncoreCacheClient) -> *mut c_char {
    match client.as_ref().and_then(|c| c.client.key_prefix()) {
        Some(prefix) => owned_cstring(prefix),
        None => std::ptr::null_mut(),
    }
}

/// The URL a client other than this one connects to the database with. It
/// connects past the key prefix. Free it with [`encore_string_free`]; NULL
/// with `out_err` set on failure.
///
/// # Safety
/// See module-level conventions.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_connection_url(
    client: *mut EncoreCacheClient,
    out_err: *mut *mut c_char,
) -> *mut c_char {
    match client_ref(client, out_err) {
        Some(c) => owned_cstring(c.client.connection_url()),
        None => std::ptr::null_mut(),
    }
}

/// Run one command, encoded as the module docs describe, and write its reply
/// to `out_reply`. Pass NULL for `out_reply` to discard the reply.
///
/// `cancel`, a cancel handle or NULL, ends the call with
/// [`ENCORE_REDIS_CANCELED`] once cancelled: for a command that blocks.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the
/// out pointers must then be writable as it says.
///
/// # Safety
/// See module-level conventions. `cmd` must point to `cmd_len` readable bytes,
/// `cancel` must be NULL or a live cancel handle, and `out_reply` must be NULL
/// or point to a writable [`EncoreBuf`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_execute(
    client: *mut EncoreCacheClient,
    parent: *const u8,
    cmd: *const u8,
    cmd_len: usize,
    cancel: *mut EncoreCacheCancel,
    out_reply: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(c) = client_ref(client, out_err) else {
            return ENCORE_ERR;
        };
        let Some(command) = decode(bytes(cmd, cmd_len), wire::decode_command, out_err) else {
            return ENCORE_ERR;
        };
        if !runnable(std::slice::from_ref(&command), out_err) {
            return ENCORE_ERR;
        }
        let cl = c.client.clone();
        let cx = parent_context(parent);
        let token = cancel.as_ref().map(|c| c.token.clone());
        let fut = async move {
            let Some(token) = token else {
                return Some(cl.execute(&command).await);
            };
            // Dropping the call drops the connection a blocking command
            // has to itself.
            tokio::select! {
                biased;
                () = token.cancelled() => None,
                res = cl.execute(&command) => Some(res),
            }
        }
        .with_context(cx);
        complete(&c.handle, done, out_err, fut, move |res| match res {
            Some(res) => reply(res, out_reply, out_err),
            None => {
                set_err(out_err, "encore: canceled");
                ENCORE_REDIS_CANCELED
            }
        })
    })
}

/// Run a batch of commands in one round trip — as a transaction
/// (`MULTI`/`EXEC`) if `atomic` — and write their replies to `out_reply`, as
/// one array. A command the server rejects fails alone: its reply is the
/// error. Pass NULL for `out_reply` to discard the replies.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the
/// out pointers must then be writable as it says.
///
/// # Safety
/// See module-level conventions. `batch` must point to `batch_len` readable
/// bytes, and `out_reply` must be NULL or point to a writable [`EncoreBuf`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_execute_each(
    client: *mut EncoreCacheClient,
    parent: *const u8,
    batch: *const u8,
    batch_len: usize,
    atomic: bool,
    out_reply: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(c) = client_ref(client, out_err) else {
            return ENCORE_ERR;
        };
        let Some(commands) = decode(bytes(batch, batch_len), wire::decode_batch, out_err) else {
            return ENCORE_ERR;
        };
        if !runnable(&commands, out_err) {
            return ENCORE_ERR;
        }
        let cl = c.client.clone();
        let cx = parent_context(parent);
        let fut = async move { cl.execute_each(&commands, atomic).await }.with_context(cx);
        complete(&c.handle, done, out_err, fut, move |res| {
            reply(res.map(Value::Array), out_reply, out_err)
        })
    })
}

/// Take a connection out of the client's pool, writing it to `*out_conn`.
/// Return it with [`encore_cache_conn_free`].
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions. `out_conn` must be writable, as `done`
/// says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_acquire(
    client: *mut EncoreCacheClient,
    parent: *const u8,
    out_conn: *mut *mut EncoreCacheConn,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(c) = client_ref(client, out_err) else {
            return ENCORE_ERR;
        };
        if out_conn.is_null() {
            set_err(out_err, "encore: out_conn must not be null");
            return ENCORE_ERR;
        }
        let cl = c.client.clone();
        let cx = parent_context(parent);
        let handle = c.handle.clone();
        let fut = async move { cl.acquire().await }.with_context(cx);
        complete(&c.handle, done, out_err, fut, move |res| match res {
            Ok(conn) => {
                *out_conn = Box::into_raw(Box::new(EncoreCacheConn {
                    conn: Arc::new(tokio::sync::Mutex::new(conn)),
                    handle,
                }));
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("encore: {err}"));
                ENCORE_ERR
            }
        })
    })
}

/// Return a connection to its pool. Keys it still watches are unwatched
/// first. Passing NULL is a no-op.
///
/// # Safety
/// `conn` must be a handle returned by [`encore_cache_acquire`] and not
/// already freed, with no call on it in progress.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_conn_free(conn: *mut EncoreCacheConn) {
    if conn.is_null() {
        return;
    }
    let conn = Box::from_raw(conn);
    // Unwatching on the way back to the pool is spawned onto the runtime the
    // connection finds itself in, which a foreign thread is not.
    let _ctx = conn.handle.enter();
    drop(conn);
}

/// [`encore_cache_execute`], on a connection. Pass NULL for `out_reply` to
/// discard the reply.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the
/// out pointers must then be writable as it says.
///
/// # Safety
/// See module-level conventions. `cmd` must point to `cmd_len` readable bytes,
/// and `out_reply` must be NULL or point to a writable [`EncoreBuf`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_conn_execute(
    conn: *mut EncoreCacheConn,
    parent: *const u8,
    cmd: *const u8,
    cmd_len: usize,
    out_reply: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(c) = conn_ref(conn, out_err) else {
            return ENCORE_ERR;
        };
        let Some(command) = decode(bytes(cmd, cmd_len), wire::decode_command, out_err) else {
            return ENCORE_ERR;
        };
        if !runnable(std::slice::from_ref(&command), out_err) {
            return ENCORE_ERR;
        }
        let conn = c.conn.clone();
        let cx = parent_context(parent);
        let fut = async move { conn.lock().await.execute(&command).await }.with_context(cx);
        complete(&c.handle, done, out_err, fut, move |res| {
            reply(res, out_reply, out_err)
        })
    })
}

/// [`encore_cache_execute_each`], on a connection. Returns
/// [`ENCORE_REDIS_ABORTED`], with no reply, for a transaction that did not run
/// because a watched key changed. Either way the connection watches nothing
/// afterwards. Pass NULL for `out_reply` to discard the replies.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the
/// out pointers must then be writable as it says.
///
/// # Safety
/// See module-level conventions. `batch` must point to `batch_len` readable
/// bytes, and `out_reply` must be NULL or point to a writable [`EncoreBuf`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_conn_execute_each(
    conn: *mut EncoreCacheConn,
    parent: *const u8,
    batch: *const u8,
    batch_len: usize,
    atomic: bool,
    out_reply: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(c) = conn_ref(conn, out_err) else {
            return ENCORE_ERR;
        };
        let Some(commands) = decode(bytes(batch, batch_len), wire::decode_batch, out_err) else {
            return ENCORE_ERR;
        };
        if !runnable(&commands, out_err) {
            return ENCORE_ERR;
        }
        let conn = c.conn.clone();
        let cx = parent_context(parent);
        let fut =
            async move { conn.lock().await.execute_each(&commands, atomic).await }.with_context(cx);
        complete(&c.handle, done, out_err, fut, move |res| match res {
            Ok(None) => ENCORE_REDIS_ABORTED,
            Ok(Some(replies)) => reply(Ok(Value::Array(replies)), out_reply, out_err),
            Err(err) => reply(Err(err), out_reply, out_err),
        })
    })
}

/// Watch `keys`, encoded as the module docs describe: a transaction run on
/// the connection then does nothing if any of them has changed by then.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions. `keys` must point to `keys_len` readable
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_conn_watch(
    conn: *mut EncoreCacheConn,
    parent: *const u8,
    keys: *const u8,
    keys_len: usize,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(c) = conn_ref(conn, out_err) else {
            return ENCORE_ERR;
        };
        let Some(keys) = decode(bytes(keys, keys_len), wire::decode_list, out_err) else {
            return ENCORE_ERR;
        };
        let conn = c.conn.clone();
        let cx = parent_context(parent);
        let fut = async move { conn.lock().await.watch(&keys).await }.with_context(cx);
        complete(&c.handle, done, out_err, fut, move |res| {
            reply(res.map(|()| Value::Okay), std::ptr::null_mut(), out_err)
        })
    })
}

/// Stop watching every key.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_conn_unwatch(
    conn: *mut EncoreCacheConn,
    parent: *const u8,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(c) = conn_ref(conn, out_err) else {
            return ENCORE_ERR;
        };
        let conn = c.conn.clone();
        let cx = parent_context(parent);
        let fut = async move { conn.lock().await.unwatch().await }.with_context(cx);
        complete(&c.handle, done, out_err, fut, move |res| {
            reply(res.map(|()| Value::Okay), std::ptr::null_mut(), out_err)
        })
    })
}

/// Subscribe to `channels` and to the channels matching `patterns`, each
/// encoded as a list of keys (see the module docs), on a connection of its
/// own. Both are prefixed like keys, so the subscription hears only what was
/// published through this database.
///
/// Read messages with [`encore_cache_subscription_next`]; release the handle
/// with [`encore_cache_subscription_free`]. It is written to `*out_sub`.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions. `out_sub` must be writable, as `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_subscribe(
    client: *mut EncoreCacheClient,
    parent: *const u8,
    channels: *const u8,
    channels_len: usize,
    patterns: *const u8,
    patterns_len: usize,
    out_sub: *mut *mut EncoreCacheSubscription,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(c) = client_ref(client, out_err) else {
            return ENCORE_ERR;
        };
        if out_sub.is_null() {
            set_err(out_err, "encore: out_sub must not be null");
            return ENCORE_ERR;
        }
        let Some(channels) = decode(bytes(channels, channels_len), wire::decode_list, out_err)
        else {
            return ENCORE_ERR;
        };
        let Some(patterns) = decode(bytes(patterns, patterns_len), wire::decode_list, out_err)
        else {
            return ENCORE_ERR;
        };
        let cl = c.client.clone();
        let cx = parent_context(parent);
        let handle = c.handle.clone();
        let fut = async move { cl.subscribe(&channels, &patterns).await }.with_context(cx);
        complete(&c.handle, done, out_err, fut, move |res| match res {
            Ok(sub) => {
                *out_sub = Box::into_raw(Box::new(EncoreCacheSubscription {
                    sub: Arc::new(tokio::sync::Mutex::new(sub)),
                    closed: tokio::sync::watch::Sender::new(false),
                    handle,
                }));
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("encore: {err}"));
                ENCORE_ERR
            }
        })
    })
}

/// Wait for the next message, writing the channel it was published to
/// (without the database's prefix) and its payload. Returns
/// [`ENCORE_REDIS_CLOSED`] once the subscription is closed, whether by
/// [`encore_cache_subscription_close`] or because its connection was.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions. `out_channel` and `out_payload` must point to
/// writable [`EncoreBuf`]s, as `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_subscription_next(
    sub: *mut EncoreCacheSubscription,
    out_channel: *mut EncoreBuf,
    out_payload: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(s) = sub.as_ref() else {
            set_err(out_err, "encore: subscription handle must not be null");
            return ENCORE_ERR;
        };
        if out_channel.is_null() || out_payload.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        let inner = s.sub.clone();
        let mut closed = s.closed.subscribe();
        if *closed.borrow() {
            return ENCORE_REDIS_CLOSED;
        }
        let fut = async move {
            let mut inner = inner.lock().await;
            // Closing wins over a message already queued: after a close, no
            // call returns one.
            tokio::select! {
                biased;
                _ = closed.wait_for(|closed| *closed) => None,
                message = inner.next() => message,
            }
        };
        complete(&s.handle, done, out_err, fut, move |next| match next {
            Some(message) => {
                *out_channel = buf_from_vec(message.channel);
                *out_payload = buf_from_vec(message.payload);
                ENCORE_OK
            }
            None => ENCORE_REDIS_CLOSED,
        })
    })
}

/// Close a subscription: a waiting [`encore_cache_subscription_next`], and any
/// later one, returns [`ENCORE_REDIS_CLOSED`]. Safe to call while another
/// thread waits on it, and more than once.
///
/// # Safety
/// `sub` must be a valid subscription handle, or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_subscription_close(sub: *mut EncoreCacheSubscription) {
    if let Some(s) = sub.as_ref() {
        s.closed.send_replace(true);
    }
}

/// Free a subscription, closing its connection, which unsubscribes. Passing
/// NULL is a no-op.
///
/// # Safety
/// `sub` must be a handle returned by [`encore_cache_subscribe`] and not
/// already freed, with no [`encore_cache_subscription_next`] in progress.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_cache_subscription_free(sub: *mut EncoreCacheSubscription) {
    if sub.is_null() {
        return;
    }
    let sub = Box::from_raw(sub);
    let _ctx = sub.handle.enter();
    drop(sub);
}

// ---------------------------------------------------------------------------
// Internal helpers.
// ---------------------------------------------------------------------------

unsafe fn client_ref<'a>(
    c: *mut EncoreCacheClient,
    out_err: *mut *mut c_char,
) -> Option<&'a EncoreCacheClient> {
    match c.as_ref() {
        Some(c) => Some(c),
        None => {
            set_err(out_err, "encore: cache client handle must not be null");
            None
        }
    }
}

unsafe fn conn_ref<'a>(
    c: *mut EncoreCacheConn,
    out_err: *mut *mut c_char,
) -> Option<&'a EncoreCacheConn> {
    match c.as_ref() {
        Some(c) => Some(c),
        None => {
            set_err(out_err, "encore: cache connection handle must not be null");
            None
        }
    }
}

/// Decodes `data` with `f`, reporting a malformed encoding through `out_err`.
///
/// # Safety
/// `out_err` must be NULL or point to a writable `char*`.
unsafe fn decode<T>(
    data: &[u8],
    f: fn(&[u8]) -> Option<T>,
    out_err: *mut *mut c_char,
) -> Option<T> {
    let decoded = f(data);
    if decoded.is_none() {
        set_err(out_err, "encore: malformed Redis command encoding");
    }
    decoded
}

/// Whether `commands` may run as they are, reporting through `out_err` one
/// that may not: one that changes its connection's state, or which databases
/// it reaches (see the module docs). Such state outlives the call, and the
/// connection goes back to the pool with it.
///
/// # Safety
/// `out_err` must be NULL or point to a writable `char*`.
unsafe fn runnable(commands: &[Command], out_err: *mut *mut c_char) -> bool {
    const TRANSACTION: &str = "cannot be run as a command: run a transaction as an atomic batch";
    const SUBSCRIBE: &str = "cannot be run as a command: subscribe with encore_cache_subscribe";
    const UNSUBSCRIBE: &str =
        "cannot be run as a command: close the subscription encore_cache_subscribe returned";
    const ONE_DATABASE: &str = "is not supported: a client is for one database";
    const CONFIGURED: &str =
        "is not supported: a client connects as the database's configuration says";
    const UNSUPPORTED: &str = "is not supported";
    const STATEFUL: [(&str, &str); 20] = [
        (
            "WATCH",
            "cannot be run as a command: watch keys with encore_cache_conn_watch",
        ),
        (
            "UNWATCH",
            "cannot be run as a command: unwatch them with encore_cache_conn_unwatch",
        ),
        ("MULTI", TRANSACTION),
        ("EXEC", TRANSACTION),
        ("DISCARD", TRANSACTION),
        ("SUBSCRIBE", SUBSCRIBE),
        ("PSUBSCRIBE", SUBSCRIBE),
        ("UNSUBSCRIBE", UNSUBSCRIBE),
        ("PUNSUBSCRIBE", UNSUBSCRIBE),
        (
            "QUIT",
            "cannot be run as a command: release a connection with encore_cache_conn_free",
        ),
        ("SELECT", ONE_DATABASE),
        ("SWAPDB", ONE_DATABASE),
        ("HELLO", CONFIGURED),
        ("AUTH", CONFIGURED),
        ("RESET", UNSUPPORTED),
        ("MONITOR", UNSUPPORTED),
        ("SSUBSCRIBE", UNSUPPORTED),
        ("SUNSUBSCRIBE", UNSUPPORTED),
        ("READONLY", UNSUPPORTED),
        ("READWRITE", UNSUPPORTED),
    ];
    // The CLIENT subcommands that change the connection they run on.
    const CLIENT: [&str; 7] = [
        "REPLY", "SETNAME", "SETINFO", "TRACKING", "CACHING", "NO-EVICT", "NO-TOUCH",
    ];
    for command in commands {
        let name = command.name();
        if let Some((name, why)) = STATEFUL
            .iter()
            .find(|(stateful, _)| stateful.eq_ignore_ascii_case(name))
        {
            set_err(out_err, format!("encore: {name} {why}"));
            return false;
        }
        if name.eq_ignore_ascii_case("CLIENT")
            && let Some(sub) = command.subcommand().and_then(|sub| {
                CLIENT
                    .iter()
                    .find(|s| s.as_bytes().eq_ignore_ascii_case(sub))
            })
        {
            set_err(
                out_err,
                format!("encore: CLIENT {sub} is not supported: it changes the connection"),
            );
            return false;
        }
    }
    true
}

/// Writes a command's reply to `out` (when non-null), or reports its error.
///
/// # Safety
/// `out` must be NULL or point to a writable [`EncoreBuf`], and `out_err` NULL
/// or point to a writable `char*`.
unsafe fn reply(
    res: cache::OpResult<Value>,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    match res {
        Ok(value) => {
            if !out.is_null() {
                let mut buf = Vec::new();
                if let Err(err) = wire::encode_reply(&mut buf, value) {
                    set_err(out_err, format!("encore: {err}"));
                    return ENCORE_ERR;
                }
                *out = buf_from_vec(buf);
            }
            ENCORE_OK
        }
        Err(err) => {
            if let cache::Error::Refused(why) = &err.source {
                set_err(out_err, why.clone());
                return ENCORE_REDIS_REFUSED;
            }
            let rejected = match &err.source {
                cache::Error::Redis(redis) => wire::server_message(redis),
                _ => None,
            };
            match rejected {
                Some(message) => {
                    set_err(out_err, message);
                    ENCORE_REDIS_ERROR_REPLY
                }
                None => {
                    set_err(out_err, format!("encore: {err}"));
                    ENCORE_ERR
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_that_change_the_connections_state_are_refused() {
        let refused = [
            ("WATCH", None),
            ("watch", None),
            ("Unwatch", None),
            ("MULTI", None),
            ("exec", None),
            ("DISCARD", None),
            ("SUBSCRIBE", None),
            ("psubscribe", None),
            ("SSUBSCRIBE", None),
            ("UNSUBSCRIBE", None),
            ("PUNSUBSCRIBE", None),
            ("SUNSUBSCRIBE", None),
            ("QUIT", None),
            ("select", Some("1")),
            ("SWAPDB", Some("0")),
            ("HELLO", Some("3")),
            ("AUTH", Some("password")),
            ("RESET", None),
            ("MONITOR", None),
            ("READONLY", None),
            ("READWRITE", None),
            ("CLIENT", Some("REPLY")),
            ("client", Some("setname")),
            ("CLIENT", Some("SETINFO")),
            ("CLIENT", Some("TRACKING")),
            ("CLIENT", Some("CACHING")),
            ("CLIENT", Some("NO-EVICT")),
            ("CLIENT", Some("no-touch")),
        ];
        for (name, arg) in refused {
            let mut command = Command::new("x", name.to_owned(), false);
            if let Some(arg) = arg {
                command = command.arg(arg);
            }
            let mut err = std::ptr::null_mut();
            let get = Command::new("get", "GET", false).key("k");
            assert!(!unsafe { runnable(&[get, command], &mut err) }, "{name}");
            let message = unsafe { std::ffi::CStr::from_ptr(err) }.to_str().unwrap();
            let mut expected = format!("encore: {} ", name.to_uppercase());
            if name.eq_ignore_ascii_case("CLIENT") {
                expected += &format!("{} ", arg.unwrap().to_uppercase());
            }
            assert!(message.starts_with(&expected), "{message}");
            unsafe { encore_string_free(err) };
        }

        let get = Command::new("get", "GET", false).key("k");
        assert!(unsafe { runnable(&[get], std::ptr::null_mut()) });
        // CLIENT runs when it only reads about connections, or acts on the server.
        for sub in ["LIST", "id", "INFO", "GETNAME", "KILL"] {
            let client = Command::new("client", "CLIENT", false).arg(sub);
            assert!(
                unsafe { runnable(&[client], std::ptr::null_mut()) },
                "{sub}"
            );
        }
        let client = Command::new("client", "CLIENT", false);
        assert!(unsafe { runnable(&[client], std::ptr::null_mut()) });
    }

    #[test]
    fn a_subscription_needs_somewhere_to_write_its_message() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let sub = EncoreCacheSubscription {
            sub: Arc::new(tokio::sync::Mutex::new(cache::Subscription::closed())),
            closed: tokio::sync::watch::Sender::new(false),
            handle: rt.handle().clone(),
        };
        let sub = &sub as *const _ as *mut EncoreCacheSubscription;
        let mut buf = EncoreBuf {
            data: std::ptr::null_mut(),
            len: 0,
            cap: 0,
        };
        for (channel, payload) in [
            (std::ptr::null_mut(), &mut buf as *mut _),
            (&mut buf as *mut _, std::ptr::null_mut()),
        ] {
            let mut err = std::ptr::null_mut();
            let rc = unsafe {
                encore_cache_subscription_next(
                    sub,
                    channel,
                    payload,
                    &mut err,
                    EncoreCompletion::BLOCK,
                )
            };
            assert_eq!(rc, ENCORE_ERR);
            assert!(!err.is_null());
            unsafe { encore_string_free(err) };
        }
    }

    #[test]
    fn a_closed_subscription_delivers_no_queued_message() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let sub = EncoreCacheSubscription {
            sub: Arc::new(tokio::sync::Mutex::new(cache::Subscription::queued(
                "news",
                &["one", "two", "three"],
            ))),
            closed: tokio::sync::watch::Sender::new(false),
            handle: rt.handle().clone(),
        };
        let sub = &sub as *const _ as *mut EncoreCacheSubscription;
        let (mut channel, mut payload) = (EncoreBuf::empty(), EncoreBuf::empty());
        let mut err = std::ptr::null_mut();
        let rc = unsafe {
            encore_cache_subscription_next(
                sub,
                &mut channel,
                &mut payload,
                &mut err,
                EncoreCompletion::BLOCK,
            )
        };
        assert_eq!(rc, ENCORE_OK);
        let bytes = |b: &EncoreBuf| unsafe { std::slice::from_raw_parts(b.data, b.len) }.to_vec();
        assert_eq!(bytes(&channel), b"news");
        assert_eq!(bytes(&payload), b"one");
        unsafe {
            encore_buf_free(channel);
            encore_buf_free(payload);
        }

        unsafe { encore_cache_subscription_close(sub) };
        // Two messages are still queued; every call after the close says
        // closed regardless.
        for _ in 0..2 {
            let (mut channel, mut payload) = (EncoreBuf::empty(), EncoreBuf::empty());
            let rc = unsafe {
                encore_cache_subscription_next(
                    sub,
                    &mut channel,
                    &mut payload,
                    &mut err,
                    EncoreCompletion::BLOCK,
                )
            };
            assert_eq!(rc, ENCORE_REDIS_CLOSED);
            assert!(err.is_null());
        }
    }
}
