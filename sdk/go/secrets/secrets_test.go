package secrets

import (
	"encoding/json/v2"
	"os"
	"os/exec"
	"strings"
	"testing"

	"sdk.encore.dev/v2/internal/secretplaceholder"
	"sdk.encore.dev/v2/internal/testruntime"
)

// obj is a message of the runtime config, written as JSON.
type obj = testruntime.Object

// cloudEnv names the cloud the tests' runtime is in, "local" unless set: a
// test that needs another reruns itself with it.
const cloudEnv = "SECRETS_TEST_CLOUD"

// TestMain runs the tests in a runtime hosting the service "svc", which holds
// the secret "Key" of its own, as service "other" does; the app holds a shared
// "SharedKey" and "Creds", and a global "GlobalKey".
func TestMain(m *testing.M) {
	cloud := os.Getenv(cloudEnv)
	if cloud == "" {
		cloud = "local"
	}
	secret := func(name, value string, services ...string) obj {
		return obj{
			"rid":         name + "-rid",
			"encore_name": name,
			"data":        obj{"source": obj{"embedded": []byte(value)}},
			"services":    services,
		}
	}
	testruntime.Set(obj{
		"environment": obj{
			"app_id": "test-app", "app_slug": "test-app", "env_id": "test-env", "env_name": "test",
			"env_type": "development", "cloud": cloud,
		},
		"infra": obj{"resources": obj{
			"app_secrets": []obj{
				secret("Key", "own", "svc"),
				secret("Key", "other's", "other"),
				secret("SharedKey", "shared", "other", "svc"),
				secret("GlobalKey", "global", "*"),
				secret("Creds", "ada:hunter2", "svc"),
			},
		}},
		"deployment": obj{"deploy_id": "test-deploy", "hosted_services": []obj{{"name": "svc"}}},
	})
	os.Exit(m.Run())
}

func TestEachScopeReadsTheValueGivenToTheService(t *testing.T) {
	for _, tc := range []struct {
		secret *Secret[string]
		want   string
	}{
		{New[string]("Key"), "own"},
		{New[string]("SharedKey", Config{Scope: Shared}), "shared"},
		{New[string]("GlobalKey", Config{Scope: Global}), "global"},
	} {
		if got := tc.secret.Value(); got != tc.want {
			t.Errorf("Value = %q, want %q", got, tc.want)
		}
	}
}

// A Config's description is for the parser, and changes nothing at runtime.
func TestADescriptionChangesNothingAtRuntime(t *testing.T) {
	for _, tc := range []struct {
		secret *Secret[string]
		want   string
	}{
		{New[string]("Key", Config{Description: "Issued by Acme Pay."}), "own"},
		{New[string]("SharedKey", Config{Scope: Shared, Description: "Issued by Acme Pay."}), "shared"},
	} {
		if got := tc.secret.Value(); got != tc.want {
			t.Errorf("Value of %s = %q, want %q", tc.secret.Name(), got, tc.want)
		}
	}
}

// Locally a secret lacks a value until it is set, so a read does not fail.
func TestAnUnsetSecretReadsAsEmptyLocally(t *testing.T) {
	if got := New[string]("Missing").Value(); got != "" {
		t.Errorf("Value of an unset secret = %q, want \"\"", got)
	}
}

// Anywhere else a deploy gives each service every secret it uses, so one
// with no value fails where it is read.
func TestAnUnsetSecretPanicsOutsideLocalDevelopment(t *testing.T) {
	if os.Getenv(cloudEnv) == "" {
		cmd := exec.Command(os.Args[0], "-test.run=^"+t.Name()+"$")
		cmd.Env = append(os.Environ(), cloudEnv+"=aws")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("in a runtime on aws: %v\n%s", err, out)
		}
		return
	}
	defer func() {
		if got, want := recover(), `secret "Missing" is not set`; got != want {
			t.Errorf("Value of an unset secret panicked with %v, want %q", got, want)
		}
	}()
	New[string]("Missing").Value()
}

func TestStringIsRedacted(t *testing.T) {
	if got := New[string]("Key").String(); strings.Contains(got, "own") {
		t.Errorf("String = %q", got)
	}
}

func TestAConfigFieldReadsTheSecretItsPlaceholderNames(t *testing.T) {
	type stripe struct {
		Own    Secret[string]  `json:"own"`
		Shared *Secret[string] `json:"shared"`
	}
	// As the config package decodes the runtime's value.
	raw, err := secretplaceholder.Seal([]byte(`{
		"own": {"$encore_secret": "Key"},
		"shared": {"$encore_secret": "SharedKey"}
	}`))
	if err != nil {
		t.Fatal(err)
	}
	var got stripe
	if err := json.Unmarshal(raw, &got); err != nil {
		t.Fatal(err)
	}
	if v := got.Own.Value(); v != "own" {
		t.Errorf("Own.Value = %q, want \"own\"", v)
	}
	if v := got.Shared.Value(); v != "shared" {
		t.Errorf("Shared.Value = %q, want \"shared\"", v)
	}
}

func TestAConfigCantSetASecretField(t *testing.T) {
	var s Secret[string]
	err := json.Unmarshal([]byte(`"sk_live_123"`), &s)
	if err == nil {
		t.Fatal("a secret field took a value")
	}
	if strings.Contains(err.Error(), "sk_live") {
		t.Errorf("the error quotes the value: %v", err)
	}
	// Nor is a placeholder of another shape one.
	raw, err := secretplaceholder.Seal([]byte(`{"$encore_secret": {"name": "Key"}}`))
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(raw, &s); err == nil {
		t.Error("a placeholder that names no secret was taken")
	}
}

// JSON from anywhere but a config's value, such as a request, cannot make a
// Secret name a secret, even one written as the runtime's placeholder.
func TestOnlyAConfigsPlaceholderNamesASecret(t *testing.T) {
	for _, input := range []string{
		`{"$encore_secret": "Key"}`,
		`{"$encore_secret": "Key", "$encore_seal": ""}`,
		`{"$encore_secret": "Key", "$encore_seal": "0123456789abcdef0123456789abcdef"}`,
	} {
		var s Secret[string]
		if err := json.Unmarshal([]byte(input), &s); err == nil {
			t.Errorf("%s named the secret %q", input, s.Name())
		}
		if s.Name() != "" {
			t.Errorf("%s set the name %q", input, s.Name())
		}
	}
	// Nor rebind a declared one.
	key := New[string]("Key", Config{Scope: Shared})
	if err := json.Unmarshal([]byte(`{"$encore_secret": "Creds"}`), key); err == nil || key.Name() != "Key" {
		t.Errorf("a declared secret was rebound to %q", key.Name())
	}
}

func TestOptionalSecretReadsValueOrAbsent(t *testing.T) {
	opt := NewOptional[string]("Key")
	if v, ok := opt.Value(); !ok || v != "own" {
		t.Errorf("Value = (%q, %v), want (\"own\", true)", v, ok)
	}
	missing := NewOptional[string]("Missing")
	if v, ok := missing.Value(); ok || v != "" {
		t.Errorf("Value of unset optional secret = (%q, %v), want (\"\", false)", v, ok)
	}
	if got := opt.String(); strings.Contains(got, "own") {
		t.Errorf("String = %q", got)
	}
}

func TestAnUnsetOptionalSecretReturnsFalseOutsideLocalDevelopment(t *testing.T) {
	if os.Getenv(cloudEnv) == "" {
		cmd := exec.Command(os.Args[0], "-test.run=^"+t.Name()+"$")
		cmd.Env = append(os.Environ(), cloudEnv+"=aws")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("in a runtime on aws: %v\n%s", err, out)
		}
		return
	}
	v, ok := NewOptional[string]("Missing").Value()
	if ok || v != "" {
		t.Errorf("Value of unset optional secret on aws = (%q, %v), want (\"\", false)", v, ok)
	}
}

func TestOptionalSecretConfigFieldReadsPlaceholder(t *testing.T) {
	type cfg struct {
		Key     OptionalSecret[string]  `json:"key"`
		Missing *OptionalSecret[string] `json:"missing"`
	}
	raw, err := secretplaceholder.Seal([]byte(`{
		"key": {"$encore_secret": "Key"},
		"missing": {"$encore_secret": "Missing"}
	}`))
	if err != nil {
		t.Fatal(err)
	}
	var got cfg
	if err := json.Unmarshal(raw, &got); err != nil {
		t.Fatal(err)
	}
	if v, ok := got.Key.Value(); !ok || v != "own" {
		t.Errorf("Key.Value = (%q, %v), want (\"own\", true)", v, ok)
	}
	if v, ok := got.Missing.Value(); ok || v != "" {
		t.Errorf("Missing.Value = (%q, %v), want (\"\", false)", v, ok)
	}
}

func BenchmarkSecretValue(b *testing.B) {
	key := New[string]("Key")
	if key.Value() != "own" {
		b.Fatal("missing test secret")
	}
	b.ReportAllocs()
	for b.Loop() {
		key.Value()
	}
}
