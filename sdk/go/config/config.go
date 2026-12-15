// Package config provides typed application configuration defined in TOML or
// JSON files alongside your code, with support for live updates while the
// application is running.
//
// Declare a config as a package-level variable parameterized by its Go struct
// type. Encore's parser recognizes the declaration and derives a validation
// schema from the type, so the config name must be a string literal:
//
//	import "sdk.encore.dev/v2/config"
//
//	type Checkout struct {
//		// Maximum number of items allowed in a single order.
//		MaxItems   int             `json:"max_items" config:"min=1,max=500"`
//		Currencies []string        `json:"currencies,omitempty"`
//		Timeout    config.Duration `json:"timeout"`
//	}
//
//	var checkout = config.New[Checkout]("checkout")
//
//	func limit() int {
//		return checkout.Get().MaxItems
//	}
//
// # Scope
//
// A config's scope determines which services own and can read it. Set it via
// the Scope field in [Options]; if omitted, it defaults to [Service]:
//
//   - [Service] (default): the config belongs to the declaring service. Two
//     services can declare configs with the same name and distinct values.
//     Must be declared inside a service.
//   - [Shared]: a single app-wide value that any service may read; each
//     reading service is recorded as a consumer.
//   - [Global]: a single app-wide value readable by every service without
//     being recorded as a per-service dependency.
//
// A config name has one scope across the application: a name declared as
// [Shared] or [Global] cannot also be declared as a [Service] config.
//
// Encore parses the scope statically, so pass it as a literal constant in
// [Options] rather than via a variable:
//
//	var flags = config.New[Flags]("flags", config.Options{Scope: config.Shared})
//
// # Values
//
// Define config values in a TOML or JSON file named after the config alongside
// the declaring service's encore.service.json (or alongside encore.app.json
// for [Shared] and [Global] configs), such as checkout.config.toml or
// checkout.config.json. Environment-specific override files are merged field
// by field on top of the base file:
//
//	checkout.config.toml              all environments
//	checkout.production.config.toml   production-type environments
//	checkout.@prod-eu.config.toml     the environment named "prod-eu"
//	checkout.user.config.toml         local personal overrides (your own `encore run` only)
//
// User override files are gitignored and never apply in tests or deployed
// environments.
//
// Encore validates config values against the derived schema before starting a
// service, refusing to start if a value is invalid. Fields are required unless
// they are pointers, carry `omitempty` in their json tag, or are tagged
// `config:"optional"`. Field keys match the json tag name (or the Go field
// name if untagged) case-sensitively, following encoding/json/v2. Validation
// constraints go in the `config` tag: `min=`, `max=`, `min_len=`, `max_len=`,
// `min_items=`, `max_items=`, and `pattern=` (which must appear last). Use
// [Duration] for durations written as strings like "30s" or "1h30m".
//
// # Secrets
//
// A config struct field can reference a secret instead of holding a plain
// value. Give the field type *secrets.Secret[string] and tag it with
// `config:"secret=<Name>"` (config files cannot override secret fields):
//
//	type Stripe struct {
//		Endpoint string                  `json:"endpoint"`
//		APIKey   *secrets.Secret[string] `json:"api_key" config:"secret=StripeKey"`
//	}
//
// The referenced secret must share the config's scope (a service secret for a
// service config, or a shared/global secret for a shared/global config) and be
// declared in code with secrets.New. Encore reports an error if the referenced
// secret is not declared.
//
// # Live updates
//
// Config values can change while the application is running without a restart,
// either by editing config files under `encore run` or by deploying updated
// values. [Config.Get] returns the current value, and [Config.OnChange]
// invokes a callback whenever a new value arrives. Treat the value returned by
// [Config.Get] as read-only, because cached snapshots share slices and maps.
package config

import (
	"encoding/json/v2"
	"fmt"
	"sync"
	"sync/atomic"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/secretplaceholder"
	"sdk.encore.dev/v2/internal/testscope"
)

// Scope specifies which services own and can access a config, configured via
// [Options.Scope].
type Scope int

const (
	// Service scopes a config to the declaring service (the default). It must
	// be declared inside a service.
	Service Scope = iota
	// Shared scopes a config to a single app-wide value. Each service that
	// reads it is recorded as a consumer. May be declared outside a service.
	Shared
	// Global scopes a config to a single app-wide value available to every
	// service without being recorded as a per-service dependency. May be
	// declared outside a service.
	Global
)

// Config is a typed handle to an application config value.
type Config[T any] struct {
	name  string
	scope Scope

	mu     sync.Mutex
	cached atomic.Pointer[snapshot[T]]
}

// snapshot holds a decoded config value for a specific revision.
type snapshot[T any] struct {
	currentRevision func() uint64
	revision        uint64
	value           T
}

// Options configures a config declaration. All fields are optional and parsed
// statically by Encore, so they must be constant literals.
type Options struct {
	// Scope controls which services own and can read the config: [Service]
	// (the default), [Shared], or [Global]. Because Encore parses this
	// statically, pass a constant literal rather than a variable.
	Scope Scope

	// Tags attach key-value metadata to this config for policy evaluation
	// (for example, {"data": "pci"}). Keys and values must contain only
	// lowercase letters, digits, "_", and "-", up to 63 characters, and keys
	// must start with a letter. Keys starting with "encore" are reserved. Up
	// to 32 tags are allowed. Tags are parsed statically, so the map must be a
	// literal of string literals; they are not visible at runtime.
	Tags map[string]string
}

// New declares a typed config with the given name and optional [Options]. If
// opts is omitted, the config defaults to [Service] scope.
//
// New is statically recognized by Encore's parser: calls must appear at
// package scope assigned to a variable, with name as a string literal, the
// config struct type as the type argument, and at most one literal [Options]
// value. [Service]-scoped configs must be declared inside a service.
func New[T any](name string, opts ...Options) *Config[T] {
	c := &Config[T]{name: name}
	for _, o := range opts {
		c.scope = o.Scope
	}
	return c
}

// Name returns the name the config was declared with.
func (c *Config[T]) Name() string {
	return c.name
}

// Get returns the current config value.
//
// Get cannot fail under normal operation because the runtime validates each
// config value against its schema before starting the service and before
// applying updates. Each revision is decoded once and cached until the config
// changes. Treat the returned value as read-only.
func (c *Config[T]) Get() T {
	value, _ := c.get()
	return value
}

// get returns the current config value and its revision. In tests, values set
// via encoretest.SetConfig take precedence.
func (c *Config[T]) get() (T, uint64) {
	if v, ok := testscope.Config(c.name); ok {
		return v.(T), 0
	}
	s := c.cached.Load()
	if !s.current() {
		s = c.load()
	}
	return s.value, s.revision
}

func (s *snapshot[T]) current() bool {
	return s != nil && (s.currentRevision == nil || s.currentRevision() == s.revision)
}

// Serialize decoding so all readers of a revision share one snapshot.
func (c *Config[T]) load() *snapshot[T] {
	c.mu.Lock()
	defer c.mu.Unlock()
	s := c.cached.Load()
	if s.current() {
		return s
	}

	var currentRevision func() uint64
	if s == nil {
		var err error
		currentRevision, err = sdkcore.ConfigRevisionReader(c.name)
		if err != nil {
			panic(fmt.Sprintf("encore: config %q: %v", c.name, err))
		}
	} else {
		currentRevision = s.currentRevision
	}

	raw := []byte("{}")
	var revision uint64
	if currentRevision != nil {
		var err error
		_, revision, raw, err = sdkcore.ConfigGet(c.name)
		if err != nil {
			panic(fmt.Sprintf("encore: config %q: %v", c.name, err))
		}
		// Seal secret placeholders coming from the runtime.
		raw, err = secretplaceholder.Seal(raw)
		if err != nil {
			panic(fmt.Sprintf("encore: config %q: the runtime's value is not JSON (%v). This is a bug in Encore.", c.name, err))
		}
	}
	var value T
	if err := json.Unmarshal(raw, &value); err != nil {
		if currentRevision == nil {
			panic(fmt.Sprintf("encore: config %q has no value, and its type cannot be read from no fields: %v", c.name, err))
		}
		panic(fmt.Sprintf("encore: config %q satisfies the schema Encore derived from its type, but encoding/json could not read it (%v). This is a bug in Encore.", c.name, err))
	}
	s = &snapshot[T]{currentRevision: currentRevision, revision: revision, value: value}
	c.cached.Store(s)
	return s
}

// testConfig returns the config's name for encoretest.
func (c *Config[T]) testConfig() string {
	return c.name
}

func init() {
	testscope.ConfigOf = func(config any) string {
		return config.(interface{ testConfig() string }).testConfig()
	}
}

// OnChange registers f to be called whenever the config value changes while
// the process is running. Rapid updates are coalesced so f receives the latest
// value once. Callbacks run sequentially on a dedicated goroutine.
func (c *Config[T]) OnChange(f func(T)) {
	found, revision, err := sdkcore.ConfigRevision(c.name)
	if err != nil || !found {
		// No live updates are available for this config.
		return
	}
	wait := func(after uint64) (uint64, error) {
		return sdkcore.ConfigWait(c.name, after, time.Minute)
	}
	go c.listen(revision, wait, f)
}

// listen invokes f with the latest config value whenever the revision advances
// past the last revision delivered to f, stopping when wait returns an error.
func (c *Config[T]) listen(revision uint64, wait func(after uint64) (uint64, error), f func(T)) {
	for {
		next, err := wait(revision)
		if err != nil {
			return
		}
		if next > revision {
			value, read := c.get()
			// The value we just read may already be newer than next; advance
			// to the max so the next wait does not return immediately with the
			// same value.
			revision = max(next, read)
			f(value)
		}
	}
}
