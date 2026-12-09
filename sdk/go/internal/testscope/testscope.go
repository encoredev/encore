// Package testscope is which test a resource call belongs to, for the
// resource packages to use the test's own instances: the scope
// encoretest.Begin puts on the context, or, for a call whose context has
// none, the test whose goroutine makes it (see [Scope.ClaimGoroutine]), or
// else the one test that is running.
//
// Outside tests no scope is ever begun, and finding none costs one atomic
// load.
//
// A system test's scope also has what the test's calls and messages carry
// of it, which [Outgoing] adds to those made without it, and its messages
// are sent, where another test's are recorded ([Recorder]).
package testscope

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"sync/atomic"
	"testing"
	"unsafe"

	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/reqfields"
)

// Scope is one test's infrastructure: the core's test scope ID, and the
// handles opened on its instances.
type Scope struct {
	// ID is the core's id for the test.
	ID string
	// T is the test, or nil for a scope a fixture is built in.
	T testing.TB
	// Carried is what the test's calls and messages carry of it: a system
	// test's, nil for any other test.
	Carried *sdkcore.TestCarried

	mu         sync.Mutex
	ended      bool
	postgres   map[string]*sdkcore.PostgresDB
	clickhouse map[string]*sdkcore.ClickHouseDB
	redis      map[string]redisClient
	buckets    map[string]*sdkcore.Bucket
	// labels are the profiler label sets the test's goroutines have.
	labels []unsafe.Pointer
	// secrets and configs are the values the test gave them, by name.
	secrets map[string]string
	configs map[string]any
}

type redisClient struct {
	client *sdkcore.RedisClient
	prefix string
}

var (
	// begun says a scope has begun in the process: until then, no call is a
	// test's, and finding out costs a load.
	begun atomic.Bool
	// active counts the scopes not yet ended.
	active atomic.Int32
	// system says a system test's scope has begun in the process: its tests
	// are system tests.
	system atomic.Bool

	liveMu sync.Mutex
	live   = map[*Scope]struct{}{}
)

// Begin begins a test's scope in the core: t's, named after it for
// diagnostics. End it with [Scope.End].
func Begin(t testing.TB) (*Scope, error) {
	id, err := sdkcore.TestBegin(t.Name())
	if err != nil {
		return nil, err
	}
	s, err := Adopt(id)
	if err != nil {
		sdkcore.TestEnd(id)
		return nil, err
	}
	s.T = t
	return s, nil
}

// Adopt is the scope of the core's test id, begun elsewhere: one a fixture
// is built in.
func Adopt(id string) (*Scope, error) {
	var carried *sdkcore.TestCarried
	if sdkcore.TestSystem() {
		var err error
		if carried, err = sdkcore.TestCarry(id); err != nil {
			return nil, err
		}
	}
	return adopt(id, carried), nil
}

// Fake is a scope the core knows nothing of, carrying carried as a system
// test's scope does what the core says, or nothing for nil: for the tests of
// the packages that act on a call's test. It is live until forget is called.
func Fake(id string, carried *sdkcore.TestCarried) (s *Scope, forget func()) {
	s = adopt(id, carried)
	return s, func() { s.close() }
}

// adopt is the scope of the test id, whose calls and messages carry carried
// of it: nil for a test that is no system test.
func adopt(id string, carried *sdkcore.TestCarried) *Scope {
	s := &Scope{ID: id, Carried: carried}
	liveMu.Lock()
	live[s] = struct{}{}
	liveMu.Unlock()
	active.Add(1)
	if carried != nil {
		// What the test's own code does with the app's resources is
		// recorded as the test's too.
		if !system.Swap(true) {
			sdkcore.SetTestContext(recorded)
		}
	}
	begun.Store(true)
	return s
}

// End ends the test: its handles are freed and its instances released.
// Later calls do nothing.
func (s *Scope) End() {
	if s.close() {
		sdkcore.TestEnd(s.ID)
	}
}

// SaveFixture saves what the scope's resources hold as the fixture name, and
// ends the scope without releasing them.
func (s *Scope) SaveFixture(name string) error {
	if !s.close() {
		return fmt.Errorf("the test %s has ended", s.ID)
	}
	return sdkcore.TestFixtureSave(name, s.ID)
}

// close frees the scope's handles and forgets it, reporting whether it was
// open.
func (s *Scope) close() bool {
	s.mu.Lock()
	if s.ended {
		s.mu.Unlock()
		return false
	}
	s.ended = true
	postgres, clickhouse, redis, buckets := s.postgres, s.clickhouse, s.redis, s.buckets
	s.postgres, s.clickhouse, s.redis, s.buckets = nil, nil, nil, nil
	labels := s.labels
	s.labels = nil
	overrides := len(s.secrets) + len(s.configs)
	s.secrets, s.configs = nil, nil
	s.mu.Unlock()
	unclaim(labels)
	overridden.Add(-int64(overrides))

	liveMu.Lock()
	delete(live, s)
	liveMu.Unlock()
	active.Add(-1)

	for _, db := range postgres {
		db.Close()
	}
	for _, db := range clickhouse {
		db.Close()
	}
	for _, c := range redis {
		c.client.Free()
	}
	for _, b := range buckets {
		b.Free()
	}
	return true
}

type ctxKey struct{}

// With is ctx carrying s: calls made with it, or a context derived from it,
// are s's test's.
func With(ctx context.Context, s *Scope) context.Context {
	return context.WithValue(ctx, ctxKey{}, s)
}

// Lookup is the test a call made with ctx belongs to: the one on ctx, or
// else the one whose goroutine makes the call, or else the one test that is
// running. nil outside tests, or when no test is running, where calls use
// the process's instances. An error when none of those says, as several
// tests are running.
//
// A test's context stays its test's after the test ends: a call made with it
// then fails, rather than use the process's instances.
func Lookup(ctx context.Context) (*Scope, error) {
	if !begun.Load() {
		return nil, nil
	}
	if ctx != nil {
		if s, ok := ctx.Value(ctxKey{}).(*Scope); ok {
			return s, nil
		}
	}
	if active.Load() == 0 {
		return nil, nil
	}
	if s := goroutineScope(); s != nil {
		return s, nil
	}
	return only()
}

// only is the one test that is running, nil for none, and [ErrAmbiguous] for
// several.
func only() (*Scope, error) {
	liveMu.Lock()
	defer liveMu.Unlock()
	switch len(live) {
	case 0:
		return nil, nil
	case 1:
		for s := range live {
			return s, nil
		}
	}
	return nil, ErrAmbiguous
}

// ErrAmbiguous is the error of a call whose context carries no test's scope
// while several tests are running.
var ErrAmbiguous = errors.New("an Encore resource was used with a context that is no test's, " +
	"on a goroutine no test started, while several tests are running, so Encore cannot tell " +
	"which test it belongs to. Each test gets infrastructure of its own: pass the call the " +
	"context encoretest.Begin returned, or one derived from it, or make it on the test's " +
	"goroutine or one the test started")

// Outgoing is the context a call to a service, or a publish, made with ctx
// is made in. For a system test that is ctx with the test added where ctx
// has none: the Request Context field that carries the test's id, and the
// test's span for a context with no span, so that what the app does for the
// test can be found. Anywhere else it is ctx, as it is where no test is
// running: the call then carries none.
//
// It panics with [ErrAmbiguous] where ctx names no test and several are
// running: a call made then would carry no test, and what the app did for
// it would be done on data no test sees, and waited for by none. That is a
// mistake in the test, not a failure for the caller to handle.
func Outgoing(ctx context.Context) context.Context {
	out, err := outgoing(ctx)
	if err != nil {
		panic(err)
	}
	return out
}

// recorded is [Outgoing] for what is only recorded, as an operation's span:
// where no test can be told from another, ctx itself. The operation says so
// if it needs a test.
func recorded(ctx context.Context) context.Context {
	out, err := outgoing(ctx)
	if err != nil {
		return ctx
	}
	return out
}

// outgoing is [Outgoing], failing with [ErrAmbiguous] where it panics.
func outgoing(ctx context.Context) (context.Context, error) {
	if !system.Load() {
		return ctx, nil
	}
	s, err := Lookup(ctx)
	if err != nil {
		return ctx, err
	}
	if s == nil || s.Carried == nil {
		return ctx, nil
	}
	if _, ok := reqfields.From(ctx).Get(reqfields.TestField); !ok {
		ctx = reqfields.SetTest(ctx, s.Carried.Field)
	}
	if s.Carried.Span.IsValid() && !trace.SpanContextFromContext(ctx).IsValid() {
		ctx = trace.ContextWithRemoteSpanContext(ctx, s.Carried.Span)
	}
	return ctx, nil
}

// Recorder is the test that what is published with ctx is recorded for, in
// place of being sent: the test of ctx, as [Lookup] finds it. nil where it
// is sent: outside tests, and in a system test, whose messages the app's
// subscriptions handle, whichever test they are for.
func Recorder(ctx context.Context) (*Scope, error) {
	s, err := Lookup(ctx)
	if err != nil {
		if system.Load() {
			return nil, nil
		}
		return nil, err
	}
	if s != nil && s.Carried != nil {
		return nil, nil
	}
	return s, nil
}

// errEnded is the error of a call for a test that has ended.
func (s *Scope) errEnded() error {
	return fmt.Errorf("the test %s has ended", s.ID)
}

// Postgres is the test's pool for the database name, opened on its instance
// the first time.
func (s *Scope) Postgres(name string) (*sdkcore.PostgresDB, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended {
		return nil, s.errEnded()
	}
	if db, ok := s.postgres[name]; ok {
		return db, nil
	}
	db, err := sdkcore.TestPostgres(s.ID, name)
	if err != nil {
		return nil, err
	}
	if s.postgres == nil {
		s.postgres = map[string]*sdkcore.PostgresDB{}
	}
	s.postgres[name] = db
	return db, nil
}

// PostgresConnString is the connection string of the test's instance of the
// database name, for access.
func (s *Scope) PostgresConnString(name string, access sdkcore.PostgresAccess) (string, error) {
	return sdkcore.TestPostgresConnString(s.ID, name, access)
}

// ClickHouse is the test's handle to the ClickHouse database name, opened on
// its instance the first time.
func (s *Scope) ClickHouse(name string) (*sdkcore.ClickHouseDB, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended {
		return nil, s.errEnded()
	}
	if db, ok := s.clickhouse[name]; ok {
		return db, nil
	}
	db, err := sdkcore.TestClickHouse(s.ID, name)
	if err != nil {
		return nil, err
	}
	if s.clickhouse == nil {
		s.clickhouse = map[string]*sdkcore.ClickHouseDB{}
	}
	s.clickhouse[name] = db
	return db, nil
}

// Redis is the test's client for the Redis database name, opened on its
// instance the first time, and the prefix its keys are stored under.
func (s *Scope) Redis(name string) (*sdkcore.RedisClient, string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended {
		return nil, "", s.errEnded()
	}
	if c, ok := s.redis[name]; ok {
		return c.client, c.prefix, nil
	}
	client, err := sdkcore.TestRedis(s.ID, name)
	if err != nil {
		return nil, "", err
	}
	if s.redis == nil {
		s.redis = map[string]redisClient{}
	}
	c := redisClient{client: client, prefix: client.KeyPrefix()}
	s.redis[name] = c
	return c.client, c.prefix, nil
}

// Bucket is the test's instance of the bucket name, opened the first time.
func (s *Scope) Bucket(name string) (*sdkcore.Bucket, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended {
		return nil, s.errEnded()
	}
	if b, ok := s.buckets[name]; ok {
		return b, nil
	}
	b, err := sdkcore.TestBucket(s.ID, name)
	if err != nil {
		return nil, err
	}
	if s.buckets == nil {
		s.buckets = map[string]*sdkcore.Bucket{}
	}
	s.buckets[name] = b
	return b, nil
}

// Publish records a message the test published to topic, returning its id.
// It is not sent. A system test's messages are, and are not recorded: see
// [Recorder].
func (s *Scope) Publish(topic string, payload []byte, attrs map[string]string, orderingKey string) (string, error) {
	return sdkcore.TestPublish(s.ID, topic, payload, attrs, orderingKey)
}

// Of is the test a helper of encoretest's, called with ctx, is for: as
// [Lookup] finds it, and an error where it finds none.
func Of(ctx context.Context) (*Scope, error) {
	s, err := Lookup(ctx)
	if err != nil {
		return nil, err
	}
	if s == nil {
		return nil, errors.New("encoretest: the context is no test's: pass the context encoretest.Begin returned")
	}
	return s, nil
}

// Fatal fails the test of s, or panics for a fixture's setup, which has none.
func Fatal(s *Scope, format string, args ...any) {
	if s != nil && s.T != nil {
		s.T.Helper()
		s.T.Fatalf(format, args...)
	}
	panic(fmt.Sprintf(format, args...))
}
