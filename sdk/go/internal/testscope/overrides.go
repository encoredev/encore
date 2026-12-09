package testscope

import (
	"fmt"
	"sync"
	"sync/atomic"
)

// The values tests give secrets and configs, in place of the app's.
//
// A secret's Value and a config's Get take no context, so a read finds its
// test by the goroutine it is on (see [Scope.ClaimGoroutine]), or else as
// the one test running. A read on a goroutine no test started, while several
// tests run and one of them gave the secret or config a value, can't be
// placed, and panics: there is no error to return.
//
// A test that did not begin a scope gives the process its values instead,
// which encoretest allows only where t.Setenv is allowed, in a test that
// runs alone.

var (
	// overridden counts the values given, the tests' and the process's:
	// until there is one, a read costs a load.
	overridden atomic.Int64

	overridesMu sync.Mutex
	// secrets and configs are the process's values, by name: a name has one
	// scope across the app.
	secrets = map[string]string{}
	configs = map[string]any{}
)

// SetSecret makes value the secret name's for the process, until restore is
// called, which puts back what it was.
func SetSecret(name, value string) (restore func()) {
	return setProcess(secrets, name, value)
}

// SetConfig makes value the config name's for the process until restore is
// called.
func SetConfig(name string, value any) (restore func()) {
	return setProcess(configs, name, value)
}

// SetSecret makes value the secret name's in the test until restore is
// called, or the test ends.
func (s *Scope) SetSecret(name, value string) (restore func()) {
	return setScope(s, func(s *Scope) *map[string]string { return &s.secrets }, name, value)
}

// SetConfig makes value the config name's in the test until restore is
// called, or the test ends.
func (s *Scope) SetConfig(name string, value any) (restore func()) {
	return setScope(s, func(s *Scope) *map[string]any { return &s.configs }, name, value)
}

// Secret is the value a test gave the secret name, if the read is placed in
// one that did, or else the process's, if a test gave it one.
func Secret(name string) (string, bool) {
	return read("secret", name, func(s *Scope) map[string]string { return s.secrets }, secrets)
}

// Config is the value a test gave the config name, as [Secret] finds it.
func Config(name string) (any, bool) {
	return read("config", name, func(s *Scope) map[string]any { return s.configs }, configs)
}

func setProcess[V any](m map[string]V, name string, value V) (restore func()) {
	overridesMu.Lock()
	defer overridesMu.Unlock()
	prev, had := m[name]
	m[name] = value
	if !had {
		overridden.Add(1)
	}
	return func() {
		overridesMu.Lock()
		defer overridesMu.Unlock()
		if had {
			m[name] = prev
		} else if _, ok := m[name]; ok {
			delete(m, name)
			overridden.Add(-1)
		}
	}
}

func setScope[V any](s *Scope, field func(*Scope) *map[string]V, name string, value V) (restore func()) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended {
		return func() {}
	}
	m := field(s)
	if *m == nil {
		*m = map[string]V{}
	}
	prev, had := (*m)[name]
	(*m)[name] = value
	if !had {
		overridden.Add(1)
	}
	return func() {
		s.mu.Lock()
		defer s.mu.Unlock()
		// An ended test's values went with it.
		if s.ended {
			return
		}
		m := *field(s)
		if had {
			m[name] = prev
		} else if _, ok := m[name]; ok {
			delete(m, name)
			overridden.Add(-1)
		}
	}
}

// read is the value of the kind ("secret", "config") of name in the test
// the read is placed in, of it from the tests' own values, or else the
// process's.
func read[V any](kind, name string, of func(*Scope) map[string]V, process map[string]V) (V, bool) {
	var zero V
	if overridden.Load() == 0 {
		return zero, false
	}
	s := goroutineScope()
	if s == nil {
		var err error
		if s, err = only(); err != nil && anyGave(name, of) {
			panic(fmt.Sprintf("encore: the %s %q was read on a goroutine no test started, while "+
				"several tests are running and one of them gave it a value of its own, so Encore "+
				"cannot tell which value to read: read it on the test's goroutine, or one the "+
				"test started", kind, name))
		}
	}
	if s != nil {
		s.mu.Lock()
		v, ok := of(s)[name]
		s.mu.Unlock()
		if ok {
			return v, true
		}
	}
	overridesMu.Lock()
	defer overridesMu.Unlock()
	v, ok := process[name]
	return v, ok
}

// anyGave reports whether a running test gave name a value.
func anyGave[V any](name string, of func(*Scope) map[string]V) bool {
	liveMu.Lock()
	defer liveMu.Unlock()
	for s := range live {
		s.mu.Lock()
		_, ok := of(s)[name]
		s.mu.Unlock()
		if ok {
			return true
		}
	}
	return false
}
