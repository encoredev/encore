package pubsub

import (
	"context"
	"fmt"
	"maps"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/internal/testscope"
)

// MaxBatchSize is the maximum number of messages accepted by a single
// PublishBatch call.
const MaxBatchSize = 1000

// BatchMessage is a single message in a batch passed to [Topic.PublishBatch].
type BatchMessage[T any] struct {
	// Data is the message payload.
	Data T
	// Attributes are key/value metadata pairs published with the message.
	Attributes Attributes
}

// OrderedBatchMessage is a single message in a batch passed to
// [OrderedTopic.PublishBatch].
type OrderedBatchMessage[T any] struct {
	// Data is the message payload.
	Data T
	// OrderingKey is the message's non-empty ordering key.
	OrderingKey string
	// Attributes are key/value metadata pairs published with the message.
	Attributes Attributes
}

// BatchError is returned by PublishBatch when some messages in a batch fail
// to publish. Inspect it with [errors.As]:
//
//	ids, err := Signups.PublishBatch(ctx, msgs)
//	var batchErr *pubsub.BatchError
//	if errors.As(err, &batchErr) {
//		for i, err := range batchErr.Errs {
//			if err != nil {
//				// msgs[i] was not published.
//			}
//		}
//	}
type BatchError struct {
	// IDs holds the published message IDs in input order, with "" for each
	// message that failed.
	IDs []string
	// Errs holds the per-message errors in input order, with nil for each
	// message that succeeded.
	Errs []error
}

func (e *BatchError) Error() string {
	failed, first := 0, -1
	for i, err := range e.Errs {
		if err != nil {
			failed++
			if first < 0 {
				first = i
			}
		}
	}
	if failed == 0 {
		return "all messages in batch were published"
	}
	return fmt.Sprintf("%d of %d messages failed to publish: %v", failed, len(e.Errs), e.Errs[first])
}

// Unwrap returns the non-nil per-message errors so [errors.Is] and [errors.As]
// inspect all failures in the batch.
func (e *BatchError) Unwrap() []error {
	var errs []error
	for _, err := range e.Errs {
		if err != nil {
			errs = append(errs, err)
		}
	}
	return errs
}

// PublishBatch publishes up to [MaxBatchSize] messages using as few broker
// requests as possible and returns their IDs in input order. Each message
// carries Request Context as in [Topic.Publish] along with its own
// [BatchMessage.Attributes].
//
// Batch publishing is not atomic. On partial failure, PublishBatch returns the
// IDs slice (with "" for failed entries) and a [*BatchError] containing the
// same IDs and per-message errors. If the entire batch is rejected before
// publishing (for example, an encoding error, exceeding [MaxBatchSize], or a
// topic error), no messages are published and ids is nil. An empty batch is a
// no-op returning nil, nil.
func (t *Topic[T]) PublishBatch(ctx context.Context, msgs []BatchMessage[T]) (ids []string, err error) {
	return t.sendBatch(ctx, len(msgs), func(i int) (T, Attributes, string) {
		return msgs[i].Data, msgs[i].Attributes, ""
	})
}

// PublishBatch publishes up to [MaxBatchSize] ordered messages (see
// [Topic.PublishBatch]). Messages sharing an ordering key are published in
// input order; if one fails, all subsequent messages with the same key also
// fail in the returned [*BatchError]. If any message has an empty OrderingKey,
// the entire batch is rejected without publishing.
func (t *OrderedTopic[T]) PublishBatch(ctx context.Context, msgs []OrderedBatchMessage[T]) (ids []string, err error) {
	for i, msg := range msgs {
		if msg.OrderingKey == "" {
			return nil, fmt.Errorf("ordering key of message %d for topic %s cannot be empty", i, t.meta.Name)
		}
	}
	return t.sendBatch(ctx, len(msgs), func(i int) (T, Attributes, string) {
		return msgs[i].Data, msgs[i].Attributes, msgs[i].OrderingKey
	})
}

// sendBatch encodes and publishes n messages, attaching Pub/Sub Request
// Context fields from ctx to each message.
func (t *topic[T]) sendBatch(ctx context.Context, n int, msg func(i int) (T, Attributes, string)) ([]string, error) {
	if n == 0 {
		return nil, nil
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if n > MaxBatchSize {
		return nil, fmt.Errorf("cannot publish %d messages to topic %s in one batch (maximum is %d)", n, t.meta.Name, MaxBatchSize)
	}
	ctx = testscope.Outgoing(ctx)
	entries := make([]sdkcore.PublishEntry, n)
	for i := range entries {
		data, attrs, key := msg(i)
		payload, err := t.codec.encode(data)
		if err != nil {
			return nil, fmt.Errorf("failed to encode message %d for topic %s: %w", i, t.meta.Name, err)
		}
		entries[i] = sdkcore.PublishEntry{
			Payload: payload,
			// Clone caller's attributes map before ToMessage mutates it.
			Attrs:       withContentType(reqfields.ToMessage(ctx, maps.Clone(attrs)), t.codec.contentType),
			OrderingKey: key,
		}
	}
	test, err := testscope.Recorder(ctx)
	var ids []string
	var errs []error
	if err == nil {
		if test != nil {
			ids, errs = recordBatch(test, t.meta.Name, entries)
		} else {
			ids, errs, err = publishBatch(sdkcore.SpanParent(ctx), t.meta.Name, entries)
		}
	}
	if err != nil {
		return nil, fmt.Errorf("failed to publish to topic %s: %w", t.meta.Name, err)
	}
	failed := false
	for i, err := range errs {
		if err != nil {
			errs[i] = fmt.Errorf("failed to publish message %d to topic %s: %w", i, t.meta.Name, err)
			failed = true
		}
	}
	if failed {
		return ids, &BatchError{IDs: ids, Errs: errs}
	}
	return ids, nil
}

// publishBatch publishes a batch through the runtime; overridden in tests.
var publishBatch = sdkcore.PubsubPublishBatch

// recordBatch records a batch of messages in a unit test scope.
func recordBatch(test *testscope.Scope, topic string, entries []sdkcore.PublishEntry) ([]string, []error) {
	ids, errs := make([]string, len(entries)), make([]error, len(entries))
	for i, e := range entries {
		ids[i], errs[i] = test.Publish(topic, e.Payload, e.Attrs, e.OrderingKey)
	}
	return ids, errs
}
