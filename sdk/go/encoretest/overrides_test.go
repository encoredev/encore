package encoretest

import (
	"encoding/json/v2"
	"testing"

	"sdk.encore.dev/v2/secrets"
)

// A config's value is checked without its secret fields, which config can't
// set.
func TestAConfigsSecretFieldsAreLeftOut(t *testing.T) {
	type Stripe struct {
		Endpoint string                  `json:"endpoint"`
		APIKey   *secrets.Secret[string] `json:"api_key"`
	}
	type Embedded struct {
		Token secrets.Secret[string]
		Kept  int
	}
	type Checkout struct {
		Embedded
		Stripe   Stripe            `json:"stripe"`
		Backups  []Stripe          `json:"backups"`
		ByRegion map[string]Stripe `json:"by_region"`
		Ignored  string            `json:"-"`
		MaxItems int               `json:"max_items"`
	}
	value := Checkout{
		Embedded: Embedded{Kept: 1},
		Stripe:   Stripe{Endpoint: "e"},
		Backups:  []Stripe{{Endpoint: "b"}},
		ByRegion: map[string]Stripe{"eu": {Endpoint: "eu"}},
		MaxItems: 2,
	}
	data, err := configJSON(value)
	if err != nil {
		t.Fatal(err)
	}
	var got map[string]any
	if err := json.Unmarshal(data, &got); err != nil {
		t.Fatal(err)
	}
	want := `{"Kept":1,"backups":[{"endpoint":"b"}],"by_region":{"eu":{"endpoint":"eu"}},"max_items":2,"stripe":{"endpoint":"e"}}`
	if gotJSON, _ := json.Marshal(got, json.Deterministic(true)); string(gotJSON) != want {
		t.Errorf("configJSON = %s, want %s", gotJSON, want)
	}

	// Without secrets it is the JSON as written.
	plain, err := configJSON(struct{ Max int }{3})
	if err != nil || string(plain) != `{"Max":3}` {
		t.Errorf("configJSON = %s, %v", plain, err)
	}
}
