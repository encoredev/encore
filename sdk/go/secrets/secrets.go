// Package secrets provides typed access to application secrets.
//
// Declare a secret as a package-level variable. Encore's parser recognizes the
// declaration statically and provisions the secret, so the name must be a
// string literal:
//
//	import "sdk.encore.dev/v2/secrets"
//
//	var apiKey = secrets.New[string]("APIKey")
//
//	func authorization() string {
//		return "Bearer " + apiKey.Value()
//	}
//
// # Scope
//
// A secret's scope determines which services own and can access it. Set it via
// [Config.Scope] in [New]; if omitted, it defaults to [Service]:
//
//   - [Service] (default): the secret belongs to the declaring service. Two
//     services can declare secrets with the same name and distinct values, so
//     adding a secret to one service never collides with or silently reuses a
//     name from another. Must be declared inside a service.
//   - [Shared]: a single app-wide secret value. Any service may declare it,
//     and each service that reads it is granted access.
//   - [Global]: a single app-wide secret value available to every service
//     without explicit per-service grants.
//
// Encore parses the scope statically, so pass a constant literal in [Config]
// rather than a variable:
//
//	var webhookKey = secrets.New[string]("WebhookKey", secrets.Config{Scope: secrets.Shared})
//
// Prefer [Service] scope whenever possible: shared secrets couple services
// together, and widening a secret's scope later is easier than narrowing it.
//
// # Values
//
// A secret holds a string value that remains fixed for the lifetime of the
// process; updated values take effect when the service restarts.
//
// In local environments (`encore run` and `encore test`), an unset secret
// returns the empty string `""`, making it easy to skip optional integrations
// with `if apiKey.Value() == ""`. In deployed environments, [Secret.Value]
// panics if the secret is unset or cannot be read, failing only requests that
// depend on it.
//
// # Documentation
//
// The doc comment on a secret declaration is displayed wherever secrets are
// managed (such as the Encore Cloud dashboard). Use it to document what the
// secret is for, who issues it, and how to rotate it. You can also set
// [Config.Description] when a doc comment is not practical; if both are
// present, the doc comment takes precedence:
//
//	// Issued by Acme Pay. Rotate it in their portal under Settings → API.
//	var apiKey = secrets.New[string]("APIKey")
package secrets

import (
	"errors"
	"fmt"

	infra "sdk.encore.dev/v2/appruntime/infrasdk/secrets"
	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/internal/secretplaceholder"
)

// Handle is implemented by both [*Secret] and [*OptionalSecret], accepted by
// test helpers such as encoretest.SetSecret.
type Handle interface {
	Name() string
	isSecret()
}

// Value constrains the types a [Secret] may hold (currently string).
type Value interface {
	string
}

// Secret is a typed handle to a single application secret.
//
// Passing *Secret[string] instead of a plain string lets functions require a
// secret handle explicitly:
//
//	func sign(key *secrets.Secret[string]) { /* ... */ }
//
// Each secret name has a single scope across the app, so the runtime looks up
// secrets by name regardless of scope.
type Secret[T Value] struct {
	// The json:"-" tag lets encoding/json/v2 marshal Secret as {} instead of
	// rejecting a struct with no exported fields or json tags.
	name string `json:"-"`
}

// Scope specifies which services own and can access a secret, configured via
// [Config.Scope].
type Scope int

const (
	// Service scopes a secret to the declaring service (the default). It must
	// be declared inside a service.
	Service Scope = iota
	// Shared scopes a secret to a single app-wide value. Each service that
	// reads it is granted access. May be declared outside a service.
	Shared
	// Global scopes a secret to a single app-wide value available to every
	// service without explicit per-service grants. May be declared outside a
	// service.
	Global
)

// Config configures a secret declaration. All fields are optional and parsed
// statically by Encore, so they must be constant literals.
type Config struct {
	// Description explains what the secret is, who issues it, and how to
	// rotate it. It is displayed wherever secret values are managed. If the
	// declaration has a doc comment, the doc comment takes precedence.
	Description string

	// Scope controls which services own and can read the secret: [Service]
	// (the default), [Shared], or [Global]. Because Encore parses this
	// statically, pass a constant literal rather than a variable.
	Scope Scope

	// Tags attach key-value metadata to this secret for policy evaluation
	// (for example, {"data": "pci"}). Keys and values must contain only
	// lowercase letters, digits, "_", and "-", up to 63 characters, and keys
	// must start with a letter. Keys starting with "encore" are reserved. Up
	// to 32 tags are allowed. Tags are parsed statically, so the map must be a
	// literal of string literals; they are not visible at runtime.
	Tags map[string]string
}

// New declares a secret with the given name and optional [Config]. If cfg is
// omitted, the secret defaults to [Service] scope.
//
// New is statically recognized by Encore's parser: calls must appear at
// package scope assigned to a variable, with name as a string literal and at
// most one literal [Config] value. [Service]-scoped secrets must be declared
// inside a service. Secret values are loaded lazily on first call to
// [Secret.Value].
func New[T Value](name string, cfg ...Config) *Secret[T] {
	return &Secret[T]{name: name}
}

// Name returns the name the secret was declared with.
//
// Because two services can declare distinct [Service]-scoped secrets with the
// same name, Name only uniquely identifies a secret within its declaring
// service.
func (s *Secret[T]) Name() string {
	return s.name
}

// Value returns the secret's value. In local environments, an unset secret
// returns the zero value ("").
//
// In deployed environments, Value panics if the secret is unset or cannot be
// read. The panic message names the secret and never includes secret values.
func (s *Secret[T]) Value() T {
	raw, _, err := infra.Get(s.name)
	if err != nil {
		panic(err.Error())
	}
	// Unset locally: returns the empty string.
	return T(raw)
}

// String returns a redacted representation of s so logging or formatting a
// Secret cannot leak its value.
func (s *Secret[T]) String() string {
	return fmt.Sprintf("Secret(%s: *********)", s.name)
}

// UnmarshalJSON enables using *Secret as a field type in a config struct
// tagged `config:"secret=Name"`. It only accepts sealed placeholders produced
// by the config package and rejects raw JSON values (such as config file
// literals or HTTP requests) without echoing the input, so pasted secrets are
// never leaked in errors.
func (s *Secret[T]) UnmarshalJSON(data []byte) error {
	name, err := secretplaceholder.Open(data)
	if err != nil {
		return errors.New("a secret field of a config reads the secret its tag names: config can't set it")
	}
	s.name = name
	return nil
}

func (*Secret[T]) isSecret() {}

// OptionalSecret is a typed handle to an optional application secret.
//
// Unlike [Secret], an OptionalSecret may be left unset in environments not
// matched by [OptionalConfig.RequiredIn]. Calling [OptionalSecret.Value]
// returns (value, true) when set, or ("", false) when unset — in both local
// and deployed environments.
type OptionalSecret[T Value] struct {
	name string `json:"-"`
}

// OptionalConfig configures an optional secret declaration. All fields are
// optional and parsed statically by Encore, so they must be constant literals.
type OptionalConfig struct {
	// Description explains what the secret is, who issues it, and how to
	// rotate it. It is displayed wherever secret values are managed. If the
	// declaration has a doc comment, the doc comment takes precedence.
	Description string

	// Scope controls which services own and can read the secret: [Service]
	// (the default), [Shared], or [Global].
	Scope Scope

	// Tags attach key-value metadata to this secret for policy evaluation.
	Tags map[string]string

	// RequiredIn specifies the environments in which this optional secret is
	// still required to be set for deploys, using Encore's envset syntax (for
	// example env.Production, "production | name(staging)", or
	// "production & cloud(aws)"). When empty, the secret is optional in all
	// environments.
	RequiredIn env.Set
}

// NewOptional declares an optional secret with the given name and optional
// [OptionalConfig]. If cfg is omitted, the secret defaults to [Service] scope
// and is optional in every environment.
//
// NewOptional is statically recognized by Encore's parser: calls must appear at
// package scope assigned to a variable, with name as a string literal and at
// most one literal [OptionalConfig] value.
func NewOptional[T Value](name string, cfg ...OptionalConfig) *OptionalSecret[T] {
	return &OptionalSecret[T]{name: name}
}

// Name returns the name the optional secret was declared with.
func (s *OptionalSecret[T]) Name() string {
	return s.name
}

// Value returns the secret's value and true if the secret is set, or the zero
// value and false if it is unset (in both local and deployed environments).
//
// Panics only if a configured secret cannot be read. The panic message names
// the secret and never includes secret values.
func (s *OptionalSecret[T]) Value() (T, bool) {
	raw, ok, err := infra.GetOptional(s.name)
	if err != nil {
		panic(err.Error())
	}
	if !ok {
		var zero T
		return zero, false
	}
	return T(raw), true
}

// String returns a redacted representation of s so logging or formatting an
// OptionalSecret cannot leak its value.
func (s *OptionalSecret[T]) String() string {
	return fmt.Sprintf("OptionalSecret(%s: *********)", s.name)
}

// UnmarshalJSON enables using *OptionalSecret as a field type in a config
// struct tagged `config:"secret=Name"`.
func (s *OptionalSecret[T]) UnmarshalJSON(data []byte) error {
	name, err := secretplaceholder.Open(data)
	if err != nil {
		return errors.New("a secret field of a config reads the secret its tag names: config can't set it")
	}
	s.name = name
	return nil
}

func (*OptionalSecret[T]) isSecret() {}
