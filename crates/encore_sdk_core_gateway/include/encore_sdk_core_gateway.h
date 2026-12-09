#ifndef ENCORE_SDK_CORE_GATEWAY_H
#define ENCORE_SDK_CORE_GATEWAY_H

#pragma once

/*
 * GENERATED FILE — DO NOT EDIT BY HAND.
 *
 * Regenerated from crates/encore_sdk_core_gateway/src/ffi.rs by:
 *     cargo build -p encore-sdk-core-gateway
 *
 * See crates/encore_sdk_core/FFI.md for the integration guide.
 */


#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include "encore_sdk_core.h"

/**
 * [`encore_gateway_next`]: no event came within the timeout.
 */
#define ENCORE_GATEWAY_TIMEOUT 1

/**
 * [`encore_gateway_next`]: the gateway has stopped and every event has
 * been taken; none will come.
 */
#define ENCORE_GATEWAY_CLOSED 2

/**
 * [`encore_gateway_reply`]: no hook waits for the event any more; it
 * timed out, and the reply is dropped. Not an error.
 */
#define ENCORE_GATEWAY_EXPIRED 1

#ifdef __cplusplus
extern "C" {
#endif // __cplusplus

/**
 * Registers a Middleware, after those registered before, and writes its id
 * to `*out_id`: the id its hook events name.
 *
 * `spec_json` states it, with its Interest:
 * `{"name": "auth", "interest": {"hooks": ["request"], "match": …, "reads":
 * …}, "timeoutMs": 2000, "maxConcurrency": 100, "onError": "failOpen"}`.
 * Its name and interest are checked by [`encore_gateway_serve`].
 *
 * Fails once the gateway is served.
 *
 * # Safety
 * `rt` must be a valid runtime handle, `spec_json` a valid C string, and
 * `out_id` writable. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_gateway_register(EncoreRuntime *rt,
                            const char *spec_json,
                            uint32_t *out_id,
                            char **out_err);

/**
 * Serves the gateway this process hosts, where `ENCORE_GATEWAY_LISTEN`
 * says, with the Middleware registered, until the runtime's graceful
 * shutdown: when it begins, the gateway stops taking requests, and cleanup
 * waits for those it took and their `complete` events. A gateway owning the
 * container's external port drains first, holding the shutdown back until
 * `encore_shutdown_force_cleanup` or its drain budget ends the drain
 * ([`Host::serve`]). Returns once the gateway is listening.
 *
 * Fails when the runtime config hosts no gateway, a Middleware is invalid
 * (a name not kebab-case or repeated, an Interest that does not compile),
 * or the address cannot be listened on; and on a second call.
 *
 * # Safety
 * `rt` must be a valid runtime handle. `out_err` must be NULL or point to a
 * writable `char*`.
 */
int encore_gateway_serve(EncoreRuntime *rt, char **out_err);

/**
 * Blocks until at least one hook event is queued, or `timeout_ms` passes,
 * and takes up to `max_events` of them as one packed batch, written to
 * `*out_batch`, which the caller releases with `encore_buf_free`.
 *
 * Returns `ENCORE_OK` with a batch, [`ENCORE_GATEWAY_TIMEOUT`] without
 * one, or [`ENCORE_GATEWAY_CLOSED`] once the gateway has stopped and every
 * event has been taken. Safe to call from several threads at once: the
 * batches' sequence numbers order their events.
 *
 * # Safety
 * `rt` must be a valid runtime handle and `out_batch` must point to a
 * writable [`EncoreBuf`]. `out_err` must be NULL or point to a writable
 * `char*`.
 */
int encore_gateway_next(EncoreRuntime *rt,
                        uint32_t max_events,
                        uint64_t timeout_ms,
                        EncoreBuf *out_batch,
                        char **out_err);

/**
 * Answers the `request` or `response` event `event_id` with the packed
 * reply `(reply, reply_len)`. Does not block.
 *
 * Returns [`ENCORE_GATEWAY_EXPIRED`] when no hook waits for the event any
 * more. A reply that does not decode fails the hook, as an error, and is
 * `ENCORE_ERR`.
 *
 * # Safety
 * `rt` must be a valid runtime handle and `(reply, reply_len)` a valid
 * byte range. `out_err` must be NULL or point to a writable `char*`.
 */
int encore_gateway_reply(EncoreRuntime *rt,
                         uint64_t event_id,
                         const uint8_t *reply,
                         size_t reply_len,
                         char **out_err);

#ifdef __cplusplus
}  // extern "C"
#endif  // __cplusplus

#endif  /* ENCORE_SDK_CORE_GATEWAY_H */
