package pubsub

import "context"

// TopicPerms constrains the permission interfaces accepted by [TopicRef]:
// [Publisher], or an interface embedding it. For ordered topics, use
// [OrderedTopicPerms].
type TopicPerms[T any] interface {
	Publish(ctx context.Context, msg T, opts ...PublishOption) (id string, err error)
	Meta() TopicMeta
}

// Publisher grants permission to publish messages to a [Topic]. Pass it as the
// type parameter to [TopicRef] to create a reference that can be passed freely
// within a service without triggering Encore's static analysis restrictions on
// *Topic values:
//
//	var MyTopic = pubsub.NewTopic[Msg](...)
//	var ref = pubsub.TopicRef[pubsub.Publisher[Msg]](MyTopic)
type Publisher[T any] interface {
	// Publish publishes a single message to the topic.
	Publish(ctx context.Context, msg T, opts ...PublishOption) (id string, err error)

	// PublishBatch publishes a batch of messages to the topic.
	PublishBatch(ctx context.Context, msgs []BatchMessage[T]) (ids []string, err error)

	// Meta returns metadata about the topic.
	Meta() TopicMeta
}

// TopicRef returns a permission-scoped interface reference to topic that can
// be passed freely within a service, bypassing the static analysis
// restrictions on direct *Topic values.
//
// The type argument P (satisfying [TopicPerms]) declares which operations the
// reference grants; the calling service receives those permissions, and the
// returned reference exposes only those methods.
//
//	var MyTopic = pubsub.NewTopic[Msg](...)
//	var ref = pubsub.TopicRef[pubsub.Publisher[Msg]](MyTopic)
//	// ref.Publish(...) can now be used to publish messages to MyTopic.
func TopicRef[P TopicPerms[T], T any](topic *Topic[T]) P {
	return any(topicRef[T]{Topic: topic}).(P)
}

type topicRef[T any] struct {
	*Topic[T]
}

// OrderedTopicPerms constrains the permission interfaces accepted by
// [OrderedTopicRef]: [OrderedPublisher], or an interface embedding it. Because
// Publish requires an ordering key, [Publisher] cannot be used with ordered
// topics and [OrderedPublisher] cannot be used with plain topics.
type OrderedTopicPerms[T any] interface {
	Publish(ctx context.Context, msg T, orderingKey string, opts ...PublishOption) (id string, err error)
	Meta() TopicMeta
}

// OrderedPublisher grants permission to publish messages to an [OrderedTopic].
// Use it with [OrderedTopicRef], analogous to [Publisher] with [TopicRef].
type OrderedPublisher[T any] interface {
	// Publish publishes a single message to the topic with an ordering key.
	Publish(ctx context.Context, msg T, orderingKey string, opts ...PublishOption) (id string, err error)

	// PublishBatch publishes a batch of ordered messages to the topic.
	PublishBatch(ctx context.Context, msgs []OrderedBatchMessage[T]) (ids []string, err error)

	// Meta returns metadata about the topic.
	Meta() TopicMeta
}

// OrderedTopicRef returns a permission-scoped interface reference to an
// [OrderedTopic], analogous to [TopicRef].
//
//	var Changes = pubsub.NewOrderedTopic[Change](...)
//	var ref = pubsub.OrderedTopicRef[pubsub.OrderedPublisher[Change]](Changes)
func OrderedTopicRef[P OrderedTopicPerms[T], T any](topic *OrderedTopic[T]) P {
	return any(orderedTopicRef[T]{OrderedTopic: topic}).(P)
}

type orderedTopicRef[T any] struct {
	*OrderedTopic[T]
}
