package testscope

import (
	"context"
	"errors"
	"runtime/pprof"
	"strings"
	"testing"
)

// claim runs f on a goroutine with labels of s's own, claimed for s, as
// encoretest.Begin gives the test's goroutine, and waits for it.
func claim(s *Scope, f func()) {
	done := make(chan struct{})
	go func() {
		defer close(done)
		pprof.SetGoroutineLabels(pprof.WithLabels(context.Background(), pprof.Labels("encore.test", s.ID)))
		s.ClaimGoroutine()
		f()
	}()
	<-done
}

// on runs f on a goroutine started from the calling one, and waits for it.
func on(f func()) {
	done := make(chan struct{})
	go func() {
		defer close(done)
		f()
	}()
	<-done
}

// A call with no test's context belongs to the test whose goroutine makes
// it, at any depth, though several tests run; once the test ends, its
// goroutines are placed as any other.
func TestACallBelongsToTheTestOfItsGoroutine(t *testing.T) {
	a, b := adopt("a", nil), adopt("b", nil)
	t.Cleanup(func() { a.close(); b.close() })

	for _, s := range []*Scope{a, b} {
		claim(s, func() {
			if got, err := Lookup(context.Background()); got != s || err != nil {
				t.Errorf("on %s's goroutine: %v, %v", s.ID, got, err)
			}
			on(func() {
				on(func() {
					if got, err := Lookup(context.Background()); got != s || err != nil {
						t.Errorf("on a goroutine %s's started: %v, %v", s.ID, got, err)
					}
				})
			})
			// The context still wins.
			if got, _ := Lookup(With(context.Background(), a)); got != a {
				t.Errorf("with a's context on %s's goroutine: %v", s.ID, got)
			}
			// Labels set by the test's code are no test's.
			pprof.Do(context.Background(), pprof.Labels("mine", "x"), func(context.Context) {
				if _, err := Lookup(context.Background()); !errors.Is(err, ErrAmbiguous) {
					t.Errorf("under labels of the code's own: %v", err)
				}
			})
		})
	}
	if _, err := Lookup(context.Background()); !errors.Is(err, ErrAmbiguous) {
		t.Errorf("on a goroutine no test started: %v", err)
	}

	claim(b, func() {
		b.close()
		if got, err := Lookup(context.Background()); got != a || err != nil {
			t.Errorf("on the goroutine of b, ended, with a the one running: %v, %v", got, err)
		}
	})
}

// A test's values are its own, read on its goroutines; a read that can't be
// placed panics only while a running test gave the name a value.
func TestATestsValuesAreItsOwn(t *testing.T) {
	a, b := adopt("a", nil), adopt("b", nil)
	t.Cleanup(func() { a.close(); b.close() })

	restore := a.SetSecret("key", "a's")
	b.SetSecret("key", "b's")
	a.SetConfig("limits", 1)

	claim(a, func() {
		on(func() {
			if v, ok := Secret("key"); v != "a's" || !ok {
				t.Errorf("a reads %q, %v", v, ok)
			}
			if v, ok := Config("limits"); v != 1 || !ok {
				t.Errorf("a's config is %v, %v", v, ok)
			}
		})
	})
	claim(b, func() {
		if v, _ := Secret("key"); v != "b's" {
			t.Errorf("b reads %q", v)
		}
		if _, ok := Config("limits"); ok {
			t.Error("b reads a's config")
		}
	})

	// No goroutine of either: which value is meant can't be told.
	if msg := panicked(func() { Secret("key") }); !strings.Contains(msg, `secret "key"`) {
		t.Errorf("an unplaced read of a secret both gave a value: %q", msg)
	}
	if msg := panicked(func() { Config("other") }); msg != "" {
		t.Errorf("an unplaced read of a config no test gave a value panicked: %s", msg)
	}

	// Restored, a's value is gone; ended, b's is.
	restore()
	claim(a, func() {
		if _, ok := Secret("key"); ok {
			t.Error("a's restored secret is still given")
		}
	})
	b.close()
	if v, ok := Secret("key"); ok {
		t.Errorf("with a the one running, which gave none, the secret is %q", v)
	}
}

// panicked is what f panicked with, or "" if it did not.
func panicked(f func()) (msg string) {
	defer func() {
		if r := recover(); r != nil {
			msg = r.(string)
		}
	}()
	f()
	return ""
}
