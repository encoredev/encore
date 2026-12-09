package secretplaceholder

import (
	"encoding/json/jsontext"
	"encoding/json/v2"
	"testing"
)

func TestSealedPlaceholdersOpen(t *testing.T) {
	raw, err := Seal([]byte(`{"n": 12345678901234567890, "a": [{"k": {"$encore_secret": "Key"}}]}`))
	if err != nil {
		t.Fatal(err)
	}
	var v struct {
		N jsontext.Value `json:"n"`
		A []struct {
			K jsontext.Value `json:"k"`
		} `json:"a"`
	}
	if err := json.Unmarshal(raw, &v); err != nil {
		t.Fatal(err)
	}
	// Numbers are kept as written.
	if string(v.N) != "12345678901234567890" {
		t.Errorf("n = %s", v.N)
	}
	name, err := Open(v.A[0].K)
	if err != nil || name != "Key" {
		t.Errorf("Open = %q, %v", name, err)
	}
}

func TestUnsealedPlaceholdersDoNotOpen(t *testing.T) {
	for _, data := range []string{
		`{"$encore_secret": "Key"}`,
		`{"$encore_secret": "Key", "$encore_seal": "guess"}`,
		`"Key"`,
	} {
		if _, err := Open([]byte(data)); err == nil {
			t.Errorf("Open(%s) succeeded", data)
		}
	}
}

func TestValuesWithoutPlaceholdersAreUnchanged(t *testing.T) {
	in := []byte(`{"b": 1, "a": "$encore_secret"}`)
	out, err := Seal(in)
	if err != nil || string(out) != string(in) {
		t.Errorf("Seal = %s, %v", out, err)
	}
}
