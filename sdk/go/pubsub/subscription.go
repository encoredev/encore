package pubsub

import (
	"context"
	"fmt"
	"time"

	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/internal/testscope"
)

// Message represents a Pub/Sub message delivered to a subscription handler.
type Message[T any] struct {
	// ID is the unique message ID within its topic.
	ID string
	// Data is the decoded message payload.
	Data T
	// RawData is the raw encoded payload bytes before decoding.
	RawData []byte
	// Attributes holds the attributes published with the message, excluding
	// Encore's internal Request Context attributes (which are extracted into
	// the handler's context).
	Attributes Attributes
	// PublishTime is when the message was published.
	PublishTime time.Time
	// DeliveryAttempt is the 1-based delivery attempt number. On GCP, it counts
	// the message's failed deliveries plus one, so a message redelivered
	// because an earlier one with its ordering key failed may keep its number.
	DeliveryAttempt int
	// OrderingKey is the ordering key published with the message on an
	// [OrderedTopic].
	OrderingKey string
}

// SubscriptionConfig configures a Pub/Sub subscription. Encore reads it
// statically from the declaration, so all fields except Handler must be
// constants. Cloud providers may clamp values to their supported ranges.
type SubscriptionConfig[T any] struct {
	// Handler processes each message delivered to the subscription. Required.
	//
	// Handler must not return until processing is complete. Returning nil
	// acknowledges the message; returning an error or panicking triggers
	// redelivery according to the retry settings.
	Handler func(ctx context.Context, msg Message[T]) error

	// AckDeadline is how long the broker waits for acknowledgment before it
	// can redeliver a message. It defaults to 30 seconds.
	//
	// GCP pull uses this deadline for the initial lease and each renewal,
	// rounded up to whole seconds and limited to 10–600 seconds. GCP push
	// uses it directly.
	AckDeadline time.Duration

	// MaxLeaseDuration limits lease renewals from receipt, including
	// time queued. Defaults to 1 hour or AckDeadline, whichever is longer.
	// Must be at least AckDeadline. SQS caps this at 12 hours.
	// When renewals stop, the handler keeps running and the broker may
	// redeliver the message. Ignored for push subscriptions.
	MaxLeaseDuration time.Duration

	// MessageRetention is how long undelivered messages are retained. Defaults
	// to 7 days.
	MessageRetention time.Duration

	// MinBackoff is the minimum delay before retrying a failed message.
	// Defaults to 10 seconds.
	MinBackoff time.Duration

	// MaxBackoff is the maximum delay before retrying a failed message.
	// Defaults to 10 minutes.
	MaxBackoff time.Duration

	// MaxAttempts is the maximum number of times a message is delivered,
	// including the first delivery, before it is moved to the dead-letter
	// queue. Must be between 1 (no retries) and 100. Defaults to 100. On GCP,
	// the minimum is 5, so lower values behave as 5.
	MaxAttempts int

	// MaxConcurrency is the maximum number of messages processed concurrently
	// per service instance. If set, it must be at least 1. Defaults to 100. On
	// an ordered topic, messages sharing an ordering key are processed one at a
	// time.
	//
	// It has no effect on GCP Cloud Run for unordered topics, whose messages
	// are pushed with a concurrency GCP adapts.
	MaxConcurrency int

	// Filter restricts which messages the subscription receives based on
	// message attributes. Messages that do not match are never delivered. If
	// empty, all messages are delivered.
	//
	// Filters use a portable subset of CEL (https://cel.dev), the language
	// policies are written in, supported across all Encore cloud targets:
	//
	//	Filter: `attrs.region in ["eu-west-1", "eu-north-1"] && !attrs.kind.startsWith("test-")`
	//
	// Supported syntax:
	//   - Attribute comparisons: attrs.region == "eu", !=, in [...],
	//     .startsWith("eu-"); use attrs["iana.org-lang"] for keys containing
	//     characters outside letters, digits, and "_".
	//   - Key presence: has(attrs.region), or "iana.org-lang" in attrs. An
	//     absent attribute reads as the empty string, so value comparisons
	//     evaluate to false when it is absent (and negated comparisons
	//     evaluate to true).
	//   - Boolean operators: &&, ||, !, and parentheses.
	//
	// Must be a string literal so Encore can validate it statically against
	// cloud limits.
	Filter string

	// Worker names the service worker (declared in the "workers" section of
	// encore.service.json) that consumes this subscription. Only that worker
	// process receives messages; other processes do not consume from it. If
	// empty, the service's main process consumes the subscription.
	//
	// Must be a string literal.
	Worker string

	// Tags attaches key/value metadata for policy evaluation (for example,
	// {"data": "pci"}). Up to 32 tags may be specified. Keys and values may
	// contain lowercase letters, digits, "_", and "-" (up to 63 characters),
	// and keys must start with a letter; keys starting with "encore" are
	// reserved. Must be a map literal of string literals; tags are not visible
	// at runtime.
	Tags map[string]string
}

// Subscribable represents a topic that can be subscribed to: a [*Topic] or an
// [*OrderedTopic].
type Subscribable[T any] interface {
	subscribable() *topic[T]
}

// Subscription represents a subscription to a Pub/Sub topic.
type Subscription[T any] struct {
	name  string
	topic string

	// Topic decoder and handler used by encoretest.Deliver.
	decode  func([]byte) (T, error)
	handler func(context.Context, Message[T]) error
}

// NewSubscription declares a subscription to topic. The subscription begins
// consuming messages once main calls encore.Start (if encore.Start is never
// called, Encore logs a warning). Because Encore provisions subscriptions by
// static analysis, NewSubscription must be called in a package-level variable
// declaration with a string literal name.
//
// Subscription names must be unique per topic, kebab-case (lowercase letters,
// digits, and hyphens, starting with a letter and ending with a letter or
// digit), and at most 63 characters. Do not rename a deployed subscription or
// its topic, as in-flight messages will be lost.
func NewSubscription[T any](topic Subscribable[T], name string, cfg SubscriptionConfig[T]) *Subscription[T] {
	t := topic.subscribable()
	if cfg.Handler == nil {
		panic(fmt.Sprintf("pubsub: subscription %q has no Handler", name))
	}
	s := &Subscription[T]{name: name, topic: t.meta.Name, decode: t.codec.decode, handler: cfg.Handler}
	sdkcore.OnStart(s.topic+"/"+name, func() { s.start(t, cfg.Handler) })
	return s
}

// start registers the subscription handler with the runtime.
func (s *Subscription[T]) start(t *topic[T], handler func(context.Context, Message[T]) error) {
	name := s.name
	// The runtime core manages concurrency, ack deadlines, retries, and
	// decides whether this process hosts the subscription.
	err := sdkcore.PubsubSubscribe(t.meta.Name, name, func(delivery trace.SpanContext, id string, publishTimeUnixNano int64, attempt int, attrs map[string]string, orderingKey string, data []byte) error {
		ctx, attrs := handlerContext(delivery, attrs)
		msg := Message[T]{
			ID:              id,
			RawData:         data,
			Attributes:      attrs,
			PublishTime:     time.Unix(0, publishTimeUnixNano),
			DeliveryAttempt: attempt,
			OrderingKey:     orderingKey,
		}
		decoded, err := t.codec.decode(data)
		if err != nil {
			sdkcore.Log(sdkcore.LogError, "sdk.encore.dev/v2/pubsub", "failed to decode message", map[string]any{
				"topic":             s.topic,
				"subscription":      name,
				"msg_id":            id,
				"exception.message": err.Error(),
			})
			return fmt.Errorf("failed to decode message: %w", err)
		}
		msg.Data = decoded
		return handle(ctx, handler, msg)
	})
	if err != nil {
		sdkcore.Log(sdkcore.LogError, "sdk.encore.dev/v2/pubsub", "failed to subscribe", map[string]any{
			"topic":             s.topic,
			"subscription":      name,
			"exception.message": err.Error(),
		})
	}
}

// handle invokes handler and converts any panic into a returned error.
func handle[T any](ctx context.Context, handler func(context.Context, Message[T]) error, msg Message[T]) (err error) {
	defer func() {
		if r := recover(); r != nil {
			err = fmt.Errorf("subscription handler panicked: %v", r)
		}
	}()
	return handler(ctx, msg)
}

// Name returns the subscription's name.
func (s *Subscription[T]) Name() string { return s.name }

// testDeliver invokes the handler for a test-published message using a context
// derived from ctx with the message's Request Context replacing ctx's.
func (s *Subscription[T]) testDeliver(ctx context.Context, msg testscope.Message) error {
	ctx, attrs := reqfields.FromMessage(reqfields.Without(ctx), msg.Attributes)
	decoded, err := s.decode(msg.Data)
	if err != nil {
		return fmt.Errorf("failed to decode message: %w", err)
	}
	return handle(ctx, s.handler, Message[T]{
		ID:              msg.ID,
		Data:            decoded,
		RawData:         msg.Data,
		Attributes:      attrs,
		PublishTime:     msg.PublishTime,
		DeliveryAttempt: msg.Attempt,
		OrderingKey:     msg.OrderingKey,
	})
}

func init() {
	testscope.TopicOf = func(topic any) (string, func([]byte) (any, error)) {
		return topic.(interface {
			testTopic() (string, func([]byte) (any, error))
		}).testTopic()
	}
	testscope.SubscriptionOf = func(sub any) (string, string, func(context.Context, testscope.Message) error) {
		s := sub.(interface {
			testSubscription() (string, string, func(context.Context, testscope.Message) error)
		})
		return s.testSubscription()
	}
}

func (s *Subscription[T]) testSubscription() (string, string, func(context.Context, testscope.Message) error) {
	return s.topic, s.name, s.testDeliver
}

// handlerContext constructs the handler's context (derived from the shutdown
// drain context, carrying the delivery span context and extracted Request
// Context) and returns the remaining user attributes.
func handlerContext(delivery trace.SpanContext, attrs map[string]string) (context.Context, map[string]string) {
	ctx := trace.ContextWithRemoteSpanContext(sdkcore.ShutdownDrainContext(), delivery)
	return reqfields.FromMessage(ctx, attrs)
}
