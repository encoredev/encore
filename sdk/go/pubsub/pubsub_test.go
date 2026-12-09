package pubsub

import (
	"context"
	"errors"
	"reflect"
	"testing"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/structpb"
)

func TestCodecsRoundTripByMessageType(t *testing.T) {
	type event struct{ UserID string }
	j := codecFor[*event]()
	b, err := j.encode(&event{UserID: "u1"})
	if err != nil || string(b) != `{"UserID":"u1"}` {
		t.Fatalf("JSON encode = %s, %v", b, err)
	}
	got, err := j.decode(b)
	if err != nil || got.UserID != "u1" {
		t.Errorf("JSON decode = %+v, %v", got, err)
	}
	if _, err := j.decode([]byte("not json")); err == nil {
		t.Error("decoding something that is not JSON succeeded")
	}

	raw := codecFor[[]byte]()
	if b, _ := raw.encode([]byte{0, 1, 2}); string(b) != "\x00\x01\x02" {
		t.Errorf("raw encode = %q", b)
	}

	want, _ := structpb.NewStruct(map[string]any{"user_id": "u1"})
	p := codecFor[*structpb.Struct]()
	b, err = p.encode(want)
	if err != nil {
		t.Fatal(err)
	}
	msg, err := p.decode(b)
	if err != nil || !proto.Equal(msg, want) {
		t.Errorf("protobuf decode = %v, %v", msg, err)
	}
}

// A message's names match its fields' exactly, as the payload's redaction
// matches them: a key in another case sets no field.
func TestAMessagesNamesMatchExactly(t *testing.T) {
	type signup struct {
		Email string `json:"email"`
	}
	got, err := codecFor[*signup]().decode([]byte(`{"EMAIL": "a@b.c"}`))
	if err != nil || got.Email != "" {
		t.Errorf("decode = %+v, %v", got, err)
	}
}

func TestAnOrderedTopicNeedsAKey(t *testing.T) {
	changes := NewOrderedTopic[string]("changes", TopicConfig{})
	if _, err := changes.Publish(context.Background(), "x", ""); err == nil {
		t.Error("publishing without an ordering key succeeded")
	}
}

func TestReferencesAreScopedToTheirPermissions(t *testing.T) {
	events := NewTopic[string]("events", TopicConfig{ExactlyOnce: true})
	ref := TopicRef[Publisher[string]](events)
	if meta := ref.Meta(); meta.Name != "events" || !meta.Config.ExactlyOnce || meta.Ordered {
		t.Errorf("Meta = %+v", meta)
	}

	changes := NamedOrdered[string]("changes")
	ordered := OrderedTopicRef[OrderedPublisher[string]](changes)
	if meta := ordered.Meta(); meta.Name != "changes" || !meta.Ordered {
		t.Errorf("Meta = %+v", meta)
	}
}

// The constraints are basic interfaces, so a type satisfies one exactly when
// it implements it: a plain topic's permissions are no ordered topic's, and
// the other way around, so asking for the wrong one does not compile.
func TestPermissionsBelongToTheirKindOfTopic(t *testing.T) {
	plain := reflect.TypeFor[TopicPerms[string]]()
	ordered := reflect.TypeFor[OrderedTopicPerms[string]]()
	cases := []struct {
		perm           reflect.Type
		plain, ordered bool
	}{
		{reflect.TypeFor[Publisher[string]](), true, false},
		{reflect.TypeFor[OrderedPublisher[string]](), false, true},
	}
	for _, c := range cases {
		if got := c.perm.Implements(plain); got != c.plain {
			t.Errorf("%v satisfies TopicPerms: %v, want %v", c.perm, got, c.plain)
		}
		if got := c.perm.Implements(ordered); got != c.ordered {
			t.Errorf("%v satisfies OrderedTopicPerms: %v, want %v", c.perm, got, c.ordered)
		}
	}
}

// Every permission a constraint admits that the SDK defines, its reference
// implements.
var (
	_ Publisher[string]        = topicRef[string]{}
	_ OrderedPublisher[string] = orderedTopicRef[string]{}
)

func TestAPanickingHandlerFails(t *testing.T) {
	err := handle(context.Background(), func(context.Context, Message[string]) error {
		panic("boom")
	}, Message[string]{})
	if err == nil {
		t.Fatal("a panicking handler did not fail")
	}
	want := errors.New("x")
	if err := handle(context.Background(), func(context.Context, Message[string]) error { return want }, Message[string]{}); err != want {
		t.Errorf("handle = %v, want the handler's error", err)
	}
}

func TestAttributesMerge(t *testing.T) {
	opts := publishOptionsOf([]PublishOption{
		Attributes{"a": "1", "b": "2"},
		Attributes{"b": "3"},
	})
	if opts.attributes["a"] != "1" || opts.attributes["b"] != "3" {
		t.Errorf("attributes = %v", opts.attributes)
	}
	if publishOptionsOf(nil).attributes != nil {
		t.Error("no options gave attributes")
	}
}
