package redis

import (
	"context"
	"errors"
	"fmt"
	"sync"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// Publishing to channels, and subscribing to them.
//
// This is Redis's own channel messaging, where a message reaches whoever is
// subscribed at that moment and nobody else. For messages that are kept until
// they are handled, use package pubsub.
//
// Subscribing is written out here rather than generated with the group's
// commands: it returns a subscription, not a reply.

// Subscribe subscribes to one or more Redis pub/sub channels on a dedicated
// connection. Unlike package pubsub, Redis pub/sub is ephemeral and delivers
// messages only to active subscribers.
func (c PubsubCommands) Subscribe(ctx context.Context, channels ...string) (*Subscription, error) {
	return subscribe(ctx, c.t, channels, nil)
}

// Psubscribe subscribes to Redis pub/sub channels matching one or more
// glob-style patterns on a dedicated connection.
func (c PubsubCommands) Psubscribe(ctx context.Context, patterns ...string) (*Subscription, error) {
	return subscribe(ctx, c.t, nil, patterns)
}

// Subscribe subscribes to one or more Redis pub/sub channels.
// See [PubsubCommands.Subscribe].
func (c PubsubReadCommands) Subscribe(ctx context.Context, channels ...string) (*Subscription, error) {
	return subscribe(ctx, c.t, channels, nil)
}

// Psubscribe subscribes to Redis pub/sub channels matching one or more
// glob-style patterns. See [PubsubCommands.Psubscribe].
func (c PubsubReadCommands) Psubscribe(ctx context.Context, patterns ...string) (*Subscription, error) {
	return subscribe(ctx, c.t, nil, patterns)
}

// Message is a message received on a [Subscription].
type Message struct {
	// Channel is the name of the channel the message was published to.
	Channel string
	// Payload is the raw message payload as published.
	Payload []byte
}

// ErrClosed is returned by [Subscription.Next] after the subscription has been closed.
var ErrClosed = errors.New("redis: subscription closed")

// Subscription represents an active Redis pub/sub subscription on a dedicated
// connection. Call [Subscription.Close] when finished to unsubscribe and close
// the connection.
type Subscription struct {
	sub      *sdkcore.RedisSubscription
	messages chan Message
	// done is closed by Close, so a delivery nobody is waiting for does not
	// keep the subscription open.
	done      chan struct{}
	closeOnce sync.Once
	// mu guards the handle's release against closing it, which may come
	// after the subscription ended by itself.
	mu    sync.Mutex
	freed bool
	// err is what ended the subscription, if not Close; read after messages
	// is closed.
	err error
}

func subscribe(ctx context.Context, t target, channels, patterns []string) (*Subscription, error) {
	client, _, err := t.open(ctx)
	if err != nil {
		return nil, err
	}
	sub, err := client.Subscribe(sdkcore.SpanParent(ctx), encodeList(channels), encodeList(patterns))
	if err != nil {
		return nil, fmt.Errorf("redis: %w", err)
	}
	s := &Subscription{
		sub:      sub,
		messages: make(chan Message),
		done:     make(chan struct{}),
	}
	go s.receive()
	return s, nil
}

// receive delivers messages until the subscription is closed, then releases
// it: nothing waits on it any more by then.
func (s *Subscription) receive() {
	defer close(s.messages)
	defer func() {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.freed = true
		s.sub.Free()
	}()
	for {
		channel, payload, ok, err := s.sub.Next()
		if err != nil {
			s.err = fmt.Errorf("redis: %w", err)
			return
		}
		if !ok {
			return
		}
		select {
		case s.messages <- Message{Channel: string(channel), Payload: payload}:
		case <-s.done:
			return
		}
	}
}

// Next waits for and returns the next message. It returns [ErrClosed] after
// the subscription is closed, or ctx.Err() if ctx is canceled first.
func (s *Subscription) Next(ctx context.Context) (Message, error) {
	select {
	case m, ok := <-s.messages:
		if !ok {
			if s.err != nil {
				return Message{}, s.err
			}
			return Message{}, ErrClosed
		}
		return m, nil
	case <-ctx.Done():
		return Message{}, ctx.Err()
	}
}

// Messages returns a channel that receives published messages and is closed
// when the subscription ends.
func (s *Subscription) Messages() <-chan Message {
	return s.messages
}

// Close unsubscribes and closes the subscription. Safe to call multiple times.
func (s *Subscription) Close() error {
	s.closeOnce.Do(func() {
		close(s.done)
		s.mu.Lock()
		defer s.mu.Unlock()
		if !s.freed {
			s.sub.Close()
		}
	})
	return nil
}
