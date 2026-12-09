package testscope

import (
	"context"
	"time"
)

// The package-private parts of resources that encoretest needs, set by the
// packages that declare them.
var (
	// TopicOf is a pubsub topic's name, and the decoding of its messages.
	TopicOf func(topic any) (name string, decode func([]byte) (any, error))

	// SubscriptionOf is a pubsub subscription's topic and name, and a
	// function handing its handler a message under ctx.
	SubscriptionOf func(sub any) (topic, name string, deliver func(ctx context.Context, msg Message) error)

	// ConfigOf is a config's name: a config name has one scope across the
	// app, so it is all a test needs to give the config a value.
	ConfigOf func(config any) (name string)
)

// Message is a message a test published, as a subscription is handed it.
type Message struct {
	ID          string
	Data        []byte
	Attributes  map[string]string
	OrderingKey string
	PublishTime time.Time
	// Attempt is which delivery of the message this is, from 1.
	Attempt int
}
