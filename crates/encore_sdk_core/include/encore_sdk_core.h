#ifndef ENCORE_SDK_CORE_H
#define ENCORE_SDK_CORE_H

#pragma once

/*
 * GENERATED FILE — DO NOT EDIT BY HAND.
 *
 * Regenerated from crates/encore_sdk_core/src/ffi by:
 *     cargo build -p encore-sdk-core --features ffi
 *
 * See crates/encore_sdk_core/FFI.md for the integration guide.
 */


#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>

/**
 * The server rejected the command: `out_err` holds its message.
 */
#define ENCORE_REDIS_ERROR_REPLY 1

/**
 * A transaction did not run, because a key the connection watched changed.
 */
#define ENCORE_REDIS_ABORTED 2

/**
 * The subscription is closed: there are no more messages.
 */
#define ENCORE_REDIS_CLOSED 3

/**
 * The command was refused before it was sent: `out_err` says why. See
 * [`Command::raw`], and the module docs on blocking commands.
 */
#define ENCORE_REDIS_REFUSED 4

/**
 * The call's cancel handle was cancelled before the command's reply came.
 */
#define ENCORE_REDIS_CANCELED 5

/**
 * A client for a handle that reads and writes: the database's own.
 */
#define ENCORE_REDIS_ACCESS_READ_WRITE 0

/**
 * For a handle that only reads, from a read replica if the database has a
 * read-only pool on one.
 */
#define ENCORE_REDIS_ACCESS_READ 1

/**
 * For a handle that only reads, from the primary.
 */
#define ENCORE_REDIS_ACCESS_READ_PRIMARY 2

/**
 * Reads: `SELECT`, `SHOW`. Made as the read user, or as a higher level's
 * with `readonly = 2`.
 */
#define ENCORE_CLICKHOUSE_ACCESS_READ 0

/**
 * Reads and changes to rows: `INSERT`, `ALTER … UPDATE/DELETE`.
 */
#define ENCORE_CLICKHOUSE_ACCESS_WRITE 1

/**
 * Anything on the database, its schema included.
 */
#define ENCORE_CLICKHOUSE_ACCESS_ADMIN 2

/**
 * The server refused or failed the query: `out_server_err` holds its
 * exception code and name, `out_err` its message.
 */
#define ENCORE_CLICKHOUSE_SERVER_ERROR 1

/**
 * The server can't be reached, or the database isn't configured for the
 * access asked for.
 */
#define ENCORE_CLICKHOUSE_UNAVAILABLE 2

/**
 * The call's cancel handle was cancelled.
 */
#define ENCORE_CLICKHOUSE_CANCELED 3

/**
 * The server's response couldn't be decoded.
 */
#define ENCORE_CLICKHOUSE_DECODE 4

/**
 * An argument the call can't use: a bad table name, a value the server
 * can't take as a parameter.
 */
#define ENCORE_CLICKHOUSE_INVALID_ARGUMENT 5

/**
 * Instrument kinds of [`EncoreInstrumentDesc::kind`].
 */
#define ENCORE_INSTRUMENT_COUNTER 0

#define ENCORE_INSTRUMENT_UP_DOWN_COUNTER 1

#define ENCORE_INSTRUMENT_HISTOGRAM 2

#define ENCORE_INSTRUMENT_GAUGE 3

#define ENCORE_INSTRUMENT_OBSERVABLE_COUNTER 4

#define ENCORE_INSTRUMENT_OBSERVABLE_UP_DOWN_COUNTER 5

#define ENCORE_INSTRUMENT_OBSERVABLE_GAUGE 6

/**
 * Number types of [`EncoreInstrumentDesc::number`].
 */
#define ENCORE_NUMBER_I64 0

#define ENCORE_NUMBER_U64 1

#define ENCORE_NUMBER_F64 2

/**
 * How long a collection waits for the host's collector.
 */
#define ENCORE_METRICS_COLLECT_TIMEOUT_MS 1000

/**
 * The addressed object does not exist.
 */
#define ENCORE_OBJECT_NOT_FOUND 1

/**
 * A conditional operation's precondition was not met (e.g. "must not exist").
 */
#define ENCORE_OBJECT_PRECONDITION_FAILED 2

/**
 * Retention keeps the object from being deleted or overwritten.
 */
#define ENCORE_OBJECT_RETAINED 3

/**
 * The core refused the arguments; `out_err` says why.
 */
#define ENCORE_OBJECT_INVALID_ARGUMENT 4

/**
 * The server reported an error: `out_server_err` holds it, encoded as the
 * module docs describe, and `out_err` its message.
 */
#define ENCORE_POSTGRES_SERVER_ERROR 1

/**
 * The database could not be reached: no connection, or it was lost.
 */
#define ENCORE_POSTGRES_UNAVAILABLE 2

/**
 * The call's cancel handle was cancelled before the server was involved.
 */
#define ENCORE_POSTGRES_CANCELED 3

/**
 * The isolation level of a transaction [`encore_postgres_begin`] begins: the
 * database's default, or the one named.
 */
#define ENCORE_POSTGRES_ISOLATION_DEFAULT 0

#define ENCORE_POSTGRES_ISOLATION_READ_COMMITTED 1

#define ENCORE_POSTGRES_ISOLATION_REPEATABLE_READ 2

#define ENCORE_POSTGRES_ISOLATION_SERIALIZABLE 3

/**
 * `READ ONLY`: a flag of a transaction [`encore_postgres_begin`] begins. Of
 * each pair of flags, `READ_ONLY` and `READ_WRITE`, `DEFERRABLE` and
 * `NOT_DEFERRABLE`, at most one may be set; with neither, the database's
 * default applies.
 */
#define ENCORE_POSTGRES_TX_READ_ONLY 1

/**
 * `READ WRITE`. A read access's transaction is read-only even so.
 */
#define ENCORE_POSTGRES_TX_READ_WRITE 2

/**
 * `DEFERRABLE`.
 */
#define ENCORE_POSTGRES_TX_DEFERRABLE 4

/**
 * `NOT DEFERRABLE`.
 */
#define ENCORE_POSTGRES_TX_NOT_DEFERRABLE 8

/**
 * What runs on a database's pool is for a handle that reads and writes. The
 * module docs describe what each access does.
 */
#define ENCORE_POSTGRES_ACCESS_READ_WRITE 0

/**
 * For a handle that only reads, from a read replica if the database has a
 * read-only pool on one.
 */
#define ENCORE_POSTGRES_ACCESS_READ 1

/**
 * For a handle that only reads, from the primary.
 */
#define ENCORE_POSTGRES_ACCESS_READ_PRIMARY 2

/**
 * For an admin handle on the primary.
 */
#define ENCORE_POSTGRES_ACCESS_ADMIN 3

/**
 * For an unqualified database operation on the primary.
 */
#define ENCORE_POSTGRES_ACCESS_IMPLICIT 4

/**
 * The statement was prepared, and not run: its parameters are not of the
 * types the call said. See [`encore_postgres_run`].
 */
#define ENCORE_POSTGRES_DESCRIBED 4

/**
 * The runtime gives the service no value of the secret, where the app runs
 * locally: only local development lacks one, before it is set. Nothing is
 * written to `out` or `out_err`; required secrets read it as the zero value,
 * and optional secrets read it as absent.
 */
#define ENCORE_SECRET_NOT_SET 1

/**
 * The runtime gives the service no value of the secret, and the app does not
 * run locally. `out_err` is set (`secret "Name" is not set`) so a required
 * secret can report the error, while an optional secret can recognize the
 * missing-secret case and return absent without panicking.
 */
#define ENCORE_SECRET_MISSING 2

/**
 * Pub/Sub has stopped fetching messages; those in flight are draining.
 */
#define ENCORE_SHUTDOWN_STARTED 1

/**
 * Draining is over, the app's own included when the shutdown is cooperative,
 * or the deadline passed: the infrastructure is being closed.
 */
#define ENCORE_SHUTDOWN_CLEANUP 2

/**
 * Cleanup is done; the outcome is known.
 */
#define ENCORE_SHUTDOWN_COMPLETED 3

/**
 * The shutdown completed within its deadline.
 */
#define ENCORE_SHUTDOWN_RESULT_SUCCESS 1

/**
 * The deadline passed before draining was over or cleanup was done.
 */
#define ENCORE_SHUTDOWN_RESULT_TIMEOUT 2

/**
 * Cleanup failed.
 */
#define ENCORE_SHUTDOWN_RESULT_FAILED 3

/**
 * The bit of the flags byte of an infra operation's `parent` that says the
 * bytes go on after the 25: with one byte, a length, and that many bytes,
 * the wire form of the Request Context field that holds the id of the test
 * the operation is done for. Under test, a host sets it on the parent of
 * what it does in a context holding that field: the host keeps its fields
 * to itself, so this is how the spans the core records for the operation
 * come to carry the test's id (`encore.test.id`), as the host's own do. The
 * 25 bytes are zero, but for the bit, where the operation has no span. A
 * host must never pass the bit on from a context it was handed.
 */
#define ENCORE_SPAN_PARENT_TEST 128

/**
 * The most messages a host's `deliver` hands a subscription in one call:
 * more is a handler that publishes to its own topic for ever.
 */
#define ENCORE_TEST_MAX_DELIVERIES 10000

/**
 * The test passed, for [`encore_test_set_outcome`].
 */
#define ENCORE_TEST_OUTCOME_PASSED 1

/**
 * The test failed.
 */
#define ENCORE_TEST_OUTCOME_FAILED 2

/**
 * The test was skipped.
 */
#define ENCORE_TEST_OUTCOME_SKIPPED 3

/**
 * Opaque handle to a configured object-storage bucket.
 */
typedef struct EncoreBucket EncoreBucket;

/**
 * Opaque handle that cancels the [`encore_cache_execute`] it is passed to.
 * Safe to cancel from any thread while that call runs.
 */
typedef struct EncoreCacheCancel EncoreCacheCancel;

/**
 * Opaque handle to a connection-pooled client for one Redis database.
 */
typedef struct EncoreCacheClient EncoreCacheClient;

/**
 * Opaque handle to a connection taken out of a client's pool, for what must
 * run on one connection: watching keys, then a transaction that depends on
 * them. Not for concurrent use: its commands run one at a time.
 */
typedef struct EncoreCacheConn EncoreCacheConn;

/**
 * Opaque handle to an open subscription, on a connection of its own.
 */
typedef struct EncoreCacheSubscription EncoreCacheSubscription;

/**
 * Opaque handle that cancels the call it is passed to. Safe to cancel from
 * any thread while that call runs.
 */
typedef struct EncoreClickHouseCancel EncoreClickHouseCancel;

/**
 * Opaque handle to a ClickHouse database. Thread-safe.
 */
typedef struct EncoreClickHouseDb EncoreClickHouseDb;

/**
 * Opaque handle to the rows of a running query. Its calls run one at a
 * time.
 */
typedef struct EncoreClickHouseRows EncoreClickHouseRows;

/**
 * A message delivered to a host's handler, whose outcome the host reports
 * with [`encore_pubsub_delivery_done`].
 */
typedef struct EncoreDelivery EncoreDelivery;

/**
 * Opaque streaming-download handle. See the module docs for the lifecycle.
 */
typedef struct EncoreDownloader EncoreDownloader;

/**
 * Opaque handle to a registered instrument. Safe to share across threads;
 * release with [`encore_metrics_instrument_free`].
 */
typedef struct EncoreInstrument EncoreInstrument;

/**
 * Opaque bucket-listing iterator handle.
 */
typedef struct EncoreObjectLister EncoreObjectLister;

/**
 * Opaque accumulator of a collector's observations, valid for the
 * [`EncoreMetricsCollectFn`] call it is passed to.
 */
typedef struct EncoreObserver EncoreObserver;

/**
 * Opaque handle that cancels the blocking call it is passed to. Safe to
 * cancel from any thread while that call runs.
 */
typedef struct EncorePostgresCancel EncorePostgresCancel;

/**
 * Opaque handle to a database's connection pool. Thread-safe.
 */
typedef struct EncorePostgresDb EncorePostgresDb;

/**
 * Opaque handle to the rows of a running query. Holds a pooled connection
 * until the last row is read, so that the server is never asked to cancel a
 * statement on a connection already running someone else's. Its calls run
 * one at a time.
 */
typedef struct EncorePostgresRows EncorePostgresRows;

/**
 * Opaque handle to a prepared statement, holding the connection it was
 * prepared on until it runs. Consumed by [`encore_postgres_query`] and
 * [`encore_postgres_exec`].
 */
typedef struct EncorePostgresStmt EncorePostgresStmt;

/**
 * Opaque handle to an open transaction. Its calls run one at a time.
 */
typedef struct EncorePostgresTx EncorePostgresTx;

/**
 * Opaque handle to an initialized Encore runtime.
 *
 * Created with one of the `encore_runtime_new_*` constructors and released
 * with `encore_runtime_free`. The handle is internally reference-counted and
 * safe to share across threads. All resource accessors (pubsub topics, cache
 * clients, buckets, …) ultimately resolve through this handle.
 */
typedef struct EncoreRuntime EncoreRuntime;

/**
 * Opaque streaming-upload handle. See the module docs for the lifecycle.
 */
typedef struct EncoreUploader EncoreUploader;

/**
 * Opaque version-listing iterator handle.
 */
typedef struct EncoreVersionLister EncoreVersionLister;

/**
 * An owned, heap-allocated byte buffer handed across the FFI boundary.
 *
 * The bytes are *not* NUL-terminated and may contain interior NUL bytes;
 * always use [`EncoreBuf::len`] to determine the length. Release with
 * [`encore_buf_free`]. A zeroed value (`{NULL, 0, 0}`) represents "no buffer".
 */
typedef struct EncoreBuf {
  /**
   * Pointer to the first byte, or NULL if empty.
   */
  uint8_t *data;
  /**
   * Number of valid bytes pointed to by `data`.
   */
  size_t len;
  /**
   * Allocation capacity; used internally by [`encore_buf_free`]. Do not
   * modify.
   */
  size_t cap;
} EncoreBuf;

/**
 * How a call that can block reports its result: by returning it, blocking
 * the calling thread until it has one, or asynchronously.
 *
 * With `complete` NULL (a zeroed value), the call blocks.
 *
 * Otherwise it returns at once. If it returns [`ENCORE_PENDING`], it has
 * started, and calls `complete(user_data, status)` once it has finished and
 * written its out parameters, which must therefore stay valid and writable
 * until then: memory the caller owns that the library may write from any
 * thread (for cgo, C memory, not Go memory). Any other status is the
 * call's result, its out parameters written, and `complete` is not called.
 * What the call reads from its other arguments it reads before returning.
 */
typedef struct EncoreCompletion {
  /**
   * An [`EncoreCompleteFn`], or NULL to block.
   */
  void (*complete)(void *user_data, int status);
  void *user_data;
} EncoreCompletion;

/**
 * A borrowed (caller-owned) view of a byte slice passed *into* the library.
 *
 * Used for the byte fields of a log record. The library never retains the
 * pointer beyond the duration of the call.
 */
typedef struct EncoreBytesRef {
  /**
   * Pointer to the first byte. May be NULL only when `len == 0`.
   */
  const uint8_t *data;
  /**
   * Number of bytes.
   */
  size_t len;
} EncoreBytesRef;

/**
 * One log record for [`encore_log_emit`]. Strings are UTF-8, invalid
 * sequences replaced; an empty one (`{NULL, 0}` included) is none. Passed
 * by value, so its pointers may be a cgo caller's Go memory.
 */
typedef struct EncoreLogRecord {
  /**
   * The OpenTelemetry severity number, 1–24; 0: none.
   */
  uint8_t level;
  /**
   * When the record was made; 0: now.
   */
  uint64_t time_unix_nanos;
  struct EncoreBytesRef message;
  /**
   * The logger name.
   */
  struct EncoreBytesRef logger;
  /**
   * The record's span, 25 bytes (trace id, span id, flags), or NULL.
   */
  const uint8_t *span_ctx;
  /**
   * The exception's type.
   */
  struct EncoreBytesRef exception_type;
  /**
   * The exception's message.
   */
  struct EncoreBytesRef exception_message;
  /**
   * The stack trace in the language's native format.
   */
  struct EncoreBytesRef exception_stacktrace;
  /**
   * The calling function's fully qualified name.
   */
  struct EncoreBytesRef code_function;
  /**
   * The caller's source file.
   */
  struct EncoreBytesRef code_file;
  /**
   * The caller's line; 0: none.
   */
  uint32_t code_line;
  /**
   * The caller's column; 0: none.
   */
  uint32_t code_column;
  /**
   * The runtime module a line of the runtime's own comes from. Such a
   * line logs under the runtime's logger, in place of `logger`.
   */
  struct EncoreBytesRef runtime_target;
  /**
   * A JSON object of the user's attributes, values keeping their JSON
   * types. Anything else is the string attribute `raw.attributes`.
   */
  struct EncoreBytesRef attrs_json;
} EncoreLogRecord;

/**
 * An instrument to register, in its meter's instrumentation scope.
 * Strings are UTF-8 `{ptr, len}`, empty for none.
 */
typedef struct EncoreInstrumentDesc {
  struct EncoreBytesRef scope_name;
  struct EncoreBytesRef scope_version;
  struct EncoreBytesRef scope_schema_url;
  /**
   * The scope's attributes, encoded as a JSON object.
   */
  struct EncoreBytesRef scope_attrs;
  /**
   * One of the `ENCORE_INSTRUMENT_*` constants.
   */
  uint8_t kind;
  /**
   * One of the `ENCORE_NUMBER_*` constants.
   */
  uint8_t number;
  struct EncoreBytesRef name;
  struct EncoreBytesRef unit;
  struct EncoreBytesRef description;
  /**
   * A histogram's advisory explicit bucket boundaries,
   * `boundaries_len` of them; NULL for none.
   */
  const double *boundaries;
  size_t boundaries_len;
} EncoreInstrumentDesc;

/**
 * Status code returned by fallible C-API functions. See [`ENCORE_OK`] etc.
 */
typedef int EncoreStatus;

/**
 * The host's collector: runs every observable instrument's callbacks and
 * pushes each observation into `observer` with `encore_metrics_observe_*`.
 * Called once per collection, on a thread of the runtime's own, never
 * concurrently with itself. A collection waits for it at most
 * `ENCORE_METRICS_COLLECT_TIMEOUT_MS`, then goes on without its
 * observations, as do later ones until it returns.
 */
typedef void (*EncoreMetricsCollectFn)(void *user_data, struct EncoreObserver *observer);

/**
 * Metadata describing a stored object. All string fields are owned; release
 * the whole struct with [`encore_object_attrs_free`].
 */
typedef struct EncoreObjectAttrs {
  /**
   * Object name (key). Never NULL on success.
   */
  char *name;
  /**
   * Object version, or NULL if the bucket is not versioned.
   */
  char *version;
  /**
   * Object size in bytes.
   */
  uint64_t size;
  /**
   * MIME content type, or NULL if unknown.
   */
  char *content_type;
  /**
   * Entity tag.
   */
  char *etag;
  /**
   * Cache-Control, or NULL if not set.
   */
  char *cache_control;
  /**
   * Content-Disposition, or NULL if not set.
   */
  char *content_disposition;
  /**
   * Custom metadata as a JSON object of strings. Never NULL.
   */
  char *metadata_json;
  /**
   * When this version was written, Unix milliseconds; -1 if unknown.
   */
  int64_t last_modified_ms;
  /**
   * `standard`, `infrequent`, `cold` or `auto`; NULL for a class Encore
   * doesn't model.
   */
  char *storage_class;
  /**
   * The object's own retain-until time, Unix milliseconds; -1 for none.
   */
  int64_t retain_until_ms;
} EncoreObjectAttrs;

/**
 * One stored version of an object. Release with
 * [`encore_object_version_free`].
 */
typedef struct EncoreObjectVersion {
  /**
   * Object name (key).
   */
  char *name;
  /**
   * Version, or NULL for an object in an unversioned S3 bucket.
   */
  char *version;
  /**
   * Size in bytes.
   */
  uint64_t size;
  /**
   * Entity tag.
   */
  char *etag;
  /**
   * Whether this is the live version.
   */
  bool latest;
  /**
   * When the version was written, Unix milliseconds; -1 if unknown.
   */
  int64_t last_modified_ms;
} EncoreObjectVersion;

/**
 * One entry returned while listing a bucket. Release with
 * [`encore_list_entry_free`].
 */
typedef struct EncoreListEntry {
  /**
   * Object name (key), or for a common prefix, the prefix.
   */
  char *name;
  /**
   * Object size in bytes; 0 for a prefix.
   */
  uint64_t size;
  /**
   * Entity tag; empty for a prefix.
   */
  char *etag;
  /**
   * When the object was written, Unix milliseconds; -1 for a prefix, or
   * if unknown.
   */
  int64_t last_modified_ms;
  /**
   * Whether the entry is a common prefix of a delimited listing.
   */
  bool is_prefix;
} EncoreListEntry;

/**
 * What a download's response says of the object being read. Release with
 * [`encore_download_info_free`].
 */
typedef struct EncoreDownloadInfo {
  /**
   * The entity tag of the revision the bytes are of. With `version`, it is
   * the revision an if-match precondition takes.
   */
  char *etag;
  /**
   * That revision's version, or NULL if the provider gave none.
   */
  char *version;
  /**
   * The size of the whole object in bytes, also when a range is read.
   */
  uint64_t size;
  /**
   * MIME content type, or NULL if unknown.
   */
  char *content_type;
  /**
   * When this version was written, Unix milliseconds; -1 if unknown.
   */
  int64_t last_modified_ms;
} EncoreDownloadInfo;

/**
 * One message of a batch given to [`encore_pubsub_publish_batch`]. The
 * fields are as [`encore_pubsub_publish`] takes them.
 */
typedef struct EncorePublishEntry {
  /**
   * The raw message payload.
   */
  const uint8_t *payload;
  size_t payload_len;
  /**
   * A JSON object of string→string message attributes, or NULL for none.
   */
  const char *attrs_json;
  /**
   * The message's ordering key, or NULL for none.
   */
  const char *ordering_key;
} EncorePublishEntry;

/**
 * Callback invoked by the runtime for each delivered message on a
 * subscription registered with [`encore_pubsub_subscribe`].
 *
 * All pointers passed to the callback are valid only for the duration of the
 * call; copy anything that must outlive it. The callback runs on one of the
 * runtime's threads, which run everything else too, so it must not block:
 * it hands the message to the host's own handler and returns, and the host
 * reports the handler's outcome with [`encore_pubsub_delivery_done`]. The
 * message counts as in flight until then, against the subscription's
 * concurrency limit.
 *
 * Parameters:
 * * `user_data` — the opaque pointer supplied at registration.
 * * `message_id` — the broker message id.
 * * `publish_time_unix_nano` — publish time in nanoseconds since the Unix
 *   epoch, or `-1` if outside the representable nanosecond range.
 * * `delivery_attempt` — 1-based redelivery counter.
 * * `attrs_json` — a JSON object of string→string message attributes (`"{}"`
 *   when there are none).
 * * `ordering_key` — the key it was published with, on an ordered topic, or
 *   NULL.
 * * `data` / `data_len` — the raw message body.
 * * `span_ctx` — the delivery span's 25-byte context: the parent of the
 *   handler's spans.
 * * `span_tracestate` — the W3C `tracestate` of the handler's context, NULL
 *   when it has none. It carries the propagation mark when the runtime
 *   config's `check_propagation` is on: the handler's spans inherit it, and
 *   its calls send it, as a request's would.
 * * `delivery` — the delivery, to pass to [`encore_pubsub_delivery_done`]
 *   exactly once, from any thread.
 */
typedef void (*EncoreSubscriptionCallback)(void *user_data,
                                           const char *message_id,
                                           int64_t publish_time_unix_nano,
                                           uint32_t delivery_attempt,
                                           const char *attrs_json,
                                           const char *ordering_key,
                                           const uint8_t *data,
                                           size_t data_len,
                                           const uint8_t *span_ctx,
                                           const char *span_tracestate,
                                           struct EncoreDelivery *delivery);

/**
 * Policy-filtered attributes for a server span. Release each buffer with
 * `encore_buf_free`. Empty fields are omitted from telemetry.
 */
typedef struct EncoreHttpSpanAttrs {
  /**
   * A matched route takes precedence over the handler's route, even if empty.
   */
  bool matched;
  struct EncoreBuf route;
  struct EncoreBuf path;
  struct EncoreBuf query;
  struct EncoreBuf user_agent;
} EncoreHttpSpanAttrs;

/**
 * The operation succeeded.
 */
#define ENCORE_OK 0

/**
 * The operation failed. When this is returned, the function's `out_err`
 * out-parameter (if non-NULL) has been set to an owned error string that the
 * caller must release with [`encore_string_free`].
 */
#define ENCORE_ERR -1

/**
 * The call was started and will finish asynchronously: see
 * [`EncoreCompletion`].
 */
#define ENCORE_PENDING -2

#ifdef __cplusplus
extern "C" {
#endif // __cplusplus

/**
 * Free a string previously returned by the library (including `out_err`
 * error strings). Passing NULL is a no-op.
 *
 * # Safety
 * `s` must be a pointer returned by this library and not already freed.
 */
void encore_string_free(char *s);

/**
 * Free a buffer previously returned by the library. Passing a zeroed buffer
 * (`{NULL, 0, 0}`) is a no-op.
 *
 * # Safety
 * `buf` must have been produced by this library and not already freed.
 */
void encore_buf_free(struct EncoreBuf buf);

/**
 * Serialize the routes of the services the process serves as a JSON array.
 *
 * Each element is the serde encoding of
 * [`crate::runtime_config::ApiRoute`]:
 *
 * ```json
 * {"service": "users", "path": "/users/{id}", "methods": ["GET"],
 *  "endpoint": "Get", "handler": "encore.app/users.Service.Get",
 *  "sensitive": false, "body_limit": 2097152,
 *  "tags": {"team": "auth"}, "exposed_on": ["api"],
 *  "raw": false, "stream": false}
 * ```
 *
 * `path` is in matchit syntax (`{param}`, `{*rest}`), `methods` uppercase and
 * empty for every method, and `handler` the method an API framework endpoint
 * is served by, as `<import path>.<Type>.<Method>`, empty for any other
 * endpoint, and `body_limit` the most bytes such an endpoint's request body
 * may hold, `null` for no limit. A service's process lists its own routes; one running the whole
 * app (`encore exec`, or `encore test` outside any service) every hosted service's. Like
 * [`encore_app_meta_json`](super::meta::encore_app_meta_json) it reflects the
 * *effective* runtime configuration.
 *
 * The JSON bytes are written to `*out` as an owned [`EncoreBuf`] which the
 * caller must release with [`encore_buf_free`]. The buffer is not
 * NUL-terminated.
 *
 * Returns [`ENCORE_OK`] on success, or [`ENCORE_ERR`] with `out_err` set.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `out` must point to a writable
 * [`EncoreBuf`]. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_api_routes_json(struct EncoreRuntime *rt, struct EncoreBuf *out, char **out_err);

/**
 * A new cancel handle. Free it with [`encore_cache_cancel_free`].
 */
struct EncoreCacheCancel *encore_cache_cancel_new(void);

/**
 * Cancel the call `cancel` was passed to, as the module docs describe.
 *
 * # Safety
 * `cancel` must be a handle returned by [`encore_cache_cancel_new`] and not
 * freed.
 */
void encore_cache_cancel(struct EncoreCacheCancel *cancel);

/**
 * Free a cancel handle. Passing NULL is a no-op.
 *
 * # Safety
 * `cancel` must be a handle returned by [`encore_cache_cancel_new`], not
 * already freed, and not passed to a running call.
 */
void encore_cache_cancel_free(struct EncoreCacheCancel *cancel);

/**
 * Open a connection-pooled client for the named Redis database.
 *
 * The returned handle is reusable and thread-safe; release it with
 * [`encore_cache_client_free`]. On failure returns NULL and sets `out_err`.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `cluster` must be a valid C string.
 * `out_err` must be NULL or point to a writable `char*`.
 */
struct EncoreCacheClient *encore_cache_client(struct EncoreRuntime *rt,
                                              const char *cluster,
                                              char **out_err);

/**
 * The client a handle with `access` (an `ENCORE_REDIS_ACCESS_*` constant)
 * runs its commands on, made from `client`, the database's own: see the
 * module docs. A new handle, freed with [`encore_cache_client_free`] on its
 * own; it shares `client`'s pool, or the database's read-only pool. On
 * failure returns NULL and sets `out_err`.
 *
 * # Safety
 * `client` must be a valid client handle. `out_err` must be NULL or point to
 * a writable `char*`.
 */
struct EncoreCacheClient *encore_cache_client_access(struct EncoreCacheClient *client,
                                                     int access,
                                                     char **out_err);

/**
 * Free a cache client handle. Passing NULL is a no-op.
 *
 * # Safety
 * `client` must be a handle returned by [`encore_cache_client`] and not
 * already freed.
 */
void encore_cache_client_free(struct EncoreCacheClient *client);

/**
 * The prefix every key of the database is stored under, or NULL if it has
 * none. Free it with [`encore_string_free`].
 *
 * # Safety
 * `client` must be a valid client handle, or NULL.
 */
char *encore_cache_key_prefix(struct EncoreCacheClient *client);

/**
 * The URL a client other than this one connects to the database with. It
 * connects past the key prefix. Free it with [`encore_string_free`]; NULL
 * with `out_err` set on failure.
 *
 * # Safety
 * See module-level conventions.
 */
char *encore_cache_connection_url(struct EncoreCacheClient *client, char **out_err);

/**
 * Run one command, encoded as the module docs describe, and write its reply
 * to `out_reply`. Pass NULL for `out_reply` to discard the reply.
 *
 * `cancel`, a cancel handle or NULL, ends the call with
 * [`ENCORE_REDIS_CANCELED`] once cancelled: for a command that blocks.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the
 * out pointers must then be writable as it says.
 *
 * # Safety
 * See module-level conventions. `cmd` must point to `cmd_len` readable bytes,
 * `cancel` must be NULL or a live cancel handle, and `out_reply` must be NULL
 * or point to a writable [`EncoreBuf`].
 */
int encore_cache_execute(struct EncoreCacheClient *client,
                         const uint8_t *parent,
                         const uint8_t *cmd,
                         size_t cmd_len,
                         struct EncoreCacheCancel *cancel,
                         struct EncoreBuf *out_reply,
                         char **out_err,
                         struct EncoreCompletion done);

/**
 * Run a batch of commands in one round trip — as a transaction
 * (`MULTI`/`EXEC`) if `atomic` — and write their replies to `out_reply`, as
 * one array. A command the server rejects fails alone: its reply is the
 * error. Pass NULL for `out_reply` to discard the replies.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the
 * out pointers must then be writable as it says.
 *
 * # Safety
 * See module-level conventions. `batch` must point to `batch_len` readable
 * bytes, and `out_reply` must be NULL or point to a writable [`EncoreBuf`].
 */
int encore_cache_execute_each(struct EncoreCacheClient *client,
                              const uint8_t *parent,
                              const uint8_t *batch,
                              size_t batch_len,
                              bool atomic,
                              struct EncoreBuf *out_reply,
                              char **out_err,
                              struct EncoreCompletion done);

/**
 * Take a connection out of the client's pool, writing it to `*out_conn`.
 * Return it with [`encore_cache_conn_free`].
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions. `out_conn` must be writable, as `done`
 * says.
 */
int encore_cache_acquire(struct EncoreCacheClient *client,
                         const uint8_t *parent,
                         struct EncoreCacheConn **out_conn,
                         char **out_err,
                         struct EncoreCompletion done);

/**
 * Return a connection to its pool. Keys it still watches are unwatched
 * first. Passing NULL is a no-op.
 *
 * # Safety
 * `conn` must be a handle returned by [`encore_cache_acquire`] and not
 * already freed, with no call on it in progress.
 */
void encore_cache_conn_free(struct EncoreCacheConn *conn);

/**
 * [`encore_cache_execute`], on a connection. Pass NULL for `out_reply` to
 * discard the reply.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the
 * out pointers must then be writable as it says.
 *
 * # Safety
 * See module-level conventions. `cmd` must point to `cmd_len` readable bytes,
 * and `out_reply` must be NULL or point to a writable [`EncoreBuf`].
 */
int encore_cache_conn_execute(struct EncoreCacheConn *conn,
                              const uint8_t *parent,
                              const uint8_t *cmd,
                              size_t cmd_len,
                              struct EncoreBuf *out_reply,
                              char **out_err,
                              struct EncoreCompletion done);

/**
 * [`encore_cache_execute_each`], on a connection. Returns
 * [`ENCORE_REDIS_ABORTED`], with no reply, for a transaction that did not run
 * because a watched key changed. Either way the connection watches nothing
 * afterwards. Pass NULL for `out_reply` to discard the replies.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the
 * out pointers must then be writable as it says.
 *
 * # Safety
 * See module-level conventions. `batch` must point to `batch_len` readable
 * bytes, and `out_reply` must be NULL or point to a writable [`EncoreBuf`].
 */
int encore_cache_conn_execute_each(struct EncoreCacheConn *conn,
                                   const uint8_t *parent,
                                   const uint8_t *batch,
                                   size_t batch_len,
                                   bool atomic,
                                   struct EncoreBuf *out_reply,
                                   char **out_err,
                                   struct EncoreCompletion done);

/**
 * Watch `keys`, encoded as the module docs describe: a transaction run on
 * the connection then does nothing if any of them has changed by then.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions. `keys` must point to `keys_len` readable
 * bytes.
 */
int encore_cache_conn_watch(struct EncoreCacheConn *conn,
                            const uint8_t *parent,
                            const uint8_t *keys,
                            size_t keys_len,
                            char **out_err,
                            struct EncoreCompletion done);

/**
 * Stop watching every key.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions.
 */
int encore_cache_conn_unwatch(struct EncoreCacheConn *conn,
                              const uint8_t *parent,
                              char **out_err,
                              struct EncoreCompletion done);

/**
 * Subscribe to `channels` and to the channels matching `patterns`, each
 * encoded as a list of keys (see the module docs), on a connection of its
 * own. Both are prefixed like keys, so the subscription hears only what was
 * published through this database.
 *
 * Read messages with [`encore_cache_subscription_next`]; release the handle
 * with [`encore_cache_subscription_free`]. It is written to `*out_sub`.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions. `out_sub` must be writable, as `done` says.
 */
int encore_cache_subscribe(struct EncoreCacheClient *client,
                           const uint8_t *parent,
                           const uint8_t *channels,
                           size_t channels_len,
                           const uint8_t *patterns,
                           size_t patterns_len,
                           struct EncoreCacheSubscription **out_sub,
                           char **out_err,
                           struct EncoreCompletion done);

/**
 * Wait for the next message, writing the channel it was published to
 * (without the database's prefix) and its payload. Returns
 * [`ENCORE_REDIS_CLOSED`] once the subscription is closed, whether by
 * [`encore_cache_subscription_close`] or because its connection was.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions. `out_channel` and `out_payload` must point to
 * writable [`EncoreBuf`]s, as `done` says.
 */
int encore_cache_subscription_next(struct EncoreCacheSubscription *sub,
                                   struct EncoreBuf *out_channel,
                                   struct EncoreBuf *out_payload,
                                   char **out_err,
                                   struct EncoreCompletion done);

/**
 * Close a subscription: a waiting [`encore_cache_subscription_next`], and any
 * later one, returns [`ENCORE_REDIS_CLOSED`]. Safe to call while another
 * thread waits on it, and more than once.
 *
 * # Safety
 * `sub` must be a valid subscription handle, or NULL.
 */
void encore_cache_subscription_close(struct EncoreCacheSubscription *sub);

/**
 * Free a subscription, closing its connection, which unsubscribes. Passing
 * NULL is a no-op.
 *
 * # Safety
 * `sub` must be a handle returned by [`encore_cache_subscribe`] and not
 * already freed, with no [`encore_cache_subscription_next`] in progress.
 */
void encore_cache_subscription_free(struct EncoreCacheSubscription *sub);

/**
 * Open a handle to the named database. It doesn't connect: each call is a
 * request of its own. In test mode it is the process's own instance,
 * provisioned now. A database the runtime config lacks fails each call
 * with [`ENCORE_CLICKHOUSE_UNAVAILABLE`], saying why. Release it with
 * [`encore_clickhouse_close`]. NULL with `out_err` set on failure.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be a valid C string.
 * `out_err` must be NULL or point to a writable `char*`.
 */
struct EncoreClickHouseDb *encore_clickhouse_open(struct EncoreRuntime *rt,
                                                  const char *name,
                                                  char **out_err);

/**
 * Free a database handle. Passing NULL is a no-op.
 *
 * # Safety
 * `db` must be a handle returned by [`encore_clickhouse_open`] or
 * `encore_test_clickhouse`, not already freed, and not in use by another
 * call.
 */
void encore_clickhouse_close(struct EncoreClickHouseDb *db);

/**
 * Write the URL to connect to the database with as `access`'s user, for a
 * ClickHouse client of the host's own, to `*out`, an owned C string:
 * `http[s]://user:password@host:port/database`. Fails with
 * [`ENCORE_CLICKHOUSE_UNAVAILABLE`] when the runtime config has no user for
 * the access.
 *
 * # Safety
 * `db` must be a valid database handle. `out` must point to a writable
 * `char*`. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_clickhouse_conn_string(struct EncoreClickHouseDb *db,
                                  int access,
                                  char **out,
                                  char **out_err);

/**
 * A new cancel handle. Free it with [`encore_clickhouse_cancel_free`], once
 * no call it was passed to is running.
 */
struct EncoreClickHouseCancel *encore_clickhouse_cancel_new(void);

/**
 * Cancel the call `cancel` was passed to, as the module docs describe.
 *
 * # Safety
 * `cancel` must be a handle returned by [`encore_clickhouse_cancel_new`]
 * and not freed.
 */
void encore_clickhouse_cancel(struct EncoreClickHouseCancel *cancel);

/**
 * Free a cancel handle. Passing NULL is a no-op.
 *
 * # Safety
 * `cancel` must be a handle returned by [`encore_clickhouse_cancel_new`],
 * not already freed, and not passed to a running call.
 */
void encore_clickhouse_cancel_free(struct EncoreClickHouseCancel *cancel);

/**
 * Run `sql` as a query with `params` and `settings` (encoded as the module
 * docs describe) and the query id `query_id` (a C string, or NULL for one
 * the server makes), as `access`'s user: on success writes its rows to
 * `*out_rows` and its columns to `*out_columns`. Its span is a child of
 * `parent` (the 25-byte span context, or NULL), and ends once its rows
 * are read, fail, or are freed.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions. `sql`, `params` and `settings` must point
 * to their lengths' readable bytes; the out pointers must be writable, as
 * `done` says.
 */
int encore_clickhouse_query(struct EncoreClickHouseDb *db,
                            int access,
                            const uint8_t *parent,
                            struct EncoreClickHouseCancel *cancel,
                            const uint8_t *sql,
                            size_t sql_len,
                            const uint8_t *params,
                            size_t params_len,
                            const uint8_t *settings,
                            size_t settings_len,
                            const char *query_id,
                            struct EncoreClickHouseRows **out_rows,
                            struct EncoreBuf *out_columns,
                            struct EncoreBuf *out_server_err,
                            char **out_err,
                            struct EncoreCompletion done);

/**
 * Read the next batch of rows into `*out_batch`, encoded as the module docs
 * describe. Sets `*out_done` once the last row has been read; a batch can
 * hold rows and be the last. An exception the server sent mid-stream fails
 * the call, as does a cancelled read; both close the rows.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]. The rows'
 * calls run one at a time.
 *
 * # Safety
 * See module-level conventions. `rows` must be a handle returned by
 * [`encore_clickhouse_query`] and not freed; the out pointers must be
 * writable, as `done` says.
 */
int encore_clickhouse_rows_next(struct EncoreClickHouseRows *rows,
                                struct EncoreClickHouseCancel *cancel,
                                struct EncoreBuf *out_batch,
                                bool *out_done,
                                struct EncoreBuf *out_server_err,
                                char **out_err,
                                struct EncoreCompletion done);

/**
 * Free rows, read to their end or not. Rows freed early close their
 * response: a read's query stops on the server. Does not block. Passing
 * NULL is a no-op.
 *
 * # Safety
 * `rows` must be a handle returned by [`encore_clickhouse_query`], not
 * already freed, and not in use by another call.
 */
void encore_clickhouse_rows_free(struct EncoreClickHouseRows *rows);

/**
 * Run `sql` as a statement, discarding any rows, with `params`,
 * `settings` and `query_id` as [`encore_clickhouse_query`] takes them, and
 * write what the server reports it did to `*out_summary`, encoded as the
 * module docs describe. Its span is a child of `parent`.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * As [`encore_clickhouse_query`]; `out_summary` must be writable, as `done`
 * says.
 */
int encore_clickhouse_exec(struct EncoreClickHouseDb *db,
                           int access,
                           const uint8_t *parent,
                           struct EncoreClickHouseCancel *cancel,
                           const uint8_t *sql,
                           size_t sql_len,
                           const uint8_t *params,
                           size_t params_len,
                           const uint8_t *settings,
                           size_t settings_len,
                           const char *query_id,
                           struct EncoreBuf *out_summary,
                           struct EncoreBuf *out_server_err,
                           char **out_err,
                           struct EncoreCompletion done);

/**
 * Insert `rows` (encoded as the module docs' `insert`) into `table` (a C
 * string: `table` or `db.table`), with `settings` and `query_id` as
 * [`encore_clickhouse_query`] takes them, and write what the server reports
 * it did to `*out_summary`. A column a row leaves out (tag 255) gets the
 * column's default, as a `Null` does in a column that isn't `Nullable`.
 * Its span is a child of `parent`.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * As [`encore_clickhouse_exec`]; `table` must be a valid C string.
 */
int encore_clickhouse_insert(struct EncoreClickHouseDb *db,
                             int access,
                             const uint8_t *parent,
                             struct EncoreClickHouseCancel *cancel,
                             const char *table,
                             const uint8_t *rows,
                             size_t rows_len,
                             const uint8_t *settings,
                             size_t settings_len,
                             const char *query_id,
                             struct EncoreBuf *out_summary,
                             struct EncoreBuf *out_server_err,
                             char **out_err,
                             struct EncoreCompletion done);

/**
 * The revision of a config's value now: a number that grows whenever the
 * value changes, 0 for the value the process started with.
 *
 * Writes `*out_found` = 1 and `*out_revision` when the runtime has the config,
 * and `*out_found` = 0 when it has none (its value is then the type's
 * defaults).
 *
 * # Safety
 * `rt` must be a valid runtime handle, `name` a valid C string, `out_found`
 * and `out_revision` writable. `out_err` must be NULL or point to a writable
 * `char*`.
 */
int encore_config_revision(struct EncoreRuntime *rt,
                           const char *name,
                           int *out_found,
                           uint64_t *out_revision,
                           char **out_err);

/**
 * Gives the caller a reference to the config's atomic revision counter,
 * or NULL in `*out` when the runtime has no such config. The counter starts
 * at zero. Read it only with atomic 64-bit loads, never write it, and
 * release it with [`encore_config_counter_free`] after the last read.
 *
 * # Safety
 * `rt` must be a valid runtime handle, `name` a valid C string and `out`
 * writable. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_config_counter(struct EncoreRuntime *rt,
                          const char *name,
                          const uint64_t **out,
                          char **out_err);

/**
 * Releases the caller's reference to a config's revision counter.
 *
 * # Safety
 * `counter` must be NULL or a reference returned by [`encore_config_counter`],
 * not already released or still in use.
 */
void encore_config_counter_free(const uint64_t *counter);

/**
 * A config's value now, as JSON, with a placeholder
 * (`{"$encore_secret": "<name>"}`) where each field that reads a
 * secret goes, and its revision.
 *
 * Writes `*out_found` = 0, and nothing else, when the runtime has no such
 * config. Otherwise `*out_found` = 1, `*out_revision`, and the JSON to `*out`,
 * an owned [`EncoreBuf`] the caller releases with `encore_buf_free`.
 *
 * # Safety
 * As [`encore_config_revision`]; `out` must point to a writable [`EncoreBuf`].
 */
int encore_config_get(struct EncoreRuntime *rt,
                      const char *name,
                      int *out_found,
                      uint64_t *out_revision,
                      struct EncoreBuf *out,
                      char **out_err);

/**
 * Waits until a config's revision is newer than `after`, or `timeout_ms`
 * passes, and writes the revision then to `*out_revision`: newer than `after`
 * when the value changed, not when the wait timed out.
 *
 * Blocks the calling thread, or completes through `done`: see
 * [`EncoreCompletion`].
 *
 * Fails when the runtime has no such config, which then never changes.
 *
 * # Safety
 * As [`encore_config_revision`]; `out_revision` must be writable, as `done`
 * says.
 */
int encore_config_wait(struct EncoreRuntime *rt,
                       const char *name,
                       uint64_t after,
                       uint64_t timeout_ms,
                       uint64_t *out_revision,
                       char **out_err,
                       struct EncoreCompletion done);

/**
 * Prints the runtime's own log lines from now on, with up to 256
 * ([`crate::log::PENDING_CAPACITY`]) logged before. Installs the runtime's
 * global logger if no runtime has. Needs no runtime.
 */
void encore_log_print_runtime_lines(void);

/**
 * Prints `record` as a line in the Encore log format, on the calling
 * thread.
 *
 * The record's fields are written under the format's keys and the
 * semantic conventions'. A user attribute named like a reserved key is
 * that field when valid, `raw.<key>` otherwise; one named like a key of
 * the record's own fields is `raw.<key>`. `ENCORE_LOG_FORMAT` and
 * `ENCORE_NOLOG` choose the format, as for Rust programs. Never fails.
 * Needs no runtime; safe from any thread.
 *
 * # Safety
 * Each of `record`'s byte refs must point to its length's readable bytes
 * (or be NULL with length 0), and `span_ctx` to 25 or be NULL.
 */
void encore_log_emit(struct EncoreLogRecord record);

/**
 * Serialize metadata about the running application as a JSON document.
 *
 * The document describes the application's ID, the environment, the build,
 * and the deployment. The gateways and frontends are looked up by name
 * instead, through [`encore_components_json`]. It reflects
 * the *effective* runtime configuration, which matters under `encore test` and
 * `encore exec`: there the configuration is supplied by the daemon over the
 * orchestration stream rather than through the environment, so this is the only
 * place a host can obtain it.
 *
 * The JSON bytes are written to `*out` as an owned [`EncoreBuf`] which the
 * caller must release with [`encore_buf_free`]. The buffer is not
 * NUL-terminated.
 *
 * Returns [`ENCORE_OK`] on success, or [`ENCORE_ERR`] with `out_err` set.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `out` must point to a writable
 * [`EncoreBuf`]. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_app_meta_json(struct EncoreRuntime *rt, struct EncoreBuf *out, char **out_err);

/**
 * Serialize the gateways and frontends this service is given as a JSON
 * document: the serde encoding of [`crate::meta::Components`], each keyed by
 * name. Hosts decode it once and look components up by name in it.
 *
 * The JSON bytes are written to `*out` as an owned [`EncoreBuf`] which the
 * caller must release with [`encore_buf_free`]. The buffer is not
 * NUL-terminated.
 *
 * Returns [`ENCORE_OK`] on success, or [`ENCORE_ERR`] with `out_err` set.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `out` must point to a writable
 * [`EncoreBuf`]. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_components_json(struct EncoreRuntime *rt, struct EncoreBuf *out, char **out_err);

/**
 * Write the base URL the process reaches the named service at, for
 * service-to-service calls, to `*out` as an owned C string the caller must
 * release with [`encore_string_free`]. `*out` is NULL when the runtime knows no
 * address for the service: the app has no service of that name, or the
 * process was started without the app's service discovery.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be a valid C string. `out`
 * must point to a writable `char*`. `out_err` must be NULL or point to a
 * writable `char*`.
 */
int encore_service_url(struct EncoreRuntime *rt, const char *name, char **out, char **out_err);

/**
 * Write how the Request Context field `name` travels, as the app declares
 * it, whichever process declares it: `*out_declared` is whether the runtime
 * config lists the field, and `*out_pubsub` and `*out_trace` its settings
 * (false when it is not listed).
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be a valid C string.
 * `out_declared`, `out_pubsub` and `out_trace` must point to writable
 * `bool`s. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_reqctx_field(struct EncoreRuntime *rt,
                        const char *name,
                        bool *out_declared,
                        bool *out_pubsub,
                        bool *out_trace,
                        char **out_err);

/**
 * 1 if the runtime exports metrics, 0 otherwise or for a NULL handle.
 * The result is fixed for the lifetime of the runtime.
 *
 * # Safety
 * `rt` must be NULL or a valid runtime handle.
 */
int encore_metrics_enabled(struct EncoreRuntime *rt);

/**
 * Registers the instrument `desc` and returns its handle, writing its id
 * (which its observations name) to `out_id`. An instrument identical to
 * one registered shares its aggregation; an invalid one (name, unit)
 * records nothing, as does every instrument when metrics are not
 * exported. Returns NULL on failure (`desc` malformed).
 *
 * # Safety
 * `rt` must be a valid runtime handle. Each of `desc`'s byte refs must
 * point to its length's readable bytes (or be NULL with length 0), and
 * `boundaries` to `boundaries_len` doubles or be NULL. `out_id` must be
 * writable. `out_err` must be NULL or writable.
 */
struct EncoreInstrument *encore_metrics_instrument_new(struct EncoreRuntime *rt,
                                                       struct EncoreInstrumentDesc desc,
                                                       uint32_t *out_id,
                                                       char **out_err);

/**
 * Releases an instrument. NULL is a no-op.
 *
 * # Safety
 * `instrument` must be NULL or a handle from
 * [`encore_metrics_instrument_new`], not already freed.
 */
void encore_metrics_instrument_free(struct EncoreInstrument *instrument);

/**
 * Records `value` with the attributes `(attrs, attrs_len)`, a JSON object
 * (empty for none), taken in the span `span_ctx` (25 bytes: trace id,
 * span id, flags; or NULL), which a sampled span keeps as an exemplar.
 * Never fails: a measurement the instrument cannot take is dropped (a
 * negative one for an unsigned instrument, attributes that are not a JSON
 * object, any for an observable instrument). Safe from any thread.
 *
 * # Safety
 * `instrument` must be NULL or a live handle from
 * [`encore_metrics_instrument_new`]. `(attrs, attrs_len)` must be a
 * readable byte range (NULL with length 0 for none); `span_ctx` NULL or
 * 25 readable bytes.
 */
void encore_metrics_record_i64(const struct EncoreInstrument *instrument,
                               int64_t value,
                               const uint8_t *attrs,
                               size_t attrs_len,
                               const uint8_t *span_ctx);

/**
 * [`encore_metrics_record_i64`] for a `uint64_t`.
 *
 * # Safety
 * As [`encore_metrics_record_i64`].
 */
void encore_metrics_record_u64(const struct EncoreInstrument *instrument,
                               uint64_t value,
                               const uint8_t *attrs,
                               size_t attrs_len,
                               const uint8_t *span_ctx);

/**
 * [`encore_metrics_record_i64`] for a `double`.
 *
 * # Safety
 * As [`encore_metrics_record_i64`].
 */
void encore_metrics_record_f64(const struct EncoreInstrument *instrument,
                               double value,
                               const uint8_t *attrs,
                               size_t attrs_len,
                               const uint8_t *span_ctx);

/**
 * Sets the host's collector (see [`EncoreMetricsCollectFn`]) once: fails
 * when one is set, which stays. `user_data` is passed to it verbatim and
 * must stay valid while the runtime lives. Does nothing when metrics are
 * not exported.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `out_err` must be NULL or
 * writable.
 */
EncoreStatus encore_metrics_set_collector(struct EncoreRuntime *rt,
                                          EncoreMetricsCollectFn collect,
                                          void *user_data,
                                          char **out_err);

/**
 * Observes `value` with the attributes `(attrs, attrs_len)`, a JSON object
 * (empty for none), for the observable instrument `instrument_id`.
 * Observations for any other instrument are ignored.
 *
 * # Safety
 * `observer` must be the pointer passed to the running collector.
 * `(attrs, attrs_len)` must be a readable byte range (NULL with length 0
 * for none).
 */
void encore_metrics_observe_i64(struct EncoreObserver *observer,
                                uint32_t instrument_id,
                                int64_t value,
                                const uint8_t *attrs,
                                size_t attrs_len);

/**
 * [`encore_metrics_observe_i64`] for a `uint64_t`.
 *
 * # Safety
 * As [`encore_metrics_observe_i64`].
 */
void encore_metrics_observe_u64(struct EncoreObserver *observer,
                                uint32_t instrument_id,
                                uint64_t value,
                                const uint8_t *attrs,
                                size_t attrs_len);

/**
 * [`encore_metrics_observe_i64`] for a `double`.
 *
 * # Safety
 * As [`encore_metrics_observe_i64`].
 */
void encore_metrics_observe_f64(struct EncoreObserver *observer,
                                uint32_t instrument_id,
                                double value,
                                const uint8_t *attrs,
                                size_t attrs_len);

/**
 * Open a handle to the named bucket.
 *
 * The returned handle is reusable and thread-safe; release it with
 * [`encore_objects_bucket_free`]. On failure returns NULL and sets `out_err`.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be a valid C string.
 * `out_err` must be NULL or point to a writable `char*`.
 */
struct EncoreBucket *encore_objects_bucket(struct EncoreRuntime *rt,
                                           const char *name,
                                           char **out_err);

/**
 * Free a bucket handle. Passing NULL is a no-op.
 *
 * # Safety
 * `bucket` must be a handle returned by [`encore_objects_bucket`] or
 * `encore_test_bucket`.
 */
void encore_objects_bucket_free(struct EncoreBucket *bucket);

/**
 * Free the owned strings inside an [`EncoreObjectAttrs`].
 *
 * # Safety
 * `attrs` must have been produced by this library and not already freed.
 */
void encore_object_attrs_free(struct EncoreObjectAttrs attrs);

/**
 * Free the owned strings inside an [`EncoreObjectVersion`].
 *
 * # Safety
 * `version` must have been produced by this library and not already freed.
 */
void encore_object_version_free(struct EncoreObjectVersion version);

/**
 * Free the owned strings inside an [`EncoreListEntry`].
 *
 * # Safety
 * `entry` must have been produced by this library and not already freed.
 */
void encore_list_entry_free(struct EncoreListEntry entry);

/**
 * Free the owned strings inside an [`EncoreDownloadInfo`].
 *
 * # Safety
 * `info` must have been produced by this library and not already freed.
 */
void encore_download_info_free(struct EncoreDownloadInfo info);

/**
 * Report whether an object exists. Writes the result to `*out`.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
 * pointers must then be writable as it says.
 *
 * # Safety
 * `bucket` must be valid. `object` must be a valid C string. `version` is
 * NULL or a valid C string. `out`/`out_err` must be writable.
 */
int encore_objects_exists(struct EncoreBucket *bucket,
                          const uint8_t *parent,
                          const char *object,
                          const char *version,
                          bool *out,
                          char **out_err,
                          struct EncoreCompletion done);

/**
 * Fetch an object's attributes into `*out`. Returns
 * [`ENCORE_OBJECT_NOT_FOUND`] if it does not exist.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
 * pointers must then be writable as it says.
 *
 * # Safety
 * See [`encore_objects_exists`]; `out` must point to a writable
 * [`EncoreObjectAttrs`].
 */
int encore_objects_attrs(struct EncoreBucket *bucket,
                         const uint8_t *parent,
                         const char *object,
                         const char *version,
                         struct EncoreObjectAttrs *out,
                         char **out_err,
                         struct EncoreCompletion done);

/**
 * Delete an object. Returns [`ENCORE_OBJECT_NOT_FOUND`] if it does not exist.
 *
 * `if_match_etag`, with `if_match_version` when there is one, deletes it only
 * if it is still that revision. A version without an etag is
 * [`ENCORE_OBJECT_INVALID_ARGUMENT`].
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
 * pointers must then be writable as it says.
 *
 * # Safety
 * See [`encore_objects_exists`].
 */
int encore_objects_delete(struct EncoreBucket *bucket,
                          const uint8_t *parent,
                          const char *object,
                          const char *version,
                          const char *if_match_etag,
                          const char *if_match_version,
                          char **out_err,
                          struct EncoreCompletion done);

/**
 * Generate a presigned upload URL valid for `ttl_seconds`, written to `*out`
 * as an owned C string (release with [`encore_string_free`]).
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
 * pointers must then be writable as it says.
 *
 * # Safety
 * See [`encore_objects_exists`]; `out` must point to a writable `char*`.
 */
int encore_objects_signed_upload_url(struct EncoreBucket *bucket,
                                     const uint8_t *parent,
                                     const char *object,
                                     uint64_t ttl_seconds,
                                     char **out,
                                     char **out_err,
                                     struct EncoreCompletion done);

/**
 * Generate a presigned download URL valid for `ttl_seconds`, written to
 * `*out` as an owned C string (release with [`encore_string_free`]).
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
 * pointers must then be writable as it says.
 *
 * # Safety
 * See [`encore_objects_signed_upload_url`].
 */
int encore_objects_signed_download_url(struct EncoreBucket *bucket,
                                       const uint8_t *parent,
                                       const char *object,
                                       uint64_t ttl_seconds,
                                       char **out,
                                       char **out_err,
                                       struct EncoreCompletion done);

/**
 * Return the public (CDN) URL for an object, written to `*out` as an owned C
 * string. Fails if the bucket is not public.
 *
 * # Safety
 * See [`encore_objects_signed_upload_url`].
 */
int encore_objects_public_url(struct EncoreBucket *bucket,
                              const char *object,
                              char **out,
                              char **out_err);

/**
 * Begin a streaming upload to `object`.
 *
 * `options_json` is NULL or a JSON object with any of: `contentType`,
 * `cacheControl`, `contentDisposition`, `metadata` (an object of strings),
 * `storageClass` (`standard`, `infrequent`, `cold`), `retainUntilMs`,
 * `notExists` (bool) and `ifMatch` (`{"etag", "version"}`). A failed
 * precondition is reported at completion, as
 * [`ENCORE_OBJECT_PRECONDITION_FAILED`]. Returns NULL and sets `out_err` on
 * error.
 *
 * # Safety
 * `bucket` must be valid. `object` must be a valid C string. `options_json`
 * is NULL or a valid C string. `out_err` must be writable.
 */
struct EncoreUploader *encore_objects_upload_open(struct EncoreBucket *bucket,
                                                  const uint8_t *parent,
                                                  const char *object,
                                                  const char *options_json,
                                                  char **out_err);

/**
 * Append a chunk to an in-progress upload. Waits while the upload applies
 * backpressure. If the upload has already ended, as one the core refused
 * does, waits for it and reports why, as [`encore_objects_uploader_complete`]
 * would (and then does).
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]. The
 * uploader's calls run one at a time.
 *
 * # Safety
 * `uploader` must be a valid, not-yet-completed handle. `(data, data_len)`
 * must describe a valid byte range.
 */
int encore_objects_uploader_write(struct EncoreUploader *uploader,
                                  const uint8_t *data,
                                  size_t data_len,
                                  char **out_err,
                                  struct EncoreCompletion done);

/**
 * Finish an upload: close the stream, wait for completion, and write the
 * stored object's attributes to `*out_attrs`. Consumes the upload portion of
 * the handle (you must still call [`encore_objects_uploader_free`]).
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * `uploader` must be a valid, not-yet-completed handle. `out_attrs` must point
 * to a writable [`EncoreObjectAttrs`]. `out_err` must be writable, both as
 * `done` says.
 */
int encore_objects_uploader_complete(struct EncoreUploader *uploader,
                                     struct EncoreObjectAttrs *out_attrs,
                                     char **out_err,
                                     struct EncoreCompletion done);

/**
 * Abort an in-progress upload, discarding any buffered data. Safe to call
 * instead of complete. You must still call [`encore_objects_uploader_free`].
 *
 * # Safety
 * `uploader` must be a valid handle.
 */
void encore_objects_uploader_abort(struct EncoreUploader *uploader);

/**
 * Free a streaming-upload handle, aborting it first if still in progress.
 * Passing NULL is a no-op.
 *
 * # Safety
 * `uploader` must be a handle returned by [`encore_objects_upload_open`].
 */
void encore_objects_uploader_free(struct EncoreUploader *uploader);

/**
 * Begin a download of `object`. Answers once the provider has: `*out_info` is
 * what it says of the object, and `*out` the handle its bytes are read from.
 * Returns [`ENCORE_OBJECT_NOT_FOUND`] if the object does not exist.
 *
 * Pass a negative `range_offset` to read the whole object, or an offset plus a
 * `range_length` (negative for "to the end") to read only a byte range. Pass
 * a `range_last` that is not negative to read the object's last so many
 * bytes instead.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
 * pointers must then be writable as it says.
 *
 * # Safety
 * `bucket` must be valid. `object` must be a valid C string. `version` is NULL
 * or a valid C string. `out_info` must point to a writable
 * [`EncoreDownloadInfo`], `out` to a writable handle pointer, and `out_err`
 * must be writable. Neither `*out_info` nor `*out` is written on failure.
 */
int encore_objects_download_open(struct EncoreBucket *bucket,
                                 const uint8_t *parent,
                                 const char *object,
                                 const char *version,
                                 int64_t range_offset,
                                 int64_t range_length,
                                 int64_t range_last,
                                 struct EncoreDownloadInfo *out_info,
                                 struct EncoreDownloader **out,
                                 char **out_err,
                                 struct EncoreCompletion done);

/**
 * Read up to `cap` bytes of the object into `buf`, writing the number of bytes
 * produced to `*out_n`. `*out_n == 0` with [`ENCORE_OK`] signals end of
 * stream. Blocks until data is available.
 *
 * # Safety
 * `downloader` must be a valid handle. `(buf, cap)` must describe a writable
 * byte range. `out_n`/`out_err` must be writable.
 */
int encore_objects_downloader_read(struct EncoreDownloader *downloader,
                                   uint8_t *buf,
                                   size_t cap,
                                   size_t *out_n,
                                   char **out_err);

/**
 * Read the next chunk of the object into `*out_chunk`, an owned buffer of
 * whatever size the transfer produced: what [`encore_objects_downloader_read`]
 * has buffered first, if anything. An empty chunk with [`ENCORE_OK`] signals
 * end of stream. It fails as `read` does. For a host that would rather not
 * have the library copy into its memory, which an asynchronous call cannot
 * write once it has returned.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]. The
 * downloader's calls run one at a time.
 *
 * # Safety
 * `downloader` must be a valid handle. `out_chunk` and `out_err` must be
 * writable, as `done` says.
 */
int encore_objects_downloader_next(struct EncoreDownloader *downloader,
                                   struct EncoreBuf *out_chunk,
                                   char **out_err,
                                   struct EncoreCompletion done);

/**
 * Free a streaming-download handle. Passing NULL is a no-op. Dropping it
 * before the stream is exhausted cancels the remaining transfer.
 *
 * # Safety
 * `downloader` must be a handle returned by [`encore_objects_download_open`].
 */
void encore_objects_downloader_free(struct EncoreDownloader *downloader);

/**
 * Begin listing the bucket's objects, optionally filtered by `prefix` and
 * capped at `limit` (0 means unlimited).
 *
 * # Safety
 * `bucket` must be valid. `prefix` is NULL or a valid C string. `out_err` must
 * be writable.
 */
struct EncoreObjectLister *encore_objects_list_open(struct EncoreBucket *bucket,
                                                    const uint8_t *parent,
                                                    const char *prefix,
                                                    const char *delimiter,
                                                    uint64_t limit,
                                                    char **out_err);

/**
 * Fetch the next list entry into `*out_entry`. Writes `true` to `*out_has` if
 * an entry was produced, or `false` at end of listing (in which case
 * `*out_entry` is left untouched). Waits until the next entry is available.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]. The
 * lister's calls run one at a time.
 *
 * # Safety
 * `lister` must be a valid handle. `out_entry` must point to a writable
 * [`EncoreListEntry`]. `out_has`/`out_err` must be writable, as `done` says.
 */
int encore_objects_lister_next(struct EncoreObjectLister *lister,
                               struct EncoreListEntry *out_entry,
                               bool *out_has,
                               char **out_err,
                               struct EncoreCompletion done);

/**
 * Free a bucket-listing handle. Passing NULL is a no-op.
 *
 * # Safety
 * `lister` must be a handle returned by [`encore_objects_list_open`].
 */
void encore_objects_lister_free(struct EncoreObjectLister *lister);

/**
 * Replace some of an object's attributes, and write the result to `*out`.
 *
 * `attrs_json` is a JSON object with any of `contentType`, `cacheControl`,
 * `contentDisposition` (a field left out is unchanged, `""` clears it, and
 * a cleared content type is `application/octet-stream`),
 * `metadata` (replaces the whole map), `version` and `ifMatch`.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
 * pointers must then be writable as it says.
 *
 * # Safety
 * See [`encore_objects_attrs`]; `attrs_json` is NULL or a valid C string.
 */
int encore_objects_update_attrs(struct EncoreBucket *bucket,
                                const uint8_t *parent,
                                const char *object,
                                const char *attrs_json,
                                struct EncoreObjectAttrs *out,
                                char **out_err,
                                struct EncoreCompletion done);

/**
 * Keep an object until `until_ms` (Unix milliseconds) at least, and write
 * its attributes to `*out`. A time earlier than the object's retain-until
 * time is [`ENCORE_OBJECT_INVALID_ARGUMENT`].
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
 * pointers must then be writable as it says.
 *
 * # Safety
 * See [`encore_objects_attrs`].
 */
int encore_objects_extend_retention(struct EncoreBucket *bucket,
                                    const uint8_t *parent,
                                    const char *object,
                                    const char *version,
                                    int64_t until_ms,
                                    struct EncoreObjectAttrs *out,
                                    char **out_err,
                                    struct EncoreCompletion done);

/**
 * Begin listing every stored version of the bucket's objects, optionally
 * filtered by `prefix` and capped at `limit` (0 means unlimited). Versions
 * come by name, then newest first.
 *
 * # Safety
 * `bucket` must be valid. `prefix` is NULL or a valid C string. `out_err` must
 * be writable.
 */
struct EncoreVersionLister *encore_objects_list_versions_open(struct EncoreBucket *bucket,
                                                              const uint8_t *parent,
                                                              const char *prefix,
                                                              uint64_t limit,
                                                              char **out_err);

/**
 * Fetch the next version into `*out_version`. Writes `true` to `*out_has` if
 * one was produced, or `false` at the end. Waits until the next is ready.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]. The
 * lister's calls run one at a time.
 *
 * # Safety
 * `lister` must be a valid handle. `out_version` must point to a writable
 * [`EncoreObjectVersion`]. `out_has`/`out_err` must be writable, as `done`
 * says.
 */
int encore_objects_version_lister_next(struct EncoreVersionLister *lister,
                                       struct EncoreObjectVersion *out_version,
                                       bool *out_has,
                                       char **out_err,
                                       struct EncoreCompletion done);

/**
 * Free a version-listing handle. Passing NULL is a no-op.
 *
 * # Safety
 * `lister` must be a handle returned by [`encore_objects_list_versions_open`].
 */
void encore_objects_version_lister_free(struct EncoreVersionLister *lister);

/**
 * Return the local proxy connection string for the named database, for a
 * handle with `access` (an `ENCORE_POSTGRES_ACCESS_*` constant).
 *
 * The returned string (e.g.
 * `postgresql://encore:password@/<db>?host=<socket dir>&sslmode=disable`, the
 * directory of a Unix socket; on Windows, loopback TCP:
 * `postgresql://encore:password@127.0.0.1:<port>/<db>?sslmode=disable`) is
 * written to `*out` as an owned, NUL-terminated C string that the caller must
 * release with [`encore_string_free`]. Connecting to it with a standard
 * PostgreSQL client routes through the runtime's managed proxy, which in a
 * container dials the container's infra proxy. A read access's connects as
 * the module docs describe: its session is read-only, so a write fails with
 * SQLSTATE 25006 unless SQL on it turns `default_transaction_read_only` off.
 * Through the read-only pool, its role refuses writes still.
 *
 * A connection string is returned even for databases that are not explicitly
 * configured (the proxy resolves them by name on connect), so this call
 * succeeds as long as the database name is valid UTF-8 and the access is
 * known.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be a valid C string. `out`
 * must point to a writable `char*`. `out_err` must be NULL or point to a
 * writable `char*`.
 */
int encore_postgres_proxy_conn_string(struct EncoreRuntime *rt,
                                      const char *name,
                                      int access,
                                      char **out,
                                      char **out_err);

/**
 * Open a handle to the named database's connection pool, which every handle
 * to the database shares. It connects on first use. Release the handle with
 * [`encore_postgres_close`]. NULL with `out_err` set on failure.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be a valid C string.
 * `out_err` must be NULL or point to a writable `char*`.
 */
struct EncorePostgresDb *encore_postgres_open(struct EncoreRuntime *rt,
                                              const char *name,
                                              char **out_err);

/**
 * Free a database handle. Its pool is the database's, and stays open for
 * the other handles to it. Passing NULL is a no-op.
 *
 * # Safety
 * `db` must be a handle returned by [`encore_postgres_open`], not already
 * freed, and not in use by another call.
 */
void encore_postgres_close(struct EncorePostgresDb *db);

/**
 * A new cancel handle. Free it with [`encore_postgres_cancel_free`], once no
 * call it was passed to is running.
 */
struct EncorePostgresCancel *encore_postgres_cancel_new(void);

/**
 * Cancel the call `cancel` was passed to, as the module docs describe.
 *
 * # Safety
 * `cancel` must be a handle returned by [`encore_postgres_cancel_new`] and
 * not freed.
 */
void encore_postgres_cancel(struct EncorePostgresCancel *cancel);

/**
 * Free a cancel handle. Passing NULL is a no-op.
 *
 * # Safety
 * `cancel` must be a handle returned by [`encore_postgres_cancel_new`], not
 * already freed, and not passed to a running call.
 */
void encore_postgres_cancel_free(struct EncorePostgresCancel *cancel);

/**
 * Prepare `query` on a connection of the pool `db`, or of the transaction
 * `tx` (exactly one of them not NULL), and describe it: on success writes
 * the statement to `*out_stmt` and its description to `*out_desc`. The
 * statement's query span starts here, a child of `parent` (the 25-byte span
 * context, or NULL), or of the transaction's span.
 *
 * On `db`, the connection is one for `access`, an `ENCORE_POSTGRES_ACCESS_*`
 * constant (see the module docs). `tx` ignores it: the transaction runs as
 * it was begun.
 *
 * A connection keeps the statements prepared on it, so preparing a query
 * it ran before costs no round trip.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions. `query` must point to `query_len` readable
 * bytes; the out pointers must be writable, as `done` says.
 */
int encore_postgres_prepare(struct EncorePostgresDb *db,
                            struct EncorePostgresTx *tx,
                            int access,
                            const uint8_t *parent,
                            struct EncorePostgresCancel *cancel,
                            const uint8_t *query,
                            size_t query_len,
                            struct EncorePostgresStmt **out_stmt,
                            struct EncoreBuf *out_desc,
                            struct EncoreBuf *out_server_err,
                            char **out_err,
                            struct EncoreCompletion done);

/**
 * Prepare `query`, as [`encore_postgres_prepare`] does, and run it with
 * `params` at once, as [`encore_postgres_query`] (and then
 * [`encore_postgres_rows_next`]) or, if `exec`, [`encore_postgres_exec`]
 * do: one call, where those are two or three.
 *
 * `params` must be encoded for parameters of the types `param_oids` (`nparams`
 * of them) names, as a description of the query from before says, and
 * `params_known` set. If the statement's parameters are of those types, it
 * runs, and the call returns [`ENCORE_OK`] with, for a query, its
 * description in `*out_desc`, its first batch of rows in `*out_batch`, and
 * `*out_done` and `*out_rows_affected` set as `encore_postgres_rows_next`
 * sets them; `*out_rows` holds the rows to read on, or NULL if the batch is
 * the last. For `exec`, `*out_rows_affected` holds the number of rows it
 * affected.
 *
 * Otherwise, or without `params_known`, it returns
 * [`ENCORE_POSTGRES_DESCRIBED`] with the prepared statement in `*out_stmt`
 * and its description in `*out_desc`: encode the parameters for it and run
 * it with `encore_postgres_query` or `encore_postgres_exec`, or free it.
 *
 * Should a statement the connection kept prove stale, as when a migration
 * changed a table it reads, it is prepared again and run once more, if its
 * parameters are still of the types `params` is encoded for; the returned
 * description is the new one.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions, and [`encore_postgres_prepare`]'s.
 * `param_oids` must point to `nparams` readable values, and `params` to
 * `params_len` readable bytes; the out pointers must be writable, as `done`
 * says.
 */
int encore_postgres_run(struct EncorePostgresDb *db,
                        struct EncorePostgresTx *tx,
                        int access,
                        const uint8_t *parent,
                        struct EncorePostgresCancel *cancel,
                        const uint8_t *query,
                        size_t query_len,
                        bool params_known,
                        const uint32_t *param_oids,
                        size_t nparams,
                        const uint8_t *params,
                        size_t params_len,
                        bool exec,
                        struct EncorePostgresStmt **out_stmt,
                        struct EncoreBuf *out_desc,
                        struct EncorePostgresRows **out_rows,
                        struct EncoreBuf *out_batch,
                        bool *out_done,
                        uint64_t *out_rows_affected,
                        struct EncoreBuf *out_server_err,
                        char **out_err,
                        struct EncoreCompletion done);

/**
 * Free a statement without running it, as when its parameters could not be
 * encoded. Its span ends, failed with `reason` (a C string, or NULL for
 * none). Passing NULL is a no-op.
 *
 * # Safety
 * `stmt` must be a handle returned by [`encore_postgres_prepare`] and not
 * already consumed. `reason` must be NULL or a valid C string.
 */
void encore_postgres_stmt_free(struct EncorePostgresStmt *stmt, const char *reason);

/**
 * Run a prepared statement with `params`, encoded as the module docs
 * describe, and write its rows to `*out_rows`. Consumes `stmt`, whatever the
 * result. The statement's span ends once it has started.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions. `stmt` must be a handle returned by
 * [`encore_postgres_prepare`] and not already consumed; `params` must point
 * to `params_len` readable bytes; the out pointers must be writable, as
 * `done` says.
 */
int encore_postgres_query(struct EncorePostgresStmt *stmt,
                          struct EncorePostgresCancel *cancel,
                          const uint8_t *params,
                          size_t params_len,
                          struct EncorePostgresRows **out_rows,
                          struct EncoreBuf *out_server_err,
                          char **out_err,
                          struct EncoreCompletion done);

/**
 * Run a prepared statement with `params`, discarding any rows, and write the
 * number of rows it affected to `*out_rows_affected`. Consumes `stmt`,
 * whatever the result. The statement's span ends once it has finished.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * As [`encore_postgres_query`]; `out_rows_affected` must be writable.
 */
int encore_postgres_exec(struct EncorePostgresStmt *stmt,
                         struct EncorePostgresCancel *cancel,
                         const uint8_t *params,
                         size_t params_len,
                         uint64_t *out_rows_affected,
                         struct EncoreBuf *out_server_err,
                         char **out_err,
                         struct EncoreCompletion done);

/**
 * Read the next batch of rows into `*out_batch`, encoded as the module docs
 * describe. Once the last row has been read, sets `*out_done` and
 * `*out_rows_affected`, and returns the connection to the pool; a batch can
 * hold rows and be the last.
 *
 * The rows of a statement run in a transaction are closed when it ends:
 * reading them on fails.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions. `rows` must be a handle returned by
 * [`encore_postgres_query`] or [`encore_postgres_run`] and not freed; the
 * out pointers must be writable, as `done` says.
 */
int encore_postgres_rows_next(struct EncorePostgresRows *rows,
                              struct EncorePostgresCancel *cancel,
                              struct EncoreBuf *out_batch,
                              bool *out_done,
                              uint64_t *out_rows_affected,
                              struct EncoreBuf *out_server_err,
                              char **out_err,
                              struct EncoreCompletion done);

/**
 * Free rows, read to their end or not. Does not block.
 *
 * Rows freed before their end hold their pooled connection until the server
 * has finished the statement: the rest are read and discarded, and if that
 * takes long, the server is asked to cancel it. So the connection returns to
 * the pool idle. Rows of a transaction's statement are dropped: what runs
 * next in the transaction waits for the statement to finish.
 *
 * Passing NULL is a no-op.
 *
 * # Safety
 * `rows` must be a handle returned by [`encore_postgres_query`], not already
 * freed, and not in use by another call.
 */
void encore_postgres_rows_free(struct EncorePostgresRows *rows);

/**
 * Begin a transaction on a connection of its own from `db`'s pool, for
 * `access` (an `ENCORE_POSTGRES_ACCESS_*` constant: a read one's transaction
 * is read-only), and write it to `*out_tx`. `isolation` (an
 * `ENCORE_POSTGRES_ISOLATION_*` constant) and `flags` (`ENCORE_POSTGRES_TX_*`
 * flags) say how it runs. Its span is a child of `parent`, and parents the
 * queries run in it. End it with [`encore_postgres_commit`] or
 * [`encore_postgres_rollback`]; freeing it with [`encore_postgres_tx_free`]
 * otherwise rolls it back.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions. `out_tx` must be writable, as `done` says.
 */
int encore_postgres_begin(struct EncorePostgresDb *db,
                          int access,
                          int isolation,
                          uint32_t flags,
                          const uint8_t *parent,
                          struct EncorePostgresCancel *cancel,
                          struct EncorePostgresTx **out_tx,
                          struct EncoreBuf *out_server_err,
                          char **out_err,
                          struct EncoreCompletion done);

/**
 * Commit the transaction and free its handle, whatever the result. Its rows
 * not read to their end are closed first, discarding the rest: the commit
 * does not wait for them to be read.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`].
 *
 * # Safety
 * See module-level conventions. `tx` must be a handle returned by
 * [`encore_postgres_begin`] and not already freed.
 */
int encore_postgres_commit(struct EncorePostgresTx *tx,
                           struct EncoreBuf *out_server_err,
                           char **out_err,
                           struct EncoreCompletion done);

/**
 * Roll the transaction back and free its handle, whatever the result.
 *
 * # Safety
 * As [`encore_postgres_commit`].
 */
int encore_postgres_rollback(struct EncorePostgresTx *tx,
                             struct EncoreBuf *out_server_err,
                             char **out_err,
                             struct EncoreCompletion done);

/**
 * Free a transaction handle, rolling the transaction back if it has not
 * ended, once its open rows are closed. Does not block. Statements prepared
 * in it and not yet run then fail as run in a closed transaction: they do not
 * keep it open. Passing NULL is a no-op.
 *
 * # Safety
 * `tx` must be a handle returned by [`encore_postgres_begin`], not already
 * freed, and not in use by another call.
 */
void encore_postgres_tx_free(struct EncorePostgresTx *tx);

/**
 * Publish a message to a topic.
 *
 * `parent` is the host's active span context (25 bytes) or NULL; the publish
 * span is its child, or a root without one.
 *
 * `payload` / `payload_len` is the raw message payload; it is delivered to
 * subscribers verbatim (the runtime does not inspect it). `attrs_json` is a
 * JSON object of string→string message attributes, or NULL for none.
 * `ordering_key` is the message's ordering key, which an ordered topic's
 * message needs and an unordered topic's cannot have, or NULL for none. On
 * success the broker-assigned message id is written to `*out_message_id` as
 * an owned C string the caller must release with [`encore_string_free`].
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
 * pointers must then be writable as it says.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `parent` must be NULL or point to 25
 * readable bytes. `topic` must be a valid C string. `(payload, payload_len)` must describe a valid byte range. `attrs_json`
 * and `ordering_key` must each be NULL or a valid C string. `out_message_id`
 * and `out_err` must each be NULL or point to a writable `char*`.
 */
int encore_pubsub_publish(struct EncoreRuntime *rt,
                          const uint8_t *parent,
                          const char *topic,
                          const uint8_t *payload,
                          size_t payload_len,
                          const char *attrs_json,
                          const char *ordering_key,
                          char **out_message_id,
                          char **out_err,
                          struct EncoreCompletion done);

/**
 * Publish up to [`MAX_BATCH_SIZE`](crate::pubsub::MAX_BATCH_SIZE) messages
 * (1000) to a topic.
 *
 * It is not atomic. On return `out_ids[i]` holds message `i`'s id, or NULL
 * if it was not published, in which case `out_errs[i]` holds why; each is
 * an owned C string to release with [`encore_string_free`]. The messages of
 * one ordering key are published in order, and once one fails the later
 * ones are not published. It returns `ENCORE_ERR`, with `out_err` set and
 * nothing published, only when the batch as a whole is refused: an invalid
 * argument or more than 1000 messages. A topic that is not configured
 * refuses each message on its own, as it does a single publish.
 *
 * Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
 * pointers must then be writable as it says.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `parent` must be NULL or point to 25
 * readable bytes. `topic` must be a valid C string. `entries` must point to `count` readable entries, each valid as
 * [`encore_pubsub_publish`] requires of its arguments, unless `count` is 0.
 * `out_ids` and `out_errs` must each point to `count` writable `char*`.
 * `out_err` must be NULL or point to a writable `char*`.
 */
int encore_pubsub_publish_batch(struct EncoreRuntime *rt,
                                const uint8_t *parent,
                                const char *topic,
                                const struct EncorePublishEntry *entries,
                                size_t count,
                                char **out_ids,
                                char **out_errs,
                                char **out_err,
                                struct EncoreCompletion done);

/**
 * Report a delivered message's outcome: `0` acknowledges it, any other value
 * negatively acknowledges it (the broker redelivers it as its retry policy
 * says). Frees `delivery`. Does not block.
 *
 * # Safety
 * `delivery` must be one a subscription callback was given, and not already
 * done.
 */
void encore_pubsub_delivery_done(struct EncoreDelivery *delivery, int status);

/**
 * Register a handler for a subscription and start consuming messages.
 *
 * `callback` is invoked once per delivered message (see
 * [`EncoreSubscriptionCallback`]); `user_data` is passed through to it
 * verbatim and must remain valid until the runtime shuts down. The call
 * returns once the subscription has been established; message delivery then
 * proceeds asynchronously on the runtime's thread pool.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `topic` and `subscription` must be
 * valid C strings. `user_data` is opaque and must outlive the subscription.
 * `out_err` must be NULL or point to a writable `char*`.
 */
int encore_pubsub_subscribe(struct EncoreRuntime *rt,
                            const char *topic,
                            const char *subscription,
                            EncoreSubscriptionCallback callback,
                            void *user_data,
                            char **out_err);

/**
 * Says the app has started its subscriptions: shortly after, the runtime
 * logs a warning for each subscription of the process's service that has no
 * handler. It also checks a while after it starts, for an app that never
 * calls this.
 *
 * # Safety
 * `rt` must be a valid runtime handle.
 */
void encore_pubsub_subscriptions_started(struct EncoreRuntime *rt);

/**
 * Redact telemetry with the effective runtime policy. The owned output must
 * be released with `encore_buf_free`.
 *
 * # Safety
 * The runtime and slices must be valid for the call; out must be writable.
 * out_err must be null or writable.
 */
int encore_redact(struct EncoreRuntime *rt,
                  struct EncoreBytesRef spec,
                  struct EncoreBytesRef payload,
                  struct EncoreBuf *out,
                  char **out_err);

/**
 * Resolve the URL and optional User-Agent against one HTTP redaction policy.
 * An invalid User-Agent is omitted independently of URL redaction.
 *
 * # Safety
 * The runtime and input slices must be valid for the call. `out` must be
 * writable and `out_err` must be null or writable.
 */
int encore_redact_http_span(struct EncoreRuntime *rt,
                            struct EncoreBytesRef method,
                            struct EncoreBytesRef target,
                            struct EncoreBytesRef user_agent,
                            struct EncoreHttpSpanAttrs *out,
                            char **out_err);

/**
 * Create a runtime from the ambient Encore environment.
 *
 * Reads the runtime configuration from the standard Encore environment
 * variables (`ENCORE_RUNTIME_CONFIG`, `ENCORE_INFRA_CONFIG_PATH`, …), exactly
 * as the first-party Encore runtimes do. This is the simplest entry point when
 * the process is launched by Encore's supervisor.
 *
 * On success returns a non-NULL [`EncoreRuntime`] handle and writes nothing to
 * `out_err`. On failure returns NULL and, if `out_err` is non-NULL, writes an
 * owned error string the caller must release with [`encore_string_free`].
 *
 * # Safety
 * `out_err` must be NULL or a valid pointer to a writable `char*`.
 */
struct EncoreRuntime *encore_runtime_new_from_env(char **out_err);

/**
 * Create a runtime from explicit, caller-supplied configuration.
 *
 * `runtime_config` / `runtime_config_len` is a serialized
 * `encore.runtime.v1.RuntimeConfig` protobuf.
 *
 * On success returns a non-NULL handle. On failure returns NULL and writes an
 * owned error string to `out_err` (when non-NULL).
 *
 * # Safety
 * `(runtime_config, runtime_config_len)` must describe a valid,
 * fully-initialized byte range (or be `(NULL, 0)` for an empty message).
 * `out_err` must be NULL or point to a writable `char*`.
 */
struct EncoreRuntime *encore_runtime_new_from_config(const uint8_t *runtime_config,
                                                     size_t runtime_config_len,
                                                     char **out_err);

/**
 * Block the calling thread until the process receives a shutdown signal, then
 * gracefully drain pubsub subscriptions, flush observability data, and call
 * `exit(0)`.
 *
 * This is the "run forever" entry point for processes whose lifetime is owned
 * entirely by the Encore runtime. Hosts that manage their own shutdown
 * lifecycle (such as the Go SDK, which has its own signal handling) should
 * instead drive the shutdown with [`super::shutdown`] and never call this
 * function. **This function does not return.**
 *
 * # Safety
 * `rt` must be a valid runtime handle.
 */
void encore_runtime_run_blocking(struct EncoreRuntime *rt);

/**
 * Free a runtime handle created by one of the `encore_runtime_new_*`
 * constructors. Passing NULL is a no-op. After this call the handle and every
 * resource handle derived from it are invalid.
 *
 * # Safety
 * `rt` must be a handle returned by this library and not already freed, and no
 * other thread may use it concurrently with this call.
 */
void encore_runtime_free(struct EncoreRuntime *rt);

/**
 * Resolve the value of the secret `name` given to the service this process
 * hosts, whatever its scope.
 *
 * Secrets are resolved lazily and cached, exactly as the rest of the runtime
 * resolves them (embedded value, environment variable, base64/gzip decoding,
 * and JSON sub-key extraction are all handled internally). The resolved bytes
 * are written to `*out` as an owned [`EncoreBuf`] which the caller must
 * release with [`encore_buf_free`].
 *
 * Returns:
 * * [`ENCORE_OK`] — the secret exists and was resolved; `*out` holds its
 *   (possibly empty) value.
 * * [`ENCORE_SECRET_NOT_SET`] — the service is given no value of the secret,
 *   and the app runs locally; neither `*out` nor `out_err` is set.
 * * [`ENCORE_SECRET_MISSING`] — the service is given no value of the secret,
 *   and the app does not run locally; `out_err` is set.
 * * [`ENCORE_ERR`] — the secret could not be resolved; `out_err` is set.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be a valid C string. `out`
 * must point to a writable [`EncoreBuf`]. `out_err` must be NULL or point to a
 * writable `char*`.
 */
int encore_secret_get(struct EncoreRuntime *rt,
                      const char *name,
                      struct EncoreBuf *out,
                      char **out_err);

/**
 * Begin the graceful shutdown, and arm a safety net that exits the process
 * if it is still running long after the shutdown deadline. Only the first
 * call has an effect; it chooses whether the shutdown is `cooperative`: if
 * so, cleanup waits for [`encore_shutdown_mark_application_drained`], or the
 * deadline.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `out_err` must be NULL or point to a
 * writable `char*`.
 */
int encore_shutdown_begin(struct EncoreRuntime *rt, bool cooperative, char **out_err);

/**
 * Tell the runtime the app has drained its own work, so a cooperative
 * shutdown's cleanup may proceed.
 *
 * # Safety
 * `rt` must be a valid runtime handle.
 */
void encore_shutdown_mark_application_drained(struct EncoreRuntime *rt);

/**
 * Block until the shutdown has reached `phase`: one of
 * [`ENCORE_SHUTDOWN_STARTED`], [`ENCORE_SHUTDOWN_CLEANUP`] and
 * [`ENCORE_SHUTDOWN_COMPLETED`]. For the last, `*out_code` (when non-NULL) is
 * the process exit code: 0 when the shutdown completed within its deadline,
 * else 1.
 *
 * Fails if the shutdown has not begun.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `out_code` must be NULL or point to a
 * writable `int`. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_shutdown_wait(struct EncoreRuntime *rt, uint8_t phase, int *out_code, char **out_err);

/**
 * Stop waiting for what is still draining, the app's own work and Pub/Sub
 * handlers alike, and proceed to cleanup now. Handlers still running are not
 * stopped, and the outcome is not changed by itself. Repeated calls are
 * harmless.
 *
 * In a gateway program that owns the container's external port, whose
 * gateway drains before the shutdown proceeds, the first call ends that
 * drain instead: the gateway stops taking requests and finishes those it
 * took, as on the second signal to the container's gateway process.
 *
 * Fails if the shutdown has not begun.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `out_err` must be NULL or point to a
 * writable `char*`.
 */
int encore_shutdown_force_cleanup(struct EncoreRuntime *rt, char **out_err);

/**
 * The shutdown's outcome: one of [`ENCORE_SHUTDOWN_RESULT_SUCCESS`],
 * [`ENCORE_SHUTDOWN_RESULT_TIMEOUT`] and [`ENCORE_SHUTDOWN_RESULT_FAILED`], or
 * 0 while it is not yet known. A timeout is known as soon as the deadline
 * passes, before cleanup is done.
 *
 * # Safety
 * `rt` must be NULL or a valid runtime handle.
 */
uint8_t encore_shutdown_result(struct EncoreRuntime *rt);

/**
 * Block the calling thread until the process that started this one asks it
 * to stop, then write 1 to `*out_requested`: on Windows, where there is no
 * SIGTERM, by setting the event `ENCORE_STOP_EVENT` names. Write 0 at once
 * when there is no such request to wait for: on Unix, where the stop is
 * SIGTERM, and when the process was started without a stop event (not by
 * the daemon, or by one from before it).
 *
 * Waiting tells the daemon that the process takes the event as its stop, so
 * that it asks through the event alone, and not with Ctrl-Break: call it only
 * to take a request as SIGTERM is taken, beginning the shutdown. Call it on
 * a thread of its own (a goroutine, a Python thread); it does not need the
 * runtime, and every call waits for the same request.
 *
 * # Safety
 * `out_requested` must point to a writable `int`. `out_err` must be NULL or
 * point to a writable `char*`.
 */
int encore_stop_requested_wait(int *out_requested, char **out_err);

/**
 * Start a span.
 *
 * `kind` is the packed span kind (INTERNAL=0 SERVER=1 CLIENT=2 PRODUCER=3
 * CONSUMER=4). `parent` is the parent's 25-byte context or NULL for a root;
 * `tracestate` its W3C tracestate or NULL. `start_unix_nanos` is the start
 * time, 0 for now. `(packed, packed_len)` holds the instrumentation scope,
 * start attributes, and links in the packed layout. Of the attributes, all
 * the runtime reads is `encore.endpoint.name` on a span that roots a trace,
 * which picks the trace's sampling rule: a host may leave the rest, and the
 * links, to the span's end, which records them.
 *
 * On success writes the span's 25-byte context to `out_ctx`, its tracestate
 * to `*out_tracestate` (owned; release with [`encore_string_free`]) and its
 * clocks to `*out_start_unix` / `*out_start_mono`. End it with
 * [`encore_span_end`], passing them back in the packed buffer.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be a valid C string.
 * `parent` must be NULL or point to 25 readable bytes; `tracestate` NULL or a
 * valid C string. `(packed, packed_len)` must describe a valid byte range.
 * `out_ctx` must point to 25 writable bytes; the other out-parameters must be
 * writable. `out_err` must be NULL or point to a writable `char*`.
 */
EncoreStatus encore_span_start(struct EncoreRuntime *rt,
                               const char *name,
                               uint8_t kind,
                               const uint8_t *parent,
                               const char *tracestate,
                               uint64_t start_unix_nanos,
                               const uint8_t *packed,
                               size_t packed_len,
                               uint8_t *out_ctx,
                               char **out_tracestate,
                               uint64_t *out_start_unix,
                               uint64_t *out_start_mono,
                               char **out_err);

/**
 * End a span started with [`encore_span_start`]. `(packed, len)` is the
 * finished span in the packed layout.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `(packed, len)` must describe a valid
 * byte range. `out_err` must be NULL or point to a writable `char*`.
 */
EncoreStatus encore_span_end(struct EncoreRuntime *rt,
                             const uint8_t *packed,
                             size_t len,
                             char **out_err);

/**
 * The number of telemetry items dropped because a queue was full; 0 for a
 * NULL handle.
 *
 * # Safety
 * `rt` must be NULL or a valid runtime handle.
 */
uint64_t encore_telemetry_dropped(struct EncoreRuntime *rt);

/**
 * Create a runtime from the ambient Encore environment, as
 * [`encore_runtime_new_from_env`](super::runtime::encore_runtime_new_from_env)
 * does, for a process the host found is a test runner's (`go test`'s). Such a
 * process is in test mode without `encore test`, unless `ENCORE_TEST` is `0`,
 * `ENCORE_EXEC` is set or the environment gives it a runtime config: the core
 * decides.
 *
 * # Safety
 * `out_err` must be NULL or a valid pointer to a writable `char*`.
 */
struct EncoreRuntime *encore_runtime_new_for_test_runner(char **out_err);

/**
 * 1 when each test can have infrastructure of its own (the runtime is in test
 * mode), 0 otherwise or for a NULL handle.
 *
 * # Safety
 * `rt` must be NULL or a valid runtime handle.
 */
int encore_test_scopes_enabled(struct EncoreRuntime *rt);

/**
 * What the app's `.env` files set for a test process, for the host to set
 * those its environment lacks: `encore test` started it with them, a test
 * runner did not. Written to `*out` as a JSON array of `[name, value]` pairs,
 * in order, empty outside test mode; release it with [`encore_buf_free`].
 *
 * # Safety
 * `rt` must be a valid runtime handle. `out` must point to a writable
 * [`EncoreBuf`]. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_test_dotenv(struct EncoreRuntime *rt, struct EncoreBuf *out, char **out_err);

/**
 * Begin a test: a scope with no resources yet, each provisioned when the test
 * first asks for it. `name`, or NULL, is for diagnostics only. On success the
 * scope's id is written to `*out_id`, an owned C string to release with
 * [`encore_string_free`]. Fails outside test mode.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be NULL or a valid C
 * string. `out_id` must point to a writable `char*`. `out_err` must be NULL or
 * point to a writable `char*`.
 */
int encore_test_begin(struct EncoreRuntime *rt, const char *name, char **out_id, char **out_err);

/**
 * End the test `id`: its instances are released, once nothing opened on them
 * is in use. Free the handles opened for it first. An id not begun, or ended
 * already, is a no-op.
 *
 * # Safety
 * `rt` must be NULL or a valid runtime handle, and `id` NULL or a valid C
 * string.
 */
void encore_test_end(struct EncoreRuntime *rt, const char *id);

/**
 * Make the test `id`'s resources start from the fixture `fixture`, or from
 * their initial state for NULL. The fixture must be built already (see
 * [`encore_test_fixture_acquire`]). Fails once the test has used a resource,
 * unless it is what they started from.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` must be a valid C string and
 * `fixture` NULL or one. `out_err` must be NULL or point to a writable
 * `char*`.
 */
int encore_test_use_fixture(struct EncoreRuntime *rt,
                            const char *id,
                            const char *fixture,
                            char **out_err);

/**
 * Ask for the fixture `name`, which starts from the fixture `parent`, or
 * from nothing for NULL. Blocks while another process builds it.
 *
 * Writes NULL to `*out_build_id` when the fixture is built. Otherwise the
 * caller is to build it: `*out_build_id` is the id of a scope starting from
 * `parent`, an owned C string, to run the fixture's setup with, then
 * [`encore_test_fixture_save`] — or [`encore_test_fixture_fail`] and
 * [`encore_test_end`] if the setup fails.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be a valid C string and
 * `parent` NULL or one. `out_build_id` must point to a writable `char*`.
 * `out_err` must be NULL or point to a writable `char*`.
 */
int encore_test_fixture_acquire(struct EncoreRuntime *rt,
                                const char *name,
                                const char *parent,
                                char **out_build_id,
                                char **out_err);

/**
 * Save what the setup left in the resources of the scope `id` as the fixture
 * `name`. They are the fixture's from then on, and the scope is ended without
 * releasing them: free the handles opened for it first. Blocks until the
 * daemon has saved them.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` and `id` must be valid C
 * strings. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_test_fixture_save(struct EncoreRuntime *rt,
                             const char *name,
                             const char *id,
                             char **out_err);

/**
 * Give up building the fixture `name`, with the reason to show whoever is
 * waiting for it.
 *
 * # Safety
 * `rt` must be NULL or a valid runtime handle; `name` and `message` NULL or
 * valid C strings.
 */
void encore_test_fixture_fail(struct EncoreRuntime *rt, const char *name, const char *message);

/**
 * Open the test `id`'s pool for the database `name`, on an instance of it
 * provisioned for the test when first asked for: a handle as
 * `encore_postgres_open` returns, to free with `encore_postgres_close`.
 * Blocks while the daemon provisions it. On failure returns NULL and sets
 * `out_err`.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` and `name` must be valid C
 * strings. `out_err` must be NULL or point to a writable `char*`.
 */
struct EncorePostgresDb *encore_test_postgres(struct EncoreRuntime *rt,
                                              const char *id,
                                              const char *name,
                                              char **out_err);

/**
 * The connection string of the test `id`'s instance of the database `name`,
 * for `access` (an `ENCORE_POSTGRES_ACCESS_*`), as
 * `encore_postgres_proxy_conn_string` gives the app's. Provisions the
 * instance if the test has none yet. Written to `*out`, an owned C string.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` and `name` must be valid C
 * strings. `out` must point to a writable `char*`. `out_err` must be NULL or
 * point to a writable `char*`.
 */
int encore_test_postgres_conn_string(struct EncoreRuntime *rt,
                                     const char *id,
                                     const char *name,
                                     int access,
                                     char **out,
                                     char **out_err);

/**
 * Open a handle to the test `id`'s instance of the ClickHouse database
 * `name`, provisioned (and migrated) for the test when first asked for: a
 * handle as `encore_clickhouse_open` returns, to free with
 * `encore_clickhouse_close`. Its connection strings are the instance's.
 * Blocks while the daemon provisions it. On failure returns NULL and sets
 * `out_err`.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` and `name` must be valid C
 * strings. `out_err` must be NULL or point to a writable `char*`.
 */
struct EncoreClickHouseDb *encore_test_clickhouse(struct EncoreRuntime *rt,
                                                  const char *id,
                                                  const char *name,
                                                  char **out_err);

/**
 * Open a client for the test `id`'s instance of the Redis database `name`,
 * provisioned for the test when first asked for: with keys and channels no
 * other test sees. A handle as `encore_cache_client` returns, to free with
 * `encore_cache_client_free`. On failure returns NULL and sets `out_err`.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` and `name` must be valid C
 * strings. `out_err` must be NULL or point to a writable `char*`.
 */
struct EncoreCacheClient *encore_test_redis(struct EncoreRuntime *rt,
                                            const char *id,
                                            const char *name,
                                            char **out_err);

/**
 * Open the test `id`'s instance of the bucket `name`, provisioned for the
 * test when first asked for: a handle as `encore_objects_bucket` returns, to
 * free with `encore_objects_bucket_free`. On failure returns NULL and sets
 * `out_err`.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` and `name` must be valid C
 * strings. `out_err` must be NULL or point to a writable `char*`.
 */
struct EncoreBucket *encore_test_bucket(struct EncoreRuntime *rt,
                                        const char *id,
                                        const char *name,
                                        char **out_err);

/**
 * Record a message the test `id` published to `topic`, as
 * `encore_pubsub_publish` takes it, writing its id to `*out_message_id`, an
 * owned C string. It is not sent: the test reads it back with
 * [`encore_test_published`], and hands it to a subscription with
 * [`encore_test_next_delivery`]. Of the Request Context attributes, those
 * the app does not carry on messages are dropped, as a publish drops them.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` and `topic` must be valid C
 * strings. `(payload, payload_len)` must describe a valid byte range.
 * `attrs_json` and `ordering_key` must each be NULL or a valid C string.
 * `out_message_id` must be NULL or point to a writable `char*`, and
 * `out_err` NULL or point to a writable `char*`.
 */
int encore_test_publish(struct EncoreRuntime *rt,
                        const char *id,
                        const char *topic,
                        const uint8_t *payload,
                        size_t payload_len,
                        const char *attrs_json,
                        const char *ordering_key,
                        char **out_message_id,
                        char **out_err);

/**
 * What the test `id` has published to `topic`, in the order it was
 * published, written to `*out` as a JSON array of messages — `id`, `data`
 * (the payload, base64), `attributes`, `ordering_key` if it has one, and
 * `publish_time_unix_nanos` — to release with [`encore_buf_free`].
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` and `topic` must be valid C
 * strings. `out` must point to a writable [`EncoreBuf`]. `out_err` must be
 * NULL or point to a writable `char*`.
 */
int encore_test_published(struct EncoreRuntime *rt,
                          const char *id,
                          const char *topic,
                          struct EncoreBuf *out,
                          char **out_err);

/**
 * The next message the test `id` published to `topic` that `subscription`
 * has not handled, in publish order, past those its filter does not match.
 * Writes `*out_found` = 0 once it has handled them all. Otherwise
 * `*out_found` = 1 and the message to `*out`, as JSON as
 * [`encore_test_published`] writes each, with its `attempt`: 1 the first
 * time. Settle it with [`encore_test_settle_delivery`] before asking for the
 * next.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id`, `topic` and `subscription` must
 * be valid C strings. `out_found` must be writable, and `out` point to a
 * writable [`EncoreBuf`]. `out_err` must be NULL or point to a writable
 * `char*`.
 */
int encore_test_next_delivery(struct EncoreRuntime *rt,
                              const char *id,
                              const char *topic,
                              const char *subscription,
                              int *out_found,
                              struct EncoreBuf *out,
                              char **out_err);

/**
 * Settle the message [`encore_test_next_delivery`] last handed
 * `subscription`: past it if `handled` is non-zero, or handed over again
 * next time, as its next attempt, if it is 0.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id`, `topic` and `subscription` must
 * be valid C strings. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_test_settle_delivery(struct EncoreRuntime *rt,
                                const char *id,
                                const char *topic,
                                const char *subscription,
                                int handled,
                                char **out_err);

/**
 * Give the secret `name` a value for the test `id`, in place of the app's.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` and `name` must be valid C
 * strings. `(value, value_len)` must describe a valid byte range. `out_err`
 * must be NULL or point to a writable `char*`.
 */
int encore_test_set_secret(struct EncoreRuntime *rt,
                           const char *id,
                           const char *name,
                           const uint8_t *value,
                           size_t value_len,
                           char **out_err);

/**
 * The value the test `id` gave the secret `name`: `*out_found` = 1 and the
 * value in `*out`, to release with [`encore_buf_free`], or `*out_found` = 0
 * if it gave none.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` and `name` must be valid C
 * strings. `out_found` must be writable, and `out` point to a writable
 * [`EncoreBuf`]. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_test_secret(struct EncoreRuntime *rt,
                       const char *id,
                       const char *name,
                       int *out_found,
                       struct EncoreBuf *out,
                       char **out_err);

/**
 * Give the config `name` a value for the test `id`, in place of the app's. A
 * config name has one scope across the app, so it is the name alone.
 * `(value_json, value_len)` is the value as JSON, which must satisfy the
 * config's schema, if the runtime has the config. On success writes the
 * value as the runtime holds it — with a placeholder where each field that
 * reads a secret goes, as `encore_config_get` writes it — to `*out`, to
 * release with [`encore_buf_free`]. Fails, saying why, for a value that does
 * not satisfy the schema.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` and `name` must be valid C
 * strings. `(value_json, value_len)` must describe a valid byte range. `out`
 * must point to a writable [`EncoreBuf`]. `out_err` must be NULL or point to
 * a writable `char*`.
 */
int encore_test_set_config(struct EncoreRuntime *rt,
                           const char *id,
                           const char *name,
                           const uint8_t *value_json,
                           size_t value_len,
                           struct EncoreBuf *out,
                           char **out_err);

/**
 * The value the test `id` gave the config `name`, as
 * [`encore_test_set_config`] returned it: `*out_found` = 1 and the JSON in
 * `*out`, to release with [`encore_buf_free`], or `*out_found` = 0 if it gave
 * none.
 *
 * # Safety
 * As [`encore_test_secret`].
 */
int encore_test_config(struct EncoreRuntime *rt,
                       const char *id,
                       const char *name,
                       int *out_found,
                       struct EncoreBuf *out,
                       char **out_err);

/**
 * 1 when the process's tests are system tests (the runtime runs against its
 * app's test session), 0 otherwise or for a NULL handle.
 *
 * # Safety
 * `rt` must be NULL or a valid runtime handle.
 */
int encore_test_system(struct EncoreRuntime *rt);

/**
 * The URL of the gateway or frontend `name` in the test session the
 * process's system tests run against: what a client of the test's own
 * reaches it at. Written to `*out`, an owned C string. Fails where the
 * tests are no system tests, and for a name the app has no gateway or
 * frontend of.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `name` must be a valid C string.
 * `out` must point to a writable `char*`. `out_err` must be NULL or point to
 * a writable `char*`.
 */
int encore_test_system_url(struct EncoreRuntime *rt, const char *name, char **out, char **out_err);

/**
 * What the calls and messages of the system test `id` carry of the test,
 * for the host to add to those whose context has none: `*out_found` = 1 and,
 * in `*out`, a JSON object of `field` (the value of the Request Context
 * field `encore-test`, in a field's wire form), `headers` (what a call
 * carries, as `[name, value]` pairs: the field's header, `traceparent` and
 * `tracestate`), and, where the process records spans, `context` (the
 * test's span as a span's 25-byte context, base64: the parent of what is
 * done for the test where there is no span) with its `tracestate`. Release
 * it with [`encore_buf_free`]. `*out_found` = 0 for a test that is no system
 * test, which carries nothing.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` must be a valid C string.
 * `out_found` must be writable, and `out` point to a writable [`EncoreBuf`].
 * `out_err` must be NULL or point to a writable `char*`.
 */
int encore_test_carried(struct EncoreRuntime *rt,
                        const char *id,
                        int *out_found,
                        struct EncoreBuf *out,
                        char **out_err);

/**
 * Wait until nothing the tests set in motion is still running or queued in
 * the test session the system test `id` runs against: no request in flight
 * to a service or through a gateway, and no message waiting, being handled
 * or due a retry on a subscription. For at most `timeout_ms` milliseconds,
 * or the core's own limit for 0. Blocks the calling thread until the session
 * answers. Fails, saying what was still under way, for an app that did not
 * settle in time, and for a test that is no system test.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` must be a valid C string.
 * `out_err` must be NULL or point to a writable `char*`.
 */
int encore_test_settled(struct EncoreRuntime *rt,
                        const char *id,
                        uint64_t timeout_ms,
                        char **out_err);

/**
 * What the test session recorded for the system test `id` so far: every
 * span of what it caused, and the lines logged in them, read for what each
 * is. Written to `*out` as JSON, as
 * [`Telemetry::to_json`](crate::system_test::Telemetry::to_json) gives it,
 * with the tree of it (`rendered`), its `shape` and its `errors` worked out;
 * release it with [`encore_buf_free`]. With a non-zero `settle`, once the
 * session has settled, as [`encore_test_settled`] waits for with
 * `timeout_ms`: that is when all of it is there. Blocks the calling thread
 * until the session answers. Fails for a test that is no system test.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` must be a valid C string. `out`
 * must point to a writable [`EncoreBuf`]. `out_err` must be NULL or point to
 * a writable `char*`.
 */
int encore_test_telemetry(struct EncoreRuntime *rt,
                          const char *id,
                          int settle,
                          uint64_t timeout_ms,
                          struct EncoreBuf *out,
                          char **out_err);

/**
 * The browser of the system test `id`, which the test session runs for it:
 * a headless Chromium for a tool of the test's own to drive over the
 * DevTools Protocol. Started the first time the test asks, and the same one
 * is answered after that; it ends with the test. `options` is NULL or JSON
 * of how the test wants it, each key optional: `record`, when what it
 * recorded is kept (`"failed"`, `"all"` or `"off"`); `args`, more arguments
 * for the browser; `width` and `height`, its window's size.
 *
 * Written to `*out` as JSON: `ws_endpoint`, the WebSocket a DevTools
 * Protocol client connects to; `urls`, the address a page reaches each
 * gateway and frontend at, by name; `recording`, the file the recording is
 * written to when the test ends, or empty; `steps_url`, where the test says
 * over HTTP which of its statements is running. Release it with
 * [`encore_buf_free`]. Blocks the calling thread until the browser has
 * started, which the first time on a machine is once it is downloaded.
 * Fails for a test that is no system test.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `id` must be a valid C string, and
 * `options` NULL or one. `out` must point to a writable [`EncoreBuf`].
 * `out_err` must be NULL or point to a writable `char*`.
 */
int encore_test_browser(struct EncoreRuntime *rt,
                        const char *id,
                        const char *options,
                        struct EncoreBuf *out,
                        char **out_err);

/**
 * Say how the system test `id` ended, as its test runner says (an
 * `ENCORE_TEST_OUTCOME_*`; anything else is a runner that does not say), for
 * the session to record when the test ends: call it before
 * [`encore_test_end`]. A no-op for a test that is no system test, and for an
 * id not begun or ended already.
 *
 * # Safety
 * `rt` must be NULL or a valid runtime handle, and `id` NULL or a valid C
 * string.
 */
void encore_test_set_outcome(struct EncoreRuntime *rt, const char *id, int outcome);

#ifdef __cplusplus
}  // extern "C"
#endif  // __cplusplus

#endif  /* ENCORE_SDK_CORE_H */
