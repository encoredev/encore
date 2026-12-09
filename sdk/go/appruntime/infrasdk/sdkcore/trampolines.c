#include "trampolines.h"

// _cgo_export.h declares the //export'ed Go functions in exports.go. cgo
// generates it for this package and makes it available to the package's C files.
#include "_cgo_export.h"

// The Go dispatchers take non-const pointers (cgo has no const), so the const
// qualifiers the callback types require are cast away here. The dispatchers
// copy everything they need before returning, so the core is free to release the
// memory afterwards.

void encoreSubTrampoline(void *user_data, const char *message_id,
                         int64_t publish_time_unix_nano, uint32_t delivery_attempt,
                         const char *attrs_json, const char *ordering_key,
                         const uint8_t *data, size_t data_len, const uint8_t *span_ctx,
                         const char *span_tracestate, EncoreDelivery *delivery) {
    encoreGoSubDispatch(user_data, (char *)message_id, publish_time_unix_nano,
                        delivery_attempt, (char *)attrs_json, (char *)ordering_key,
                        (uint8_t *)data, data_len, (uint8_t *)span_ctx,
                        (char *)span_tracestate, delivery);
}

void encoreMetricsTrampoline(void *user_data, EncoreObserver *observer) {
    encoreGoMetricsCollect(user_data, observer);
}

void encoreCompleteTrampoline(void *user_data, int status) {
    encoreGoComplete(user_data, status);
}
