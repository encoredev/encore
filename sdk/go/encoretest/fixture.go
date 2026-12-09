package encoretest

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"sync/atomic"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testscope"
)

// Fixture represents a saved resource state that tests can start from instead
// of empty, migrated resources—for example, a database pre-populated with seed
// rows.
//
//	var seeded = encoretest.NewFixture("users.seeded", func(ctx context.Context) error {
//		_, err := db.Exec(ctx, "INSERT INTO users (name) VALUES ('ada'), ('grace')")
//		return err
//	})
//
//	func TestListUsers(t *testing.T) {
//		ctx := encoretest.Begin(t, encoretest.WithFixture(seeded))
//		// …
//	}
//
// The setup function runs once per test run, the first time any test starts
// from the fixture, regardless of how many tests, goroutines, or test binaries
// use it. It runs as normal application code with a context bound to the
// fixture's resources. The resulting state of every resource touched by setup
// is saved, and each test starting from the fixture receives its own writable
// copy. Untouched resources start in their default empty state (or, for a
// fixture created with [Fixture.Extend], in the parent fixture's saved state).
//
// Databases, object buckets, and Redis databases are saved. Fixtures are cached
// across test runs while the application source is unchanged, except when a
// fixture touches a Redis database, in which case it is cached only for the
// current test run.
type Fixture struct {
	name   string
	parent *Fixture
	setup  func(ctx context.Context) error

	mu    sync.Mutex
	built bool
	err   error
}

// NewFixture declares a named fixture. The name uniquely identifies the
// fixture across all test binaries in the app: two fixtures with the same name
// refer to the same state, built by whichever runs first.
func NewFixture(name string, setup func(ctx context.Context) error) *Fixture {
	return &Fixture{name: name, setup: setup}
}

// Extend declares a fixture built on top of f. Its setup function starts from
// the state saved by f.
func (f *Fixture) Extend(name string, setup func(ctx context.Context) error) *Fixture {
	return &Fixture{name: name, parent: f, setup: setup}
}

// Name returns the fixture's name.
func (f *Fixture) Name() string { return f.name }

// defaultFixture is the default fixture configured by UseFixture.
var defaultFixture atomic.Pointer[Fixture]

// UseFixture sets f as the default fixture for every test in the current test
// binary unless overridden with [WithFixture] or [WithoutFixture]. Call
// UseFixture from TestMain or an init function; calling it after a test has
// begun panics.
func UseFixture(f *Fixture) {
	if begun.Load() {
		panic("encoretest: UseFixture called after a test began; call it from TestMain or an init function")
	}
	defaultFixture.Store(f)
}

// build ensures the fixture has been built by this process or another.
func (f *Fixture) build() error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if !f.built {
		f.err = f.buildOnce()
		f.built = true
	}
	return f.err
}

func (f *Fixture) buildOnce() error {
	parent := ""
	if f.parent != nil {
		if err := f.parent.build(); err != nil {
			return err
		}
		parent = f.parent.name
	}
	id, err := sdkcore.TestFixtureAcquire(f.name, parent)
	if err != nil {
		return f.failed(err.Error())
	}
	if id == "" {
		return nil
	}

	// Run setup in its own isolated scope, starting from the parent's state.
	s, err := testscope.Adopt(id)
	if err != nil {
		sdkcore.TestFixtureFail(f.name, err.Error())
		sdkcore.TestEnd(id)
		return f.failed(err.Error())
	}
	if err := runSetup(s, f.setup); err != nil {
		msg := "setup failed: " + err.Error()
		sdkcore.TestFixtureFail(f.name, msg)
		s.End()
		return f.failed(msg)
	}
	if err := s.SaveFixture(f.name); err != nil {
		return f.failed(err.Error())
	}
	return nil
}

// runSetup runs setup in scope s on a dedicated goroutine associated with s,
// converting any panic or runtime.Goexit into an error.
func runSetup(s *testscope.Scope, setup func(context.Context) error) error {
	done := make(chan error, 1)
	go func() {
		// Default error if setup calls runtime.Goexit without returning or panicking.
		err := errors.New("setup exited its goroutine")
		defer func() {
			if r := recover(); r != nil {
				err = fmt.Errorf("panicked: %v", r)
			}
			done <- err
		}()
		ctx := claimGoroutine(context.Background(), s)
		err = setup(testscope.With(ctx, s))
	}()
	return <-done
}

func (f *Fixture) failed(reason string) error {
	return fmt.Errorf("cannot start from fixture %q: %s", f.name, reason)
}
