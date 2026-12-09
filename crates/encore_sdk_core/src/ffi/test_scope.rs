//! Tests: each test's infrastructure, as the core's
//! [`test_scope`](crate::test_scope) holds it.
//!
//! A host begins a scope for each test ([`encore_test_begin`]), which names it
//! by an id, and passes the id to the calls here that act for the test. The
//! scope lives until [`encore_test_end`]: its instances are released then,
//! once the host has freed the handles it opened on them. The scopes exist only
//! where [`encore_test_scopes_enabled`] says so: in test mode.
//!
//! A process whose tests are system tests ([`encore_test_system`]) runs
//! against its app's test session (see [`system_test`](crate::system_test)):
//! each of its scopes has what the test's calls and messages carry
//! ([`encore_test_carried`]), waits for the app ([`encore_test_settled`]),
//! reads what the app recorded for it ([`encore_test_telemetry`]), and is told
//! how the test ended ([`encore_test_set_outcome`]).
//!
//! What crosses as JSON — the messages a test published, the next one to
//! deliver, the app's `.env` values — is small and read once per call, so a
//! buffer beats a tree of C structs. A message's payload is base64 in it.

use std::collections::HashMap;
use std::ffi::{c_char, c_int};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine;
use serde::Serialize;

use super::abi::*;
use super::cache::EncoreCacheClient;
use super::clickhouse::EncoreClickHouseDb;
use super::objects::EncoreBucket;
use super::postgres::{EncorePostgresDb, access_of};
use super::pubsub::parse_attrs;
use crate::Runtime;
use crate::names::EncoreName;
use crate::system_test::{Outcome, SystemTest};
use crate::test_scope::{self, FixtureBuild, TestScope, TestScopes};

/// The most messages a host's `deliver` hands a subscription in one call:
/// more is a handler that publishes to its own topic for ever.
pub const ENCORE_TEST_MAX_DELIVERIES: usize = 10_000;
const _: () = assert!(ENCORE_TEST_MAX_DELIVERIES == test_scope::MAX_DELIVERIES);

/// The scopes begun here and not ended, by id: the core drops a scope, and
/// releases its instances, once nothing holds it.
fn held() -> MutexGuard<'static, HashMap<String, Arc<TestScope>>> {
    static HELD: LazyLock<Mutex<HashMap<String, Arc<TestScope>>>> = LazyLock::new(Mutex::default);
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Create a runtime from the ambient Encore environment, as
/// [`encore_runtime_new_from_env`](super::runtime::encore_runtime_new_from_env)
/// does, for a process the host found is a test runner's (`go test`'s). Such a
/// process is in test mode without `encore test`, unless `ENCORE_TEST` is `0`,
/// `ENCORE_EXEC` is set or the environment gives it a runtime config: the core
/// decides.
///
/// # Safety
/// `out_err` must be NULL or a valid pointer to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_runtime_new_for_test_runner(
    out_err: *mut *mut c_char,
) -> *mut EncoreRuntime {
    super::ensure_initialized();
    let result = std::panic::catch_unwind(|| {
        Runtime::builder()
            .with_test_runner(true)
            .with_test_mode_from_env()
            .with_exec_mode_from_env()
            .with_runtime_config_from_env()
            .build()
    });
    match result {
        Ok(Ok(rt)) => Box::into_raw(Box::new(EncoreRuntime::new(Arc::new(rt)))),
        Ok(Err(err)) => {
            set_err(
                out_err,
                format!("encore: failed to initialize runtime: {err:#}"),
            );
            std::ptr::null_mut()
        }
        Err(_) => {
            set_err(out_err, "encore: panic while initializing runtime");
            std::ptr::null_mut()
        }
    }
}

/// 1 when each test can have infrastructure of its own (the runtime is in test
/// mode), 0 otherwise or for a NULL handle.
///
/// # Safety
/// `rt` must be NULL or a valid runtime handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_scopes_enabled(rt: *mut EncoreRuntime) -> c_int {
    match rt.as_ref() {
        Some(rt) if rt.rt().test_scopes().is_some() => 1,
        _ => 0,
    }
}

/// What the app's `.env` files set for a test process, for the host to set
/// those its environment lacks: `encore test` started it with them, a test
/// runner did not. Written to `*out` as a JSON array of `[name, value]` pairs,
/// in order, empty outside test mode; release it with [`encore_buf_free`].
///
/// # Safety
/// `rt` must be a valid runtime handle. `out` must point to a writable
/// [`EncoreBuf`]. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_dotenv(
    rt: *mut EncoreRuntime,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out buffer must not be null");
            return ENCORE_ERR;
        }
        write_json(out, out_err, &rt.rt().test_dotenv())
    })
}

/// Begin a test: a scope with no resources yet, each provisioned when the test
/// first asks for it. `name`, or NULL, is for diagnostics only. On success the
/// scope's id is written to `*out_id`, an owned C string to release with
/// [`encore_string_free`]. Fails outside test mode.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be NULL or a valid C
/// string. `out_id` must point to a writable `char*`. `out_err` must be NULL or
/// point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_begin(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out_id: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Ok(name) = opt_cstr(name, out_err, "test name") else {
            return ENCORE_ERR;
        };
        if out_id.is_null() {
            set_err(out_err, "encore: out pointer must not be null");
            return ENCORE_ERR;
        }
        let Some(scopes) = scopes(&rt, out_err) else {
            return ENCORE_ERR;
        };
        let scope = scopes.begin(name);
        *out_id = owned_cstring(scope.id());
        held().insert(scope.id().to_string(), scope);
        ENCORE_OK
    })
}

/// End the test `id`: its instances are released, once nothing opened on them
/// is in use. Free the handles opened for it first. An id not begun, or ended
/// already, is a no-op.
///
/// # Safety
/// `rt` must be NULL or a valid runtime handle, and `id` NULL or a valid C
/// string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_end(rt: *mut EncoreRuntime, id: *const c_char) {
    let _ = guard(std::ptr::null_mut(), || {
        let (Some(rt), Ok(Some(id))) = (rt.as_ref(), opt_cstr(id, std::ptr::null_mut(), "")) else {
            return ENCORE_OK;
        };
        // Released here, on the runtime's context: a release may spawn work.
        let _ctx = rt.handle().enter();
        let scope = held().remove(id);
        drop(scope);
        ENCORE_OK
    });
}

/// Make the test `id`'s resources start from the fixture `fixture`, or from
/// their initial state for NULL. The fixture must be built already (see
/// [`encore_test_fixture_acquire`]). Fails once the test has used a resource,
/// unless it is what they started from.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` must be a valid C string and
/// `fixture` NULL or one. `out_err` must be NULL or point to a writable
/// `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_use_fixture(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    fixture: *const c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Ok(fixture) = opt_cstr(fixture, out_err, "fixture name") else {
            return ENCORE_ERR;
        };
        match scope.use_fixture(fixture) {
            Ok(()) => ENCORE_OK,
            Err(err) => {
                set_err(out_err, format!("{err:#}"));
                ENCORE_ERR
            }
        }
    })
}

/// Ask for the fixture `name`, which starts from the fixture `parent`, or
/// from nothing for NULL. Blocks while another process builds it.
///
/// Writes NULL to `*out_build_id` when the fixture is built. Otherwise the
/// caller is to build it: `*out_build_id` is the id of a scope starting from
/// `parent`, an owned C string, to run the fixture's setup with, then
/// [`encore_test_fixture_save`] — or [`encore_test_fixture_fail`] and
/// [`encore_test_end`] if the setup fails.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be a valid C string and
/// `parent` NULL or one. `out_build_id` must point to a writable `char*`.
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_fixture_acquire(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    parent: *const c_char,
    out_build_id: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "fixture name") else {
            return ENCORE_ERR;
        };
        let Ok(parent) = opt_cstr(parent, out_err, "parent fixture name") else {
            return ENCORE_ERR;
        };
        if out_build_id.is_null() {
            set_err(out_err, "encore: out pointer must not be null");
            return ENCORE_ERR;
        }
        let Some(scopes) = scopes(&rt, out_err) else {
            return ENCORE_ERR;
        };
        match scopes.acquire_fixture(name, parent) {
            Ok(FixtureBuild::Ready) => {
                *out_build_id = std::ptr::null_mut();
                ENCORE_OK
            }
            Ok(FixtureBuild::Build(scope)) => {
                *out_build_id = owned_cstring(scope.id());
                held().insert(scope.id().to_string(), scope);
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("{err:#}"));
                ENCORE_ERR
            }
        }
    })
}

/// Save what the setup left in the resources of the scope `id` as the fixture
/// `name`. They are the fixture's from then on, and the scope is ended without
/// releasing them: free the handles opened for it first. Blocks until the
/// daemon has saved them.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` and `id` must be valid C
/// strings. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_fixture_save(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    id: *const c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(name) = cstr(name, out_err, "fixture name") else {
            return ENCORE_ERR;
        };
        let Some((rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Some(scopes) = scopes(&rt, out_err) else {
            return ENCORE_ERR;
        };
        held().remove(scope.id());
        match scopes.save_fixture(name, &scope) {
            Ok(()) => ENCORE_OK,
            Err(err) => {
                set_err(
                    out_err,
                    format!("encore: cannot save the fixture {name:?}: {err:#}"),
                );
                ENCORE_ERR
            }
        }
    })
}

/// Give up building the fixture `name`, with the reason to show whoever is
/// waiting for it.
///
/// # Safety
/// `rt` must be NULL or a valid runtime handle; `name` and `message` NULL or
/// valid C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_fixture_fail(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    message: *const c_char,
) {
    let _ = guard(std::ptr::null_mut(), || {
        let null = std::ptr::null_mut();
        let (Some(rt), Ok(Some(name)), Ok(message)) = (
            rt.as_ref(),
            opt_cstr(name, null, ""),
            opt_cstr(message, null, ""),
        ) else {
            return ENCORE_OK;
        };
        if let Some(scopes) = rt.rt().test_scopes() {
            scopes.fail_fixture(name, message.unwrap_or("its setup failed"));
        }
        ENCORE_OK
    });
}

/// Open the test `id`'s pool for the database `name`, on an instance of it
/// provisioned for the test when first asked for: a handle as
/// `encore_postgres_open` returns, to free with `encore_postgres_close`.
/// Blocks while the daemon provisions it. On failure returns NULL and sets
/// `out_err`.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` and `name` must be valid C
/// strings. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_postgres(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    name: *const c_char,
    out_err: *mut *mut c_char,
) -> *mut EncorePostgresDb {
    open(out_err, || {
        let (rt, scope) = scope_ref(rt, id, out_err)?;
        let name = cstr(name, out_err, "database name")?;
        match scope.database(&EncoreName::from(name)) {
            Ok(pool) => Some(EncorePostgresDb {
                pool,
                handle: rt.handle().clone(),
            }),
            Err(err) => {
                set_err(out_err, format!("encore: database {name}: {err:#}"));
                None
            }
        }
    })
}

/// The connection string of the test `id`'s instance of the database `name`,
/// for `access` (an `ENCORE_POSTGRES_ACCESS_*`), as
/// `encore_postgres_proxy_conn_string` gives the app's. Provisions the
/// instance if the test has none yet. Written to `*out`, an owned C string.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` and `name` must be valid C
/// strings. `out` must point to a writable `char*`. `out_err` must be NULL or
/// point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_postgres_conn_string(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    name: *const c_char,
    access: c_int,
    out: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "database name") else {
            return ENCORE_ERR;
        };
        let Some(access) = access_of(access, out_err) else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out pointer must not be null");
            return ENCORE_ERR;
        }
        match scope.connection_string(&EncoreName::from(name), access) {
            Ok(conn) => {
                *out = owned_cstring(conn);
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("encore: database {name}: {err:#}"));
                ENCORE_ERR
            }
        }
    })
}

/// Open a handle to the test `id`'s instance of the ClickHouse database
/// `name`, provisioned (and migrated) for the test when first asked for: a
/// handle as `encore_clickhouse_open` returns, to free with
/// `encore_clickhouse_close`. Its connection strings are the instance's.
/// Blocks while the daemon provisions it. On failure returns NULL and sets
/// `out_err`.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` and `name` must be valid C
/// strings. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_clickhouse(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    name: *const c_char,
    out_err: *mut *mut c_char,
) -> *mut EncoreClickHouseDb {
    open(out_err, || {
        let (rt, scope) = scope_ref(rt, id, out_err)?;
        let name = cstr(name, out_err, "database name")?;
        match scope.clickhouse(&EncoreName::from(name)) {
            Ok(db) => Some(EncoreClickHouseDb {
                db,
                handle: rt.handle().clone(),
            }),
            Err(err) => {
                set_err(
                    out_err,
                    format!("encore: ClickHouse database {name}: {err:#}"),
                );
                None
            }
        }
    })
}

/// Open a client for the test `id`'s instance of the Redis database `name`,
/// provisioned for the test when first asked for: with keys and channels no
/// other test sees. A handle as `encore_cache_client` returns, to free with
/// `encore_cache_client_free`. On failure returns NULL and sets `out_err`.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` and `name` must be valid C
/// strings. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_redis(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    name: *const c_char,
    out_err: *mut *mut c_char,
) -> *mut EncoreCacheClient {
    open(out_err, || {
        let (rt, scope) = scope_ref(rt, id, out_err)?;
        let name = cstr(name, out_err, "database name")?;
        match scope.redis(&EncoreName::from(name)) {
            Ok(client) => Some(EncoreCacheClient {
                client,
                handle: rt.handle().clone(),
            }),
            Err(err) => {
                set_err(
                    out_err,
                    format!("encore: failed to open cache client: {err:#}"),
                );
                None
            }
        }
    })
}

/// Open the test `id`'s instance of the bucket `name`, provisioned for the
/// test when first asked for: a handle as `encore_objects_bucket` returns, to
/// free with `encore_objects_bucket_free`. On failure returns NULL and sets
/// `out_err`.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` and `name` must be valid C
/// strings. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_bucket(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    name: *const c_char,
    out_err: *mut *mut c_char,
) -> *mut EncoreBucket {
    open(out_err, || {
        let (rt, scope) = scope_ref(rt, id, out_err)?;
        let name = cstr(name, out_err, "bucket name")?;
        match scope.bucket(&EncoreName::from(name)) {
            Ok(bucket) => Some(EncoreBucket {
                bucket: Arc::new(bucket),
                handle: rt.handle().clone(),
            }),
            Err(err) => {
                set_err(out_err, format!("encore: bucket {name:?}: {err:#}"));
                None
            }
        }
    })
}

/// Record a message the test `id` published to `topic`, as
/// `encore_pubsub_publish` takes it, writing its id to `*out_message_id`, an
/// owned C string. It is not sent: the test reads it back with
/// [`encore_test_published`], and hands it to a subscription with
/// [`encore_test_next_delivery`]. Of the Request Context attributes, those
/// the app does not carry on messages are dropped, as a publish drops them.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` and `topic` must be valid C
/// strings. `(payload, payload_len)` must describe a valid byte range.
/// `attrs_json` and `ordering_key` must each be NULL or a valid C string.
/// `out_message_id` must be NULL or point to a writable `char*`, and
/// `out_err` NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_publish(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    topic: *const c_char,
    payload: *const u8,
    payload_len: usize,
    attrs_json: *const c_char,
    ordering_key: *const c_char,
    out_message_id: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Some(topic) = cstr(topic, out_err, "topic name") else {
            return ENCORE_ERR;
        };
        let mut attrs = match parse_attrs(attrs_json) {
            Ok(attrs) => attrs,
            Err(msg) => {
                set_err(out_err, msg);
                return ENCORE_ERR;
            }
        };
        let Ok(ordering_key) = opt_cstr(ordering_key, out_err, "ordering key") else {
            return ENCORE_ERR;
        };
        rt.rt().reqctx_fields().retain_published(&mut attrs);
        let message_id = scope.record_published(
            topic,
            bytes(payload, payload_len).to_vec(),
            attrs,
            ordering_key.map(str::to_owned),
        );
        if !out_message_id.is_null() {
            *out_message_id = owned_cstring(message_id);
        }
        ENCORE_OK
    })
}

/// A message a test published, as JSON.
#[derive(Serialize)]
struct PublishedJson {
    id: String,
    /// The payload, base64.
    data: String,
    attributes: HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ordering_key: Option<String>,
    publish_time_unix_nanos: i64,
    /// Which delivery of the message this is, from 1; absent where it is not
    /// one.
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<u32>,
}

impl PublishedJson {
    fn new(msg: test_scope::Published, attempt: Option<u32>) -> Self {
        let nanos = msg
            .publish_time
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        Self {
            id: msg.id,
            data: base64::engine::general_purpose::STANDARD.encode(&msg.payload),
            attributes: msg.attributes,
            ordering_key: msg.ordering_key,
            publish_time_unix_nanos: nanos,
            attempt,
        }
    }
}

/// What the test `id` has published to `topic`, in the order it was
/// published, written to `*out` as a JSON array of messages — `id`, `data`
/// (the payload, base64), `attributes`, `ordering_key` if it has one, and
/// `publish_time_unix_nanos` — to release with [`encore_buf_free`].
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` and `topic` must be valid C
/// strings. `out` must point to a writable [`EncoreBuf`]. `out_err` must be
/// NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_published(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    topic: *const c_char,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Some(topic) = cstr(topic, out_err, "topic name") else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out buffer must not be null");
            return ENCORE_ERR;
        }
        let published: Vec<PublishedJson> = scope
            .published(topic)
            .into_iter()
            .map(|msg| PublishedJson::new(msg, None))
            .collect();
        write_json(out, out_err, &published)
    })
}

/// The next message the test `id` published to `topic` that `subscription`
/// has not handled, in publish order, past those its filter does not match.
/// Writes `*out_found` = 0 once it has handled them all. Otherwise
/// `*out_found` = 1 and the message to `*out`, as JSON as
/// [`encore_test_published`] writes each, with its `attempt`: 1 the first
/// time. Settle it with [`encore_test_settle_delivery`] before asking for the
/// next.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id`, `topic` and `subscription` must
/// be valid C strings. `out_found` must be writable, and `out` point to a
/// writable [`EncoreBuf`]. `out_err` must be NULL or point to a writable
/// `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_next_delivery(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    topic: *const c_char,
    subscription: *const c_char,
    out_found: *mut c_int,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Some(topic) = cstr(topic, out_err, "topic name") else {
            return ENCORE_ERR;
        };
        let Some(subscription) = cstr(subscription, out_err, "subscription name") else {
            return ENCORE_ERR;
        };
        if out_found.is_null() || out.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        match scope.next_delivery(topic, subscription) {
            Some(delivery) => {
                *out_found = 1;
                let msg = PublishedJson::new(delivery.message, Some(delivery.attempt));
                write_json(out, out_err, &msg)
            }
            None => {
                *out_found = 0;
                ENCORE_OK
            }
        }
    })
}

/// Settle the message [`encore_test_next_delivery`] last handed
/// `subscription`: past it if `handled` is non-zero, or handed over again
/// next time, as its next attempt, if it is 0.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id`, `topic` and `subscription` must
/// be valid C strings. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_settle_delivery(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    topic: *const c_char,
    subscription: *const c_char,
    handled: c_int,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Some(topic) = cstr(topic, out_err, "topic name") else {
            return ENCORE_ERR;
        };
        let Some(subscription) = cstr(subscription, out_err, "subscription name") else {
            return ENCORE_ERR;
        };
        scope.settle_delivery(topic, subscription, handled != 0);
        ENCORE_OK
    })
}

/// Give the secret `name` a value for the test `id`, in place of the app's.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` and `name` must be valid C
/// strings. `(value, value_len)` must describe a valid byte range. `out_err`
/// must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_set_secret(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    name: *const c_char,
    value: *const u8,
    value_len: usize,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "secret name") else {
            return ENCORE_ERR;
        };
        scope.set_secret(name, bytes(value, value_len));
        ENCORE_OK
    })
}

/// The value the test `id` gave the secret `name`: `*out_found` = 1 and the
/// value in `*out`, to release with [`encore_buf_free`], or `*out_found` = 0
/// if it gave none.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` and `name` must be valid C
/// strings. `out_found` must be writable, and `out` point to a writable
/// [`EncoreBuf`]. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_secret(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    name: *const c_char,
    out_found: *mut c_int,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "secret name") else {
            return ENCORE_ERR;
        };
        if out_found.is_null() || out.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        match scope.secret(name) {
            Some(value) => {
                *out_found = 1;
                *out = buf_from_vec(value.to_vec());
            }
            None => *out_found = 0,
        }
        ENCORE_OK
    })
}

/// Give the config `name` a value for the test `id`, in place of the app's. A
/// config name has one scope across the app, so it is the name alone.
/// `(value_json, value_len)` is the value as JSON, which must satisfy the
/// config's schema, if the runtime has the config. On success writes the
/// value as the runtime holds it — with a placeholder where each field that
/// reads a secret goes, as `encore_config_get` writes it — to `*out`, to
/// release with [`encore_buf_free`]. Fails, saying why, for a value that does
/// not satisfy the schema.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` and `name` must be valid C
/// strings. `(value_json, value_len)` must describe a valid byte range. `out`
/// must point to a writable [`EncoreBuf`]. `out_err` must be NULL or point to
/// a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_set_config(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    name: *const c_char,
    value_json: *const u8,
    value_len: usize,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "config name") else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out buffer must not be null");
            return ENCORE_ERR;
        }
        let value = match serde_json::from_slice(bytes(value_json, value_len)) {
            Ok(value) => value,
            Err(err) => {
                set_err(
                    out_err,
                    format!("encore: the value for config {name:?} is not JSON: {err}"),
                );
                return ENCORE_ERR;
            }
        };
        match scope.set_config(name, value) {
            Ok(value) => write_json(out, out_err, &value),
            Err(errors) => {
                set_err(
                    out_err,
                    format!(
                        "the value for config {name:?} does not satisfy its schema: {}",
                        errors.join("; ")
                    ),
                );
                ENCORE_ERR
            }
        }
    })
}

/// The value the test `id` gave the config `name`, as
/// [`encore_test_set_config`] returned it: `*out_found` = 1 and the JSON in
/// `*out`, to release with [`encore_buf_free`], or `*out_found` = 0 if it gave
/// none.
///
/// # Safety
/// As [`encore_test_secret`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_config(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    name: *const c_char,
    out_found: *mut c_int,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "config name") else {
            return ENCORE_ERR;
        };
        if out_found.is_null() || out.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        match scope.config(name) {
            Some(value) => {
                *out_found = 1;
                write_json(out, out_err, &value)
            }
            None => {
                *out_found = 0;
                ENCORE_OK
            }
        }
    })
}

/// 1 when the process's tests are system tests (the runtime runs against its
/// app's test session), 0 otherwise or for a NULL handle.
///
/// # Safety
/// `rt` must be NULL or a valid runtime handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_system(rt: *mut EncoreRuntime) -> c_int {
    match rt.as_ref() {
        Some(rt) if rt.rt().system_test().is_some() => 1,
        _ => 0,
    }
}

/// The URL of the gateway or frontend `name` in the test session the
/// process's system tests run against: what a client of the test's own
/// reaches it at. Written to `*out`, an owned C string. Fails where the
/// tests are no system tests, and for a name the app has no gateway or
/// frontend of.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be a valid C string.
/// `out` must point to a writable `char*`. `out_err` must be NULL or point to
/// a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_system_url(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "gateway or frontend name") else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out pointer must not be null");
            return ENCORE_ERR;
        }
        let Some(session) = system(&rt, out_err) else {
            return ENCORE_ERR;
        };
        match session.url(name) {
            Some(url) => {
                *out = owned_cstring(url);
                ENCORE_OK
            }
            None => {
                let mut known: Vec<&str> =
                    session.gateway_urls().keys().map(String::as_str).collect();
                known.sort_unstable();
                set_err(
                    out_err,
                    format!(
                        "the app has no gateway or frontend {name:?} (its gateways: {})",
                        match known.is_empty() {
                            true => "none".to_string(),
                            false => known.join(", "),
                        }
                    ),
                );
                ENCORE_ERR
            }
        }
    })
}

/// What a system test's calls and messages carry of the test, as JSON.
#[derive(Serialize)]
struct CarriedJson {
    /// The value of the Request Context field `encore-test`, in a field's
    /// wire form.
    field: String,
    /// The headers a call made for the test carries, as `[name, value]`
    /// pairs with lowercase names: the field, and the test's span as
    /// `traceparent` and `tracestate`.
    headers: Vec<(String, String)>,
    /// The test's span in the host wire form, base64; absent where the
    /// process records no spans.
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<String>,
    /// The span's W3C tracestate, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    tracestate: Option<String>,
}

/// What the calls and messages of the system test `id` carry of the test,
/// for the host to add to those whose context has none: `*out_found` = 1 and,
/// in `*out`, a JSON object of `field` (the value of the Request Context
/// field `encore-test`, in a field's wire form), `headers` (what a call
/// carries, as `[name, value]` pairs: the field's header, `traceparent` and
/// `tracestate`), and, where the process records spans, `context` (the
/// test's span as a span's 25-byte context, base64: the parent of what is
/// done for the test where there is no span) with its `tracestate`. Release
/// it with [`encore_buf_free`]. `*out_found` = 0 for a test that is no system
/// test, which carries nothing.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` must be a valid C string.
/// `out_found` must be writable, and `out` point to a writable [`EncoreBuf`].
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_carried(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    out_found: *mut c_int,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        if out_found.is_null() || out.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        match scope.carry() {
            Some(carried) => {
                *out_found = 1;
                let carried = CarriedJson {
                    field: carried.field.to_string(),
                    headers: carried.headers(),
                    context: carried
                        .context_bytes()
                        .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes)),
                    tracestate: carried.tracestate(),
                };
                write_json(out, out_err, &carried)
            }
            None => {
                *out_found = 0;
                ENCORE_OK
            }
        }
    })
}

/// Wait until nothing the tests set in motion is still running or queued in
/// the test session the system test `id` runs against: no request in flight
/// to a service or through a gateway, and no message waiting, being handled
/// or due a retry on a subscription. For at most `timeout_ms` milliseconds,
/// or the core's own limit for 0. Blocks the calling thread until the session
/// answers. Fails, saying what was still under way, for an app that did not
/// settle in time, and for a test that is no system test.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` must be a valid C string.
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_settled(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    timeout_ms: u64,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        match scope.settled(timeout_of(timeout_ms)) {
            Ok(()) => ENCORE_OK,
            Err(err) => {
                set_err(out_err, format!("{err:#}"));
                ENCORE_ERR
            }
        }
    })
}

/// What the test session recorded for the system test `id` so far: every
/// span of what it caused, and the lines logged in them, read for what each
/// is. Written to `*out` as JSON, as
/// [`Telemetry::to_json`](crate::system_test::Telemetry::to_json) gives it,
/// with the tree of it (`rendered`), its `shape` and its `errors` worked out;
/// release it with [`encore_buf_free`]. With a non-zero `settle`, once the
/// session has settled, as [`encore_test_settled`] waits for with
/// `timeout_ms`: that is when all of it is there. Blocks the calling thread
/// until the session answers. Fails for a test that is no system test.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` must be a valid C string. `out`
/// must point to a writable [`EncoreBuf`]. `out_err` must be NULL or point to
/// a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_telemetry(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    settle: c_int,
    timeout_ms: u64,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out buffer must not be null");
            return ENCORE_ERR;
        }
        match scope.telemetry(settle != 0, timeout_of(timeout_ms)) {
            Ok(recorded) => {
                *out = buf_from_vec(recorded.to_json().into_bytes());
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("{err:#}"));
                ENCORE_ERR
            }
        }
    })
}

/// The browser of the system test `id`, which the test session runs for it:
/// a headless Chromium for a tool of the test's own to drive over the
/// DevTools Protocol. Started the first time the test asks, and the same one
/// is answered after that; it ends with the test. `options` is NULL or JSON
/// of how the test wants it, each key optional: `record`, when what it
/// recorded is kept (`"failed"`, `"all"` or `"off"`); `args`, more arguments
/// for the browser; `width` and `height`, its window's size.
///
/// Written to `*out` as JSON: `ws_endpoint`, the WebSocket a DevTools
/// Protocol client connects to; `urls`, the address a page reaches each
/// gateway and frontend at, by name; `recording`, the file the recording is
/// written to when the test ends, or empty; `steps_url`, where the test says
/// over HTTP which of its statements is running. Release it with
/// [`encore_buf_free`]. Blocks the calling thread until the browser has
/// started, which the first time on a machine is once it is downloaded.
/// Fails for a test that is no system test.
///
/// # Safety
/// `rt` must be a valid runtime handle. `id` must be a valid C string, and
/// `options` NULL or one. `out` must point to a writable [`EncoreBuf`].
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_browser(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    options: *const c_char,
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some((_rt, scope)) = scope_ref(rt, id, out_err) else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out buffer must not be null");
            return ENCORE_ERR;
        }
        let options = if options.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(options)
                .to_string_lossy()
                .into_owned()
        };
        let browser = crate::system_test::BrowserOptions::from_json(&options)
            .and_then(|options| scope.browser(&options));
        match browser {
            Ok(browser) => {
                *out = buf_from_vec(browser.to_json().into_bytes());
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("{err:#}"));
                ENCORE_ERR
            }
        }
    })
}

/// The test passed, for [`encore_test_set_outcome`].
pub const ENCORE_TEST_OUTCOME_PASSED: c_int = 1;
/// The test failed.
pub const ENCORE_TEST_OUTCOME_FAILED: c_int = 2;
/// The test was skipped.
pub const ENCORE_TEST_OUTCOME_SKIPPED: c_int = 3;

/// Say how the system test `id` ended, as its test runner says (an
/// `ENCORE_TEST_OUTCOME_*`; anything else is a runner that does not say), for
/// the session to record when the test ends: call it before
/// [`encore_test_end`]. A no-op for a test that is no system test, and for an
/// id not begun or ended already.
///
/// # Safety
/// `rt` must be NULL or a valid runtime handle, and `id` NULL or a valid C
/// string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_test_set_outcome(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    outcome: c_int,
) {
    let _ = guard(std::ptr::null_mut(), || {
        let (Some(_), Ok(Some(id))) = (rt.as_ref(), opt_cstr(id, std::ptr::null_mut(), "")) else {
            return ENCORE_OK;
        };
        let scope = held().get(id).cloned();
        if let Some(scope) = scope {
            scope.set_outcome(match outcome {
                ENCORE_TEST_OUTCOME_PASSED => Outcome::Passed,
                ENCORE_TEST_OUTCOME_FAILED => Outcome::Failed,
                ENCORE_TEST_OUTCOME_SKIPPED => Outcome::Skipped,
                _ => Outcome::Unknown,
            });
        }
        ENCORE_OK
    });
}

/// How long a wait for the session may take: `timeout_ms` milliseconds, or
/// the core's own limit for 0.
fn timeout_of(timeout_ms: u64) -> Option<Duration> {
    (timeout_ms > 0).then(|| Duration::from_millis(timeout_ms))
}

/// The test session the process's system tests run against, or an error
/// where its tests are no system tests.
unsafe fn system(rt: &EncoreRuntime, out_err: *mut *mut c_char) -> Option<&Arc<SystemTest>> {
    let session = rt.rt().system_test();
    if session.is_none() {
        set_err(
            out_err,
            "encore: this is not a system test: only the tests of a system test suite, a \
             directory with an encore.systest.json, run against the app",
        );
    }
    session
}

/// The runtime's test scopes, or an error outside test mode.
unsafe fn scopes(rt: &EncoreRuntime, out_err: *mut *mut c_char) -> Option<&TestScopes> {
    let scopes = rt.rt().test_scopes();
    if scopes.is_none() {
        set_err(
            out_err,
            "encore: not running as a test: run it with your test runner, or `encore test`",
        );
    }
    scopes
}

/// The runtime, and the scope `id` begun here and not yet ended.
unsafe fn scope_ref<'a>(
    rt: *mut EncoreRuntime,
    id: *const c_char,
    out_err: *mut *mut c_char,
) -> Option<(RuntimeRef<'a>, Arc<TestScope>)> {
    let rt = runtime_ref(rt, out_err)?;
    let id = cstr(id, out_err, "test id")?;
    let Some(scope) = held().get(id).cloned() else {
        set_err(out_err, format!("encore: the test {id:?} has ended"));
        return None;
    };
    Some((rt, scope))
}

/// Opens a handle with `f`, boxed for the caller, or NULL when `f` fails (and
/// has set `out_err`) or panics.
unsafe fn open<T>(out_err: *mut *mut c_char, f: impl FnOnce() -> Option<T>) -> *mut T {
    let mut handle = std::ptr::null_mut();
    guard(out_err, || match f() {
        Some(value) => {
            handle = Box::into_raw(Box::new(value));
            ENCORE_OK
        }
        None => ENCORE_ERR,
    });
    handle
}

/// Writes `value` as JSON to `*out`.
unsafe fn write_json(
    out: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    value: &impl Serialize,
) -> c_int {
    match serde_json::to_vec(value) {
        Ok(json) => {
            *out = buf_from_vec(json);
            ENCORE_OK
        }
        Err(err) => {
            set_err(out_err, format!("encore: cannot encode JSON: {err}"));
            ENCORE_ERR
        }
    }
}
