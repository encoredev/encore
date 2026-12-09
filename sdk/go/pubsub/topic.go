package pubsub

import (
	"context"
	"encoding/json/v2"
	"fmt"
	"maps"
	"reflect"

	"google.golang.org/protobuf/proto"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/internal/testscope"
)

// TopicConfig configures a Pub/Sub topic. Encore reads it statically from the
// declaration, so all fields must be constants.
type TopicConfig struct {
	// ExactlyOnce enables exactly-once delivery instead of the default
	// at-least-once delivery.
	//
	// This applies to message delivery to subscriptions, not publishing: a
	// message published twice (for example, by an application retry) will be
	// delivered twice. Cloud throughput limits apply: 300 messages/second per
	// topic on AWS, and at least 3,000 messages/second per region across
	// topics on GCP.
	ExactlyOnce bool

	// Tags attaches key/value metadata for policy evaluation (for example,
	// {"data": "pci"}). Up to 32 tags may be specified. Keys and values may
	// contain lowercase letters, digits, "_", and "-" (up to 63 characters),
	// and keys must start with a letter; keys starting with "encore" are
	// reserved. Must be a map literal of string literals; tags are not visible
	// at runtime.
	Tags map[string]string
}

// TopicMeta describes a declared or referenced topic.
type TopicMeta struct {
	// Name is the topic name.
	Name string
	// Config is the topic's configuration, or the zero value for topics
	// referenced with [Named] or [NamedOrdered].
	Config TopicConfig
	// Ordered reports whether the topic is an ordered topic.
	Ordered bool
}

// PublishOption configures a publish operation. See [Attributes].
type PublishOption interface {
	applyPublish(*publishOptions)
}

type publishOptions struct {
	attributes Attributes
}

// Attributes are key/value metadata pairs delivered alongside a message. Pass
// them to Publish to attach attributes that handlers receive in [Message]:
//
//	Signups.Publish(ctx, event, pubsub.Attributes{"source": "web"})
//
// If multiple Attributes options are provided, they are merged with later
// values overriding earlier ones for the same key.
type Attributes map[string]string

// ContentTypeAttribute is the attribute each published message carries its
// payload's format in: "application/json", "application/protobuf" for a
// [proto.Message] topic, or "application/octet-stream" for a []byte topic.
// It tells a handler that takes the payload as bytes how to read them. A
// publisher that sets it in [Attributes] keeps its own value, to name the
// format of a []byte payload, say.
const ContentTypeAttribute = "encore_content_type"

// withContentType is attrs carrying the content type ct, unless they carry
// one already. attrs is the publish's own map, so it is changed in place.
func withContentType(attrs map[string]string, ct string) map[string]string {
	if _, ok := attrs[ContentTypeAttribute]; ok {
		return attrs
	}
	if attrs == nil {
		attrs = map[string]string{}
	}
	attrs[ContentTypeAttribute] = ct
	return attrs
}

func (a Attributes) applyPublish(opts *publishOptions) {
	if opts.attributes == nil {
		opts.attributes = Attributes{}
	}
	maps.Copy(opts.attributes, a)
}

func publishOptionsOf(opts []PublishOption) publishOptions {
	var out publishOptions
	for _, o := range opts {
		o.applyPublish(&out)
	}
	return out
}

// topic holds the shared implementation for Topic and OrderedTopic.
type topic[T any] struct {
	meta  TopicMeta
	codec codec[T]
}

func newTopicOf[T any](name string, cfg TopicConfig, ordered bool) topic[T] {
	return topic[T]{meta: TopicMeta{Name: name, Config: cfg, Ordered: ordered}, codec: codecFor[T]()}
}

// send encodes and publishes a message along with its ordering key (for
// ordered topics) and any Pub/Sub-enabled Request Context fields from ctx. In
// unit tests the message is recorded locally; in system tests it is published
// carrying the test ID.
func (t *topic[T]) send(ctx context.Context, msg T, attrs Attributes, orderingKey string) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	data, err := t.codec.encode(msg)
	if err != nil {
		return "", fmt.Errorf("failed to encode message for topic %s: %w", t.meta.Name, err)
	}
	ctx = testscope.Outgoing(ctx)
	attrs = withContentType(reqfields.ToMessage(ctx, attrs), t.codec.contentType)
	test, err := testscope.Recorder(ctx)
	var id string
	if err == nil {
		if test != nil {
			id, err = test.Publish(t.meta.Name, data, attrs, orderingKey)
		} else {
			id, err = publish(sdkcore.SpanParent(ctx), t.meta.Name, data, attrs, orderingKey)
		}
	}
	if err != nil {
		return "", fmt.Errorf("failed to publish to topic %s: %w", t.meta.Name, err)
	}
	return id, nil
}

// publish publishes a message through the runtime; overridden in tests.
var publish = sdkcore.PubsubPublish

func (t *topic[T]) subscribable() *topic[T] { return t }

// testTopic returns the topic name and decoder for encoretest.
func (t *topic[T]) testTopic() (string, func([]byte) (any, error)) {
	return t.meta.Name, func(b []byte) (any, error) { return t.codec.decode(b) }
}

// Topic is a Pub/Sub topic carrying messages of type T. Each subscription
// receives a copy of every message published to it.
type Topic[T any] struct {
	topic[T]
}

// NewTopic declares a new Pub/Sub topic. Because Encore provisions topics by
// static analysis, NewTopic must be called in a package-level variable
// declaration with a string literal name.
//
// Topic names must be unique across the app, kebab-case (lowercase letters,
// digits, and hyphens, starting with a letter and ending with a letter or
// digit), and at most 63 characters. Do not rename a deployed topic, as
// existing messages will not be delivered under the new name.
func NewTopic[T any](name string, cfg TopicConfig) *Topic[T] {
	return &Topic[T]{newTopicOf[T](name, cfg, false)}
}

// Named references an existing topic declared elsewhere (including in another
// service or language). To declare a new topic, use [NewTopic].
//
// The name must be a string literal so Encore can resolve it statically. The
// type argument T must be specified explicitly; across languages, Encore
// cannot statically verify that T matches the declaring service's type.
//
//	var Signups = pubsub.Named[*SignupEvent]("signups")
func Named[T any](name string) *Topic[T] {
	return &Topic[T]{newTopicOf[T](name, TopicConfig{}, false)}
}

// Publish publishes msg to the topic and returns its message ID. Pass
// [Attributes] to attach message attributes.
//
// Any Request Context fields in ctx configured with PubSub (see
// sdk.encore.dev/v2/reqctx) are propagated to subscription handlers in
// reserved "encore_ctx_<name>" attributes, overriding any conflicting keys in
// opts.
//
// Publish returns once the broker accepts the message. If an error is
// returned, the message was likely not published, though delivery cannot be
// ruled out in the event of a network failure after acceptance.
func (t *Topic[T]) Publish(ctx context.Context, msg T, opts ...PublishOption) (id string, err error) {
	return t.send(ctx, msg, publishOptionsOf(opts).attributes, "")
}

// Name returns the topic's name.
func (t *Topic[T]) Name() string { return t.meta.Name }

// Meta returns metadata about the topic.
func (t *Topic[T]) Meta() TopicMeta { return t.meta }

// OrderedTopic is a Pub/Sub topic that delivers messages sharing the same
// ordering key in publish order.
//
// A failing message is retried before subsequent messages with the same key
// are delivered, which can cause a backlog behind it until the subscription's
// retry limit is reached. On GCP, later messages already received when one
// fails can be handled before its retry, and are then delivered again after
// it, so handlers must be idempotent. Cloud throughput limits apply: 300 messages/second
// per topic on AWS, and 1 MB/second per ordering key on GCP.
type OrderedTopic[T any] struct {
	topic[T]
}

// NewOrderedTopic declares a new ordered Pub/Sub topic. See [NewTopic].
func NewOrderedTopic[T any](name string, cfg TopicConfig) *OrderedTopic[T] {
	return &OrderedTopic[T]{newTopicOf[T](name, cfg, true)}
}

// NamedOrdered references an existing ordered topic by name. See [Named].
func NamedOrdered[T any](name string) *OrderedTopic[T] {
	return &OrderedTopic[T]{newTopicOf[T](name, TopicConfig{}, true)}
}

// Publish publishes msg with orderingKey and returns its message ID. Messages
// sharing the same orderingKey are delivered in publish order. See
// [Topic.Publish] for options and Request Context propagation.
func (t *OrderedTopic[T]) Publish(ctx context.Context, msg T, orderingKey string, opts ...PublishOption) (id string, err error) {
	if orderingKey == "" {
		return "", fmt.Errorf("ordering key for topic %s cannot be empty", t.meta.Name)
	}
	return t.send(ctx, msg, publishOptionsOf(opts).attributes, orderingKey)
}

// Name returns the topic's name.
func (t *OrderedTopic[T]) Name() string { return t.meta.Name }

// Meta returns metadata about the topic.
func (t *OrderedTopic[T]) Meta() TopicMeta { return t.meta }

// codec encodes and decodes messages for a topic.
type codec[T any] struct {
	encode func(T) ([]byte, error)
	decode func([]byte) (T, error)
	// contentType is the payload's format, sent in [ContentTypeAttribute].
	contentType string
}

var protoMessage = reflect.TypeFor[proto.Message]()

// codecFor selects the message codec for type T: raw bytes for []byte,
// protobuf for proto.Message pointers, and JSON for everything else.
func codecFor[T any]() codec[T] {
	t := reflect.TypeFor[T]()
	switch {
	case t == reflect.TypeFor[[]byte]():
		return codec[T]{
			encode:      func(v T) ([]byte, error) { return any(v).([]byte), nil },
			decode:      func(b []byte) (T, error) { return any(b).(T), nil },
			contentType: "application/octet-stream",
		}
	case t.Kind() == reflect.Pointer && t.Implements(protoMessage):
		return codec[T]{
			encode: func(v T) ([]byte, error) { return proto.Marshal(any(v).(proto.Message)) },
			decode: func(b []byte) (T, error) {
				v := reflect.New(t.Elem()).Interface().(T)
				err := proto.Unmarshal(b, any(v).(proto.Message))
				return v, err
			},
			contentType: "application/protobuf",
		}
	default:
		return codec[T]{
			encode: func(v T) ([]byte, error) { return json.Marshal(v) },
			decode: func(b []byte) (T, error) {
				var v T
				if err := json.Unmarshal(b, &v); err != nil {
					return v, fmt.Errorf("invalid JSON for %s: %w", t, err)
				}
				return v, nil
			},
			contentType: "application/json",
		}
	}
}
