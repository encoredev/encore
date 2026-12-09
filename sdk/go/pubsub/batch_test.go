package pubsub

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"testing"

	"google.golang.org/protobuf/types/known/structpb"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// fakeBatch replaces the runtime's batch publishing for the test, answering
// each message with answer(i, entry): its id, or an error.
func fakeBatch(t *testing.T, answer func(int, sdkcore.PublishEntry) (string, error)) *[][]sdkcore.PublishEntry {
	var calls [][]sdkcore.PublishEntry
	prev := publishBatch
	publishBatch = func(_ []byte, _ string, entries []sdkcore.PublishEntry) ([]string, []error, error) {
		calls = append(calls, entries)
		ids, errs := make([]string, len(entries)), make([]error, len(entries))
		for i, e := range entries {
			ids[i], errs[i] = answer(i, e)
		}
		return ids, errs, nil
	}
	t.Cleanup(func() { publishBatch = prev })
	return &calls
}

func TestABatchAnswersInOrder(t *testing.T) {
	calls := fakeBatch(t, func(i int, _ sdkcore.PublishEntry) (string, error) {
		return fmt.Sprintf("id-%d", i), nil
	})
	ctx := msgTenant.With(context.Background(), "acme")
	given := Attributes{"source": "web", "encore_ctx_forged": "x"}
	ids, err := TopicRef[Publisher[string]](NewTopic[string]("events", TopicConfig{})).PublishBatch(ctx, []BatchMessage[string]{
		{Data: "a", Attributes: given},
		{Data: "b"},
	})
	if err != nil {
		t.Fatal(err)
	}
	if want := []string{"id-0", "id-1"}; fmt.Sprint(ids) != fmt.Sprint(want) {
		t.Errorf("ids = %v, want %v", ids, want)
	}
	if len(*calls) != 1 {
		t.Fatalf("%d calls, want 1", len(*calls))
	}
	sent := (*calls)[0]
	if string(sent[0].Payload) != `"a"` || string(sent[1].Payload) != `"b"` {
		t.Errorf("payloads %q, %q", sent[0].Payload, sent[1].Payload)
	}
	if want := map[string]string{"source": "web", "encore_ctx_msg-tenant": "ImFjbWUi", ContentTypeAttribute: "application/json"}; !maps.Equal(sent[0].Attrs, want) {
		t.Errorf("message 0's attributes %v, want %v", sent[0].Attrs, want)
	}
	if want := map[string]string{"encore_ctx_msg-tenant": "ImFjbWUi", ContentTypeAttribute: "application/json"}; !maps.Equal(sent[1].Attrs, want) {
		t.Errorf("message 1's attributes %v, want %v", sent[1].Attrs, want)
	}
	if len(given) != 2 {
		t.Errorf("PublishBatch changed the caller's attributes: %v", given)
	}
	if sent[0].OrderingKey != "" || sent[1].OrderingKey != "" {
		t.Error("a plain topic's messages have ordering keys")
	}
}

func TestABatchThatPartlyFailsSaysWhich(t *testing.T) {
	boom := errors.New("boom")
	fakeBatch(t, func(i int, _ sdkcore.PublishEntry) (string, error) {
		if i == 1 {
			return "", boom
		}
		return fmt.Sprintf("id-%d", i), nil
	})
	ids, err := NewTopic[string]("events", TopicConfig{}).PublishBatch(context.Background(), []BatchMessage[string]{
		{Data: "a"}, {Data: "b"}, {Data: "c"},
	})
	var batchErr *BatchError
	if !errors.As(err, &batchErr) {
		t.Fatalf("err = %v, want a *BatchError", err)
	}
	if want := []string{"id-0", "", "id-2"}; fmt.Sprint(ids) != fmt.Sprint(want) || fmt.Sprint(batchErr.IDs) != fmt.Sprint(want) {
		t.Errorf("ids = %q and %q, want %q", ids, batchErr.IDs, want)
	}
	if batchErr.Errs[0] != nil || batchErr.Errs[2] != nil || !errors.Is(batchErr.Errs[1], boom) {
		t.Errorf("errs = %v", batchErr.Errs)
	}
	if !errors.Is(err, boom) {
		t.Error("the batch error does not unwrap to the message's")
	}
}

func TestAnEmptyBatchPublishesNothing(t *testing.T) {
	calls := fakeBatch(t, func(int, sdkcore.PublishEntry) (string, error) { return "id", nil })
	ids, err := NewTopic[string]("events", TopicConfig{}).PublishBatch(context.Background(), nil)
	if ids != nil || err != nil {
		t.Errorf("PublishBatch = %v, %v", ids, err)
	}
	if len(*calls) != 0 {
		t.Error("an empty batch called the runtime")
	}
}

func TestABatchTooLargeIsRefused(t *testing.T) {
	calls := fakeBatch(t, func(int, sdkcore.PublishEntry) (string, error) { return "id", nil })
	msgs := make([]BatchMessage[string], MaxBatchSize+1)
	if ids, err := NewTopic[string]("events", TopicConfig{}).PublishBatch(context.Background(), msgs); ids != nil || err == nil {
		t.Errorf("PublishBatch = %v, %v", ids, err)
	}
	if len(*calls) != 0 {
		t.Error("a batch too large called the runtime")
	}
}

func TestAnOrderedBatchPassesItsKeys(t *testing.T) {
	calls := fakeBatch(t, func(int, sdkcore.PublishEntry) (string, error) { return "id", nil })
	changes := OrderedTopicRef[OrderedPublisher[string]](NewOrderedTopic[string]("changes", TopicConfig{}))
	if _, err := changes.PublishBatch(context.Background(), []OrderedBatchMessage[string]{
		{Data: "a", OrderingKey: "k1"},
		{Data: "b", OrderingKey: "k2", Attributes: Attributes{"x": "y"}},
	}); err != nil {
		t.Fatal(err)
	}
	sent := (*calls)[0]
	if sent[0].OrderingKey != "k1" || sent[1].OrderingKey != "k2" || sent[1].Attrs["x"] != "y" {
		t.Errorf("sent %+v", sent)
	}

	if _, err := changes.PublishBatch(context.Background(), []OrderedBatchMessage[string]{
		{Data: "a", OrderingKey: "k1"}, {Data: "b"},
	}); err == nil {
		t.Error("publishing a message without an ordering key succeeded")
	}
	if len(*calls) != 1 {
		t.Error("a batch with a message without a key called the runtime")
	}
}

// Each message names its payload's format, unless its publisher does.
func TestAMessageCarriesItsContentType(t *testing.T) {
	var sent []map[string]string
	prev := publish
	publish = func(_ []byte, _ string, _ []byte, attrs map[string]string, _ string) (string, error) {
		sent = append(sent, attrs)
		return "id", nil
	}
	t.Cleanup(func() { publish = prev })
	calls := fakeBatch(t, func(int, sdkcore.PublishEntry) (string, error) { return "id", nil })

	ctx := context.Background()
	own := Attributes{ContentTypeAttribute: "application/avro"}
	for _, publish := range []func() error{
		func() error { _, err := NewTopic[string]("json", TopicConfig{}).Publish(ctx, "hi"); return err },
		func() error { _, err := NewTopic[[]byte]("raw", TopicConfig{}).Publish(ctx, []byte{0xff}); return err },
		func() error {
			_, err := NewTopic[*structpb.Value]("proto", TopicConfig{}).Publish(ctx, structpb.NewNumberValue(1))
			return err
		},
		func() error {
			_, err := NewTopic[[]byte]("avro", TopicConfig{}).Publish(ctx, []byte{0}, own)
			return err
		},
		func() error {
			_, err := NewTopic[[]byte]("avro", TopicConfig{}).PublishBatch(ctx, []BatchMessage[[]byte]{{Data: []byte{0}, Attributes: own}})
			return err
		},
	} {
		if err := publish(); err != nil {
			t.Fatal(err)
		}
	}
	want := []string{"application/json", "application/octet-stream", "application/protobuf", "application/avro"}
	for i, want := range want {
		if got := sent[i][ContentTypeAttribute]; got != want {
			t.Errorf("message %d's content type is %q, want %q", i, got, want)
		}
	}
	if got := (*calls)[0][0].Attrs[ContentTypeAttribute]; got != "application/avro" {
		t.Errorf("the batch's message's content type is %q, want the publisher's own", got)
	}
}
