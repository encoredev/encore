package encoretest

import (
	"encoding/json/jsontext"
	"encoding/json/v2"
	"reflect"
	"slices"
	"strings"
	"testing"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/config"
	"sdk.encore.dev/v2/internal/secretplaceholder"
	"sdk.encore.dev/v2/internal/testscope"
	"sdk.encore.dev/v2/secrets"
)

// guardEnv is set via t.Setenv when SetSecret or SetConfig is used without
// Begin, enforcing Go's rule that process-wide overrides cannot be combined
// with t.Parallel.
const guardEnv = "ENCORETEST_OVERRIDES"

const (
	// secretInSystemTest is the error message when SetSecret is called in a system test.
	secretInSystemTest = "cannot override secrets in a system test because services read their own values; " +
		"configure test secrets in secrets.test.toml instead"

	// configInSystemTest is the error message when SetConfig is called in a system test.
	configInSystemTest = "cannot override configs in a system test because services read their own values; " +
		"configure test configs in <name>.test.config.toml instead"
)

// SetSecret overrides s with value for the remainder of t and restores the
// previous value when t ends.
//
// Because s.Value takes no context, it resolves the test from the calling
// goroutine (t's goroutine or any goroutine t spawned). A read from an
// unassociated goroutine also sees the override if t is the only test running,
// and panics if multiple tests are running concurrently. Overrides are
// isolated per test, so tests that call [Begin] and SetSecret can run in
// parallel.
//
// In a subtest that did not call [Begin], the override applies to its parent
// test until the subtest ends. In a test with no [Begin] ancestor, the
// override applies process-wide and, like t.Setenv, cannot be used in parallel
// tests or tests with parallel ancestors.
//
// SetSecret cannot be used in system tests, where services read their own
// values; configure test secrets in secrets.test.toml instead.
func SetSecret[T secrets.Value](t testing.TB, s *secrets.Secret[T], value string) {
	t.Helper()
	requireTestMode(t)
	if sdkcore.TestSystem() {
		t.Fatal("encoretest: " + secretInSystemTest)
	}
	test := scopeOf(t)
	if test == nil {
		t.Setenv(guardEnv, "1")
		t.Cleanup(testscope.SetSecret(s.Name(), value))
		return
	}
	if err := sdkcore.TestSetSecret(test.ID, s.Name(), []byte(value)); err != nil {
		t.Fatalf("encoretest: %v", err)
	}
	t.Cleanup(test.SetSecret(s.Name(), value))
}

// SetConfig overrides c with value for the remainder of t and restores the
// previous value when t ends. The value is validated against the config's
// schema, failing t if it does not match. Secret fields are omitted from
// validation and continue to read their underlying secrets as usual.
//
// Because c.Get takes no context, isolation follows the same goroutine rules
// as [SetSecret]: tests that call [Begin] and SetConfig can run in parallel,
// while tests without [Begin] apply a process-wide override that cannot be
// used in parallel tests.
//
// SetConfig cannot be used in system tests, where services read their own
// values; configure test values in the config's test config file instead.
func SetConfig[T any](t testing.TB, c *config.Config[T], value T) {
	t.Helper()
	requireTestMode(t)
	if sdkcore.TestSystem() {
		t.Fatal("encoretest: " + configInSystemTest)
	}
	name := testscope.ConfigOf(c)
	given, err := configJSON(value)
	if err != nil {
		t.Fatalf("encoretest: value for config %s cannot be marshaled as JSON: %v", name, err)
	}
	// Validate through the runtime core in the test's scope, or a temporary
	// scope if the test did not call Begin.
	test := scopeOf(t)
	own := test != nil
	if !own {
		t.Setenv(guardEnv, "1")
		id, err := sdkcore.TestBegin(t.Name())
		if err != nil {
			t.Fatalf("encoretest: %v", err)
		}
		defer sdkcore.TestEnd(id)
		test = &testscope.Scope{ID: id}
	}
	held, err := sdkcore.TestSetConfig(test.ID, name, given)
	if err != nil {
		t.Fatalf("encoretest: %v", err)
	}
	// Decode the runtime's value the same way the config package does,
	// preserving secret placeholders.
	raw, err := secretplaceholder.Seal(held)
	if err != nil {
		t.Fatalf("encoretest: config %s: %v", name, err)
	}
	var read T
	if err := json.Unmarshal(raw, &read); err != nil {
		t.Fatalf("encoretest: config %s: %v", name, err)
	}
	if own {
		t.Cleanup(test.SetConfig(name, read))
	} else {
		t.Cleanup(testscope.SetConfig(name, read))
	}
}

// scopeOf returns the test scope for t: the scope started by t, or else the
// current goroutine's scope (for a subtest sharing its parent's scope). It
// returns nil if t has no test scope, meaning overrides apply process-wide.
func scopeOf(t testing.TB) *testscope.Scope {
	if s := testOf(t); s != nil {
		return s
	}
	return testscope.Goroutine()
}

// requireTestMode fails t if the binary is not running in test mode.
func requireTestMode(t testing.TB) {
	t.Helper()
	if !sdkcore.TestScopesEnabled() {
		t.Fatal("encoretest: " + notATest)
	}
}

// testOf returns the scope started by t, or nil if t did not call Begin.
func testOf(t testing.TB) *testscope.Scope {
	testsMu.Lock()
	defer testsMu.Unlock()
	return tests[t]
}

// configJSON marshals value to JSON, stripping secret fields that cannot be
// set directly through config overrides.
func configJSON(value any) ([]byte, error) {
	data, err := json.Marshal(value)
	if err != nil {
		return nil, err
	}
	return dropSecrets(reflect.TypeOf(value), data), nil
}

// isSecret reports whether t is a secrets.Secret or a pointer to one.
func isSecret(t reflect.Type) bool {
	for t.Kind() == reflect.Pointer {
		t = t.Elem()
	}
	return t.PkgPath() == "sdk.encore.dev/v2/secrets" && strings.HasPrefix(t.Name(), "Secret[")
}

// hasSecret reports whether a value of type t can contain a secret field.
func hasSecret(t reflect.Type, seen map[reflect.Type]bool) bool {
	if t == nil || seen[t] {
		return false
	}
	seen[t] = true
	if isSecret(t) {
		return true
	}
	switch t.Kind() {
	case reflect.Pointer, reflect.Slice, reflect.Array, reflect.Map:
		return hasSecret(t.Elem(), seen)
	case reflect.Struct:
		for i := range t.NumField() {
			if hasSecret(t.Field(i).Type, seen) {
				return true
			}
		}
	}
	return false
}

// dropSecrets removes secret fields from the JSON representation v of type t,
// preserving the raw JSON tokens of untouched values (so large integers are not
// coerced to float64).
func dropSecrets(t reflect.Type, v jsontext.Value) jsontext.Value {
	if !hasSecret(t, map[reflect.Type]bool{}) {
		return v
	}
	for t.Kind() == reflect.Pointer {
		t = t.Elem()
	}
	switch t.Kind() {
	case reflect.Slice, reflect.Array:
		var items []jsontext.Value
		if json.Unmarshal(v, &items) != nil {
			return v
		}
		for i, item := range items {
			items[i] = dropSecrets(t.Elem(), item)
		}
		v, _ = json.Marshal(items)
	case reflect.Map:
		var m map[string]jsontext.Value
		if json.Unmarshal(v, &m) != nil {
			return v
		}
		for k, item := range m {
			m[k] = dropSecrets(t.Elem(), item)
		}
		v, _ = json.Marshal(m)
	case reflect.Struct:
		var m map[string]jsontext.Value
		if json.Unmarshal(v, &m) != nil {
			return v
		}
		dropFields(t, m)
		v, _ = json.Marshal(m)
	}
	return v
}

// dropFields removes secret fields of struct type t from the JSON object map m.
func dropFields(t reflect.Type, m map[string]jsontext.Value) {
	for i := range t.NumField() {
		f := t.Field(i)
		name, embedded := jsonName(f)
		switch {
		case name == "-":
		case embedded:
			// Embedded struct fields are promoted into the enclosing JSON object.
			ft := f.Type
			if ft.Kind() == reflect.Pointer {
				ft = ft.Elem()
			}
			dropFields(ft, m)
		case isSecret(f.Type):
			delete(m, name)
		case f.IsExported():
			if child, ok := m[name]; ok {
				m[name] = dropSecrets(f.Type, child)
			}
		}
	}
}

// jsonName returns the JSON key used by encoding/json/v2 for field f (or "-"
// if ignored), and reports whether f is an embedded struct whose fields are
// inlined into the parent object.
func jsonName(f reflect.StructField) (string, bool) {
	tag := f.Tag.Get("json")
	name, opts, _ := strings.Cut(tag, ",")
	if tag == "-" {
		return "-", false
	}
	if (f.Anonymous && name == "") || slices.Contains(strings.Split(opts, ","), "embed") {
		t := f.Type
		if t.Kind() == reflect.Pointer {
			t = t.Elem()
		}
		if t.Kind() == reflect.Struct {
			return "", true
		}
	}
	if !f.IsExported() {
		return "-", false
	}
	if name == "" {
		name = f.Name
	}
	return name, false
}
