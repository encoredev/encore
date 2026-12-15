package config

import (
	"encoding/json/v2"
	"errors"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/internal/testscope"
	"sdk.encore.dev/v2/secrets"
)

// obj is a message of the runtime config, written as JSON.
type obj = testruntime.Object

type Checkout struct {
	MaxItems   int                     `json:"max_items"`
	Currencies []string                `json:"currencies,omitempty"`
	Timeout    Duration                `json:"timeout"`
	StripeKey  *secrets.Secret[string] `json:"stripe_key"`
}

type Flags struct {
	NewCheckout bool `json:"new_checkout"`
}

type Payments struct {
	StripeKey secrets.Secret[string] `json:"stripe_key"`
}

type Live struct {
	Level int `json:"level"`
}

var (
	checkout   = New[Checkout]("checkout")
	ownFlags   = New[Flags]("flags")
	sharedFlag = New[Flags]("shared_flags", Options{Scope: Shared})
	global     = New[Flags]("global", Options{Scope: Global})
	absent     = New[Flags]("absent")
	payments   = New[Payments]("payments", Options{Scope: Shared})
	live       = New[Live]("live")
)

// liveFile is the file the runtime watches for new values.
var liveFile = filepath.Join(os.TempDir(), "encore-go-config-test-live.json")

const checkoutSchema = `{
	"type": "object",
	"properties": {
		"max_items": {"type": "integer", "minimum": 1},
		"currencies": {"type": "array", "items": {"type": "string"}},
		"timeout": {"type": "string", "x-encore-format": "duration"},
		"stripe_key": {"x-encore-secret": "StripeKey"}
	},
	"required": ["max_items", "timeout"],
	"additionalProperties": false
}`

// A shared config's secret field reads the app's secret of that name.
const paymentsSchema = `{
	"type": "object",
	"properties": {
		"stripe_key": {"x-encore-secret": "SharedStripeKey"}
	},
	"additionalProperties": false
}`

const flagsSchema = `{
	"type": "object",
	"properties": {"new_checkout": {"type": "boolean"}},
	"additionalProperties": false
}`

const liveSchema = `{
	"type": "object",
	"properties": {"level": {"type": "integer"}},
	"required": ["level"],
	"additionalProperties": false
}`

// TestMain runs the tests in a runtime hosting the service "svc", with a
// config of each scope and a live file for new values.
func TestMain(m *testing.M) {
	svc := "svc"
	// A value, with the services it is given to.
	config := func(name string, services []string, schema, value string) obj {
		return obj{
			"rid":         "config:" + name,
			"encore_name": name,
			"services":    services,
			"json_schema": schema,
			"value":       []byte(value),
		}
	}
	own, every := []string{svc}, []string{"*"}
	_ = os.Remove(liveFile)
	testruntime.Set(obj{
		"environment": obj{
			"app_id": "test-app", "app_slug": "test-app", "env_id": "test-env", "env_name": "test",
			"env_type": "development", "cloud": "local",
		},
		"infra": obj{"resources": obj{
			// The service's own secret, and a shared one it reads.
			"app_secrets": []obj{{
				"rid":         "svc-StripeKey-rid",
				"encore_name": "StripeKey",
				"services":    []string{svc},
				"data":        obj{"source": obj{"embedded": []byte("sk_test_123")}},
			}, {
				"rid":         "SharedStripeKey-rid",
				"encore_name": "SharedStripeKey",
				"services":    []string{svc},
				"data":        obj{"source": obj{"embedded": []byte("sk_shared_456")}},
			}},
			"app_configs": []obj{
				config("checkout", own, checkoutSchema,
					`{"max_items": 50, "currencies": ["USD", "EUR"], "timeout": "1m30s"}`),
				config("flags", own, flagsSchema, `{"new_checkout": false}`),
				// Another service's own config of the name.
				config("flags", []string{"other"}, flagsSchema, `{"new_checkout": true}`),
				config("shared_flags", own, flagsSchema, `{"new_checkout": true}`),
				config("global", every, flagsSchema, `{"new_checkout": true}`),
				config("payments", own, paymentsSchema, `{}`),
				config("live", own, liveSchema, `{"level": 1}`),
			},
			"config_source": obj{"source": obj{"file": liveFile}},
		}},
		"deployment": obj{"deploy_id": "test-deploy", "hosted_services": []obj{{"name": "svc"}}},
	})
	code := m.Run()
	_ = os.Remove(liveFile)
	os.Exit(code)
}

func TestAConfigReadsAsItsType(t *testing.T) {
	c := checkout.Get()
	if c.MaxItems != 50 || len(c.Currencies) != 2 || c.Timeout.Duration != 90*time.Second {
		t.Errorf("Get = %+v", c)
	}
	// A service's own config reads the service's own secret.
	if key := c.StripeKey.Value(); key != "sk_test_123" {
		t.Errorf("StripeKey.Value = %q", key)
	}
	// A shared config reads the app's secret of the same name.
	p := payments.Get()
	if shared := p.StripeKey.Value(); shared != "sk_shared_456" {
		t.Errorf("payments StripeKey.Value = %q", shared)
	}
	if checkout.Name() != "checkout" {
		t.Errorf("Name = %q", checkout.Name())
	}
}

// A config is read by name alone: a config name has one scope across the app.
// Of two services' own configs of one name, a service reads its own.
func TestAServiceReadsTheConfigsGivenToIt(t *testing.T) {
	if ownFlags.Get().NewCheckout {
		t.Error("the service's own flags read another service's")
	}
	if !sharedFlag.Get().NewCheckout || !global.Get().NewCheckout {
		t.Error("the shared or global flags were not read")
	}
}

func TestAValueIsDecodedOncePerRevision(t *testing.T) {
	a, b := checkout.Get(), checkout.Get()
	if &a.Currencies[0] != &b.Currencies[0] {
		t.Error("two reads of one revision decoded it twice")
	}
}

func TestOverrideTakesPrecedenceOverCachedConfig(t *testing.T) {
	before := ownFlags.Get()
	func() {
		defer testscope.SetConfig(ownFlags.Name(), Flags{NewCheckout: !before.NewCheckout})()
		if ownFlags.Get() == before {
			t.Fatal("cached value hid the override")
		}
	}()
	if ownFlags.Get() != before {
		t.Fatal("override replaced the cached value")
	}
}

func BenchmarkConfigGet(b *testing.B) {
	ownFlags.Get()
	b.ReportAllocs()
	for b.Loop() {
		ownFlags.Get()
	}
}

func TestAConfigWithoutAValueTakesItsZeroValue(t *testing.T) {
	if absent.Get().NewCheckout {
		t.Error("an absent config read as set")
	}
	defer func() {
		r := recover()
		if r == nil || !strings.Contains(r.(string), `config "nothing" has no value`) {
			t.Errorf("recovered %v", r)
		}
	}()
	// Nothing reads `{}` as a number.
	New[int]("nothing").Get()
}

// writeLive gives the live config a value, at a revision.
func writeLive(t *testing.T, revision string, level any) {
	t.Helper()
	body, _ := json.Marshal(map[string]any{
		"revision": revision,
		"configs": []any{map[string]any{
			"name": "live", "service": "svc", "value": map[string]any{"level": level},
		}},
	})
	tmp := liveFile + ".tmp"
	if err := os.WriteFile(tmp, body, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(tmp, liveFile); err != nil {
		t.Fatal(err)
	}
}

func TestValuesChangeWhileTheProcessRuns(t *testing.T) {
	changes := make(chan Live, 4)
	live.OnChange(func(v Live) { changes <- v })
	write := func(revision string, level any) { writeLive(t, revision, level) }

	// Fresh revisions and a new level, so that the test can run again in
	// one process (`-count`).
	revision := time.Now().UnixNano()
	// Warm another handle without a listener. Its readers must see the
	// change too, even if they all try to refresh the snapshot at once.
	other := New[Live]("live")
	want := other.Get().Level + 1
	live.Get()
	write(strconv.FormatInt(revision, 10), want)
	select {
	case v := <-changes:
		if v.Level != want {
			t.Errorf("OnChange got %+v, want level %d", v, want)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("no change was seen")
	}
	if live.Get().Level != want {
		t.Errorf("Get = %+v after the change", live.Get())
	}

	var readers sync.WaitGroup
	for range 16 {
		readers.Go(func() {
			if v := other.Get(); v.Level != want {
				t.Errorf("concurrent Get = %+v, want level %d", v, want)
			}
		})
	}
	readers.Wait()

	// An invalid value is ignored, and the last good one kept.
	write(strconv.FormatInt(revision+1, 10), "high")
	time.Sleep(2 * time.Second)
	if live.Get().Level != want {
		t.Errorf("Get = %+v after an invalid value", live.Get())
	}
	select {
	case v := <-changes:
		t.Errorf("OnChange called for an invalid value: %+v", v)
	default:
	}
}

// A listener that waited for one revision, and read a newer one, waits past
// the one it read: it gives a value once.
func TestAListenerGivesAValueOnce(t *testing.T) {
	// Fresh revisions and levels, as above.
	revision := time.Now().UnixNano()
	level := live.Get().Level
	set := func(n int64) uint64 {
		level++
		writeLive(t, strconv.FormatInt(revision+n, 10), level)
		deadline := time.Now().Add(10 * time.Second)
		for live.Get().Level != level {
			if time.Now().After(deadline) {
				t.Fatal("no change was seen")
			}
			time.Sleep(50 * time.Millisecond)
		}
		_, read := live.get()
		return read
	}
	first := set(0)
	set(1)

	// The wait returns the first revision, though the value is the second by
	// the time it is read.
	var got []int
	waits := 0
	wait := func(after uint64) (uint64, error) {
		waits++
		switch waits {
		case 1:
			return first, nil
		case 2:
			return sdkcore.ConfigWait("live", after, 200*time.Millisecond)
		default:
			return 0, errors.New("done")
		}
	}
	live.listen(first-1, wait, func(v Live) { got = append(got, v.Level) })
	if len(got) != 1 || got[0] != level {
		t.Errorf("f got levels %v, want just %d", got, level)
	}
}

func TestDurationsAreWhatTheSchemaAccepts(t *testing.T) {
	for _, s := range []string{"30s", "250ms", "1h30m", "1.5h", "0s", "2µs", "3us", "10ns"} {
		if _, err := ParseDuration(s); err != nil {
			t.Errorf("ParseDuration(%q): %v", s, err)
		}
	}
	for _, s := range []string{"", "1", "-1s", "+1s", "1d", " 1s", "1s ", "1h-30m", ".5s", "1.s"} {
		if _, err := ParseDuration(s); err == nil {
			t.Errorf("ParseDuration(%q) succeeded", s)
		}
	}
	var d Duration
	if err := json.Unmarshal([]byte(`"1m30s"`), &d); err != nil || d.Duration != 90*time.Second {
		t.Errorf("Unmarshal = %v, %v", d, err)
	}
	if err := json.Unmarshal([]byte(`90`), &d); err == nil {
		t.Error("a number read as a duration")
	}
	out, _ := json.Marshal(Duration{90 * time.Second})
	if string(out) != `"1m30s"` {
		t.Errorf("Marshal = %s", out)
	}
}
