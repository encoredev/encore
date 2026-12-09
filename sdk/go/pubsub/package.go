// Package pubsub provides typed Pub/Sub topics and subscriptions. Declare a
// topic as a package-level variable parameterized by its message type, and
// attach subscriptions with a handler function.
//
//	type SignupEvent struct {
//		UserID string
//	}
//
//	var Signups = pubsub.NewTopic[*SignupEvent]("signups", pubsub.TopicConfig{})
//
//	var _ = pubsub.NewSubscription(Signups, "send-welcome", pubsub.SubscriptionConfig[*SignupEvent]{
//		Handler: sendWelcome,
//	})
//
//	func sendWelcome(ctx context.Context, msg pubsub.Message[*SignupEvent]) error {
//		log.Printf("welcome, %s", msg.Data.UserID)
//		return nil
//	}
//
//	func signedUp(ctx context.Context, userID string) error {
//		_, err := Signups.Publish(ctx, &SignupEvent{UserID: userID})
//		return err
//	}
//
// # Encodings
//
// Message encoding is determined by the topic's type parameter: []byte is sent
// raw, [proto.Message] values are encoded as protocol buffers, and all other
// types are encoded as JSON. Because encoding is part of the topic's type,
// publishers and subscribers always agree on the wire format.
//
// # Ordered topics
//
// An [OrderedTopic] delivers messages that share the same ordering key in
// publish order. Pass the ordering key to [OrderedTopic.Publish].
//
// # Batches
//
// PublishBatch publishes up to [MaxBatchSize] messages using as few requests
// as possible. Batch publishing is not atomic; partial failures return a
// [*BatchError] detailing which messages failed and why.
//
// # References
//
// Topics cannot be passed around as values because Encore determines which
// services publish to a topic by statically analyzing calls to its methods. To
// pass a topic to helper code, create a permission-scoped reference with
// [TopicRef] (or [OrderedTopicRef]):
//
//	var publisher = pubsub.TopicRef[pubsub.Publisher[*SignupEvent]](Signups)
//
// [proto.Message]: https://pkg.go.dev/google.golang.org/protobuf/proto#Message
package pubsub
