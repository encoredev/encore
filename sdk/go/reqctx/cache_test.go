package reqctx_test

import (
	"context"
	"fmt"
	"net/http"
	"sync"
	"sync/atomic"
	"testing"

	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/reqctx"
)

func TestDecodedFieldSnapshot(t *testing.T) {
	ctx := currentUser.With(t.Context(), user{ID: "first"})
	ctx, live := reqfields.WithLive(ctx)
	got, ok := currentUser.Get(ctx)
	if !ok || got.ID != "first" {
		t.Fatalf("first read: %+v, %v", got, ok)
	}
	got.ID = "changed"
	if again, _ := sameUser.Get(ctx); again.ID != "first" {
		t.Fatalf("mutated value: %+v", again)
	}

	// Another service can bind the same name to a different Go type.
	type idOnly struct {
		ID string `json:"id"`
	}
	if v, ok := reqctx.Named[idOnly]("user").Get(ctx); !ok || v.ID != "first" {
		t.Fatalf("other type: %+v, %v", v, ok)
	}

	derived := currentUser.With(ctx, user{ID: "second"})
	live.Store(derived)
	if got, _ := currentUser.Get(ctx); got.ID != "second" {
		t.Fatalf("live read: %+v", got)
	}
	live.Store(currentUser.Without(derived))
	if _, ok := currentUser.Get(ctx); ok {
		t.Fatal("removed field visible")
	}
	if got, _ := currentUser.Get(derived); got.ID != "second" {
		t.Fatal("derived context changed")
	}
}

type customID string

var decodedIDs atomic.Int64

func (id *customID) UnmarshalText(text []byte) error {
	decodedIDs.Add(1)
	*id = customID(text)
	return nil
}

func TestNestedCustomDecoderRunsEveryTime(t *testing.T) {
	type session struct{ IDs [1]customID }
	f := reqctx.Named[session]("session")
	ctx := f.With(t.Context(), session{IDs: [1]customID{"abc"}})
	before := decodedIDs.Load()
	for range 2 {
		if v, ok := f.Get(ctx); !ok || v.IDs[0] != "abc" {
			t.Fatalf("got %+v, %v", v, ok)
		}
	}
	if n := decodedIDs.Load() - before; n != 2 {
		t.Fatalf("decoded %d times, want 2", n)
	}
}

func TestConcurrentFieldReads(t *testing.T) {
	fields := make([]*reqctx.Field[string], 6)
	ctx := t.Context()
	for i := range fields {
		f := reqctx.Named[string](fmt.Sprintf("name-%d", i))
		ctx = f.With(ctx, f.Name())
		fields[i] = f
	}
	var wg sync.WaitGroup
	for i := range 16 {
		wg.Go(func() {
			for n := range 60 {
				f := fields[(n+i)%len(fields)]
				if got, ok := f.Get(ctx); !ok || got != f.Name() {
					t.Errorf("%s read as %q, %v", f.Name(), got, ok)
					return
				}
			}
		})
	}
	wg.Wait()
}

func BenchmarkFieldGet(b *testing.B) {
	parent := context.Background()
	h := http.Header{}
	reqctx.Inject(currentUser.With(parent, user{ID: "abc", Email: "a@example.test"}), h)
	for _, reads := range []int{1, 5, 20} {
		b.Run(fmt.Sprintf("reads-%d", reads), func(b *testing.B) {
			b.ReportAllocs()
			for b.Loop() {
				ctx := reqctx.Extract(parent, h)
				for range reads {
					if v, ok := currentUser.Get(ctx); !ok || v.ID != "abc" {
						b.Fatal(v, ok)
					}
				}
			}
		})
	}
}
