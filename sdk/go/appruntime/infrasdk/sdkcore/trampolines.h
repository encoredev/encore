// C trampolines bridging the core's callback signatures to the Go dispatchers
// in exports.go and async.go.
//
// They exist as real, externally-linked C functions in trampolines.c rather than
// as `static` functions in a cgo preamble. A `static` trampoline has internal
// linkage, so taking its address from Go produces a reference the linker can
// only satisfy while the call is dead code — the moment something actually
// registers a callback, the link fails with an undefined symbol. Defining them
// in a compiled .c file gives the symbols external linkage and makes the
// reference resolvable.
//
// The signatures must match EncoreSubscriptionCallback, EncoreMetricsCollectFn
// and EncoreCompleteFn exactly, const-qualifiers included: cgo casts the
// function pointer to the callback type, which would silently accept a mismatch.

#ifndef ENCORE_SDKCORE_TRAMPOLINES_H
#define ENCORE_SDKCORE_TRAMPOLINES_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include "encore_sdk_core.h"

void encoreSubTrampoline(void *user_data, const char *message_id,
                         int64_t publish_time_unix_nano, uint32_t delivery_attempt,
                         const char *attrs_json, const char *ordering_key,
                         const uint8_t *data, size_t data_len, const uint8_t *span_ctx,
                         const char *span_tracestate, EncoreDelivery *delivery);

void encoreMetricsTrampoline(void *user_data, EncoreObserver *observer);

// The EncoreCompleteFn of the asynchronous calls: see async.go.
void encoreCompleteTrampoline(void *user_data, int status);

// What an asynchronous call writes its results to: C memory, which the core
// may write once the call has returned. handle comes first: the cell is the
// call's user_data, and holds the cgo.Handle of the Go call waiting on it, as
// exports.go's user_data cells do. One cell serves every call, each writing
// the fields its out parameters name.
typedef struct {
    uintptr_t handle;
    EncorePostgresStmt *stmt;
    EncorePostgresRows *rows;
    EncorePostgresTx *tx;
    EncoreBuf desc;
    EncoreBuf batch;
    EncoreBuf server_err;
    EncoreBuf reply;
    EncoreBuf buf2;
    bool done;
    uint64_t rows_affected;
    char *str;
    void *ptr;
    EncoreObjectAttrs attrs;
    EncoreListEntry entry;
    EncoreObjectVersion version;
    EncoreDownloadInfo info;
    char *err;
} EncoreGoCall;

#endif // ENCORE_SDKCORE_TRAMPOLINES_H
