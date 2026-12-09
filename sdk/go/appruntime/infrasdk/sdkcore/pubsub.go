package sdkcore

/*
#include <stdlib.h>
#include "encore_sdk_core.h"
#include "trampolines.h"
*/
import "C"

import (
	"encoding/json/v2"
	"errors"
	"fmt"
	goruntime "runtime"
	"unsafe"

	"go.opentelemetry.io/otel/trace"
)

// SubscriptionHandler processes a single delivered message. delivery is the
// context of the runtime's delivery span, the parent of the handler's spans,
// with the tracestate the runtime gives the handler: the propagation mark,
// when it checks propagation, which the handler's spans inherit and its calls
// send on.
// orderingKey is the key the message was published with, on an ordered
// topic, and empty otherwise. Returning a non-nil error nacks the message (the
// broker redelivers per its retry policy).
type SubscriptionHandler func(delivery trace.SpanContext, msgID string, publishTimeUnixNano int64, deliveryAttempt int, attrs map[string]string, orderingKey string, data []byte) error

// PubsubPublish publishes a message to a topic and returns the broker-assigned
// message id. The payload is delivered to subscribers verbatim, with the
// message attributes attrs; a nil attrs map means no attributes. orderingKey
// is the message's ordering key, which an ordered topic's message needs, or
// empty for none. parent is the wire context of the caller's span (see
// SpanParent), or nil.
func PubsubPublish(parent []byte, topic string, payload []byte, attrs map[string]string, orderingKey string) (string, error) {
	rt := Get()
	cTopic, free := cString(topic)
	defer free()
	cKey, freeKey := orderingKeyString(orderingKey)
	defer freeKey()

	cAttrs, freeAttrs, err := attrsJSON(attrs)
	if err != nil {
		return "", err
	}
	defer freeAttrs()

	var cPayload *C.uint8_t
	if len(payload) > 0 {
		cPayload = (*C.uint8_t)(unsafe.Pointer(&payload[0]))
	}

	k := newCall()
	defer k.release()
	rc := C.encore_pubsub_publish(rt.h, ctxPtr(parent), cTopic, cPayload, C.size_t(len(payload)), cAttrs, cKey,
		&k.out.str, &k.out.err, k.completion())
	if k.wait(nil, rc, nil) != C.ENCORE_OK {
		return "", goErr(k.out.err)
	}
	return goStringFree(k.out.str), nil
}

// PublishEntry is one message of a batch given to PubsubPublishBatch, its
// fields as PubsubPublish takes them.
type PublishEntry struct {
	Payload     []byte
	Attrs       map[string]string
	OrderingKey string
}

// PubsubPublishBatch publishes up to 1000 messages to a topic in one call.
//
// It is not atomic: ids[i] is message i's id, or empty if it was not
// published, in which case errs[i] says why. The messages of one ordering key
// are published in order, and once one fails the later ones are not. err is
// set, and nothing published, only when the batch is refused as a whole. An
// empty batch makes no call.
func PubsubPublishBatch(parent []byte, topic string, entries []PublishEntry) (ids []string, errs []error, err error) {
	if len(entries) == 0 {
		return nil, nil, nil
	}
	rt := Get()
	cTopic, freeTopic := cString(topic)
	defer freeTopic()

	// The entries are Go memory holding the payloads' Go pointers, which cgo
	// allows only of pinned memory; the strings they point to are C's.
	var pinner goruntime.Pinner
	defer pinner.Unpin()
	var frees []func()
	defer func() {
		for _, free := range frees {
			free()
		}
	}()
	cEntries := make([]C.EncorePublishEntry, len(entries))
	for i, e := range entries {
		ce := &cEntries[i]
		if len(e.Payload) > 0 {
			pinner.Pin(&e.Payload[0])
			ce.payload = (*C.uint8_t)(unsafe.Pointer(&e.Payload[0]))
			ce.payload_len = C.size_t(len(e.Payload))
		}
		cAttrs, freeAttrs, err := attrsJSON(e.Attrs)
		if err != nil {
			return nil, nil, fmt.Errorf("message %d: %w", i, err)
		}
		frees = append(frees, freeAttrs)
		ce.attrs_json = cAttrs
		cKey, freeKey := orderingKeyString(e.OrderingKey)
		frees = append(frees, freeKey)
		ce.ordering_key = cKey
	}

	// The core writes an owned string, or NULL, to each slot of both, once
	// the call has returned: so they are C memory.
	n := len(entries)
	slots := (*C.char)(C.calloc(C.size_t(2*n), C.size_t(unsafe.Sizeof((*C.char)(nil)))))
	defer C.free(unsafe.Pointer(slots))
	all := unsafe.Slice((**C.char)(unsafe.Pointer(slots)), 2*n)
	outIDs, outErrs := all[:n], all[n:]
	k := newCall()
	defer k.release()
	rc := C.encore_pubsub_publish_batch(rt.h, ctxPtr(parent), cTopic,
		&cEntries[0], C.size_t(n), &outIDs[0], &outErrs[0], &k.out.err, k.completion())
	if k.wait(nil, rc, nil) != C.ENCORE_OK {
		return nil, nil, goErr(k.out.err)
	}
	ids = make([]string, len(entries))
	errs = make([]error, len(entries))
	for i := range entries {
		ids[i] = goStringFree(outIDs[i])
		if outErrs[i] != nil {
			errs[i] = errors.New(goStringFree(outErrs[i]))
		} else if ids[i] == "" {
			errs[i] = errors.New("encore: the runtime gave the message no id")
		}
	}
	return ids, errs, nil
}

// attrsJSON marshals message attributes to the JSON object form the C ABI
// expects, returning a NULL C string (and a no-op free) for an empty map.
func attrsJSON(attrs map[string]string) (*C.char, func(), error) {
	if len(attrs) == 0 {
		return nil, func() {}, nil
	}
	data, err := json.Marshal(attrs)
	if err != nil {
		return nil, func() {}, err
	}
	cAttrs, free := cString(string(data))
	return cAttrs, free, nil
}

// orderingKeyString is an ordering key as the C ABI takes it: NULL (and a
// no-op free) for none.
func orderingKeyString(key string) (*C.char, func()) {
	if key == "" {
		return nil, func() {}
	}
	return cString(key)
}

// PubsubSubscribe registers handler for a subscription and starts consuming. The
// runtime manages concurrency, ack deadlines, and retries from the runtime
// config. The handler is retained for the process lifetime.
func PubsubSubscribe(topic, subscription string, handler SubscriptionHandler) error {
	rt := Get()
	cTopic, freeTopic := cString(topic)
	defer freeTopic()
	cSub, freeSub := cString(subscription)
	defer freeSub()

	ud := newUserData(handler)
	var cErr *C.char
	rc := C.encore_pubsub_subscribe(
		rt.h, cTopic, cSub,
		C.EncoreSubscriptionCallback(C.encoreSubTrampoline),
		ud, &cErr,
	)
	if rc != C.ENCORE_OK {
		return goErr(cErr)
	}
	return nil
}
