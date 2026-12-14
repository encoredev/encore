package secrets

import (
	"errors"
	"sync"
	"testing"

	"sdk.encore.dev/v2/internal/testscope"
)

func TestOnlySuccessfulLookupsAreCached(t *testing.T) {
	mgr := NewManager()
	missing := errors.New("missing required secret")
	calls := 0
	lookup := func(string) ([]byte, bool, error) {
		calls++
		switch calls {
		case 1:
			return nil, false, nil
		case 2:
			return nil, false, missing
		default:
			return []byte{}, true, nil
		}
	}
	if _, ok, err := mgr.get("Key", lookup); ok || err != nil {
		t.Fatal("expected an absent optional secret")
	}
	if _, ok, err := mgr.get("Key", lookup); ok || err != missing {
		t.Fatal("expected the required secret error")
	}
	for range 2 {
		if val, ok, err := mgr.get("Key", lookup); !ok || err != nil || val != "" {
			t.Fatal("expected a configured empty value")
		}
	}
	if calls != 3 {
		t.Errorf("got %d lookups, want 3", calls)
	}
}

func TestOverrideTakesPrecedenceOverCachedValue(t *testing.T) {
	mgr := NewManager()
	lookup := func(string) ([]byte, bool, error) { return []byte("configured"), true, nil }
	if _, ok, err := mgr.get("Key", lookup); !ok || err != nil {
		t.Fatal("could not prime the cache")
	}
	t.Run("override", func(t *testing.T) {
		t.Cleanup(testscope.SetSecret("Key", "override"))
		if val, ok, err := mgr.GetOptional("Key"); val != "override" || !ok || err != nil {
			t.Fatal("expected the test override")
		}
	})
	if val, ok, err := mgr.Get("Key"); val != "configured" || !ok || err != nil {
		t.Fatal("expected the configured value after the override ended")
	}
}

func TestConcurrentReads(t *testing.T) {
	mgr := NewManager()
	lookup := func(key string) ([]byte, bool, error) { return []byte(key), true, nil }
	var wg sync.WaitGroup
	for range 16 {
		wg.Go(func() {
			for _, key := range []string{"First", "Second"} {
				if val, ok, err := mgr.get(key, lookup); val != key || !ok || err != nil {
					t.Error("unexpected secret value")
				}
			}
		})
	}
	wg.Wait()
}
