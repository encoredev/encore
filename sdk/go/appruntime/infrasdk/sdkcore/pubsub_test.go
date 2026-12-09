package sdkcore

import (
	"strings"
	"testing"
)

// A batch crosses the C ABI with its payloads pinned in place (cgo checks
// the pointers it is passed). The runtime here configures no topic, which the
// core publishes to as to one that fails each message.
func TestABatchAnswersEachMessage(t *testing.T) {
	ids, errs, err := PubsubPublishBatch(nil, "events", []PublishEntry{
		{Payload: []byte(`"a"`), Attrs: map[string]string{"source": "web"}},
		{Payload: nil, OrderingKey: "k"},
	})
	if err != nil {
		t.Fatalf("the batch was refused: %v", err)
	}
	if len(ids) != 2 || ids[0] != "" || ids[1] != "" {
		t.Errorf("ids = %q, want two empty", ids)
	}
	if len(errs) != 2 || errs[0] == nil || !strings.Contains(errs[0].Error(), "not configured") || errs[1] == nil {
		t.Errorf("errs = %v, want each message's", errs)
	}
}

func TestABatchTooLargeIsRefused(t *testing.T) {
	ids, errs, err := PubsubPublishBatch(nil, "events", make([]PublishEntry, 1001))
	if err == nil || ids != nil || errs != nil {
		t.Errorf("PubsubPublishBatch = %v, %v, %v; want it refused", ids, errs, err)
	}
}

func TestAnEmptyBatchAnswersNothing(t *testing.T) {
	ids, errs, err := PubsubPublishBatch(nil, "events", nil)
	if ids != nil || errs != nil || err != nil {
		t.Errorf("PubsubPublishBatch = %v, %v, %v", ids, errs, err)
	}
}
