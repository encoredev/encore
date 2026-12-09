// Package secretplaceholder marks the secret placeholders in a config's value
// as the runtime's, so that a secrets.Secret decoded from JSON names a secret
// only when config decodes it.
//
// Where a config field reads a secret, the runtime puts a placeholder in the
// config's value: {"$encore_secret": "<name>"}. The name alone says which
// secret it is: a secret's name has one scope across the app. JSON from
// anywhere else could hold one too, such as a request decoded into a type with
// a secret field, and would name a secret of its choosing. So the config
// package [Seal]s the value it has from the runtime before decoding it, which
// adds a key no other JSON knows to each placeholder, and [Open] takes only a
// placeholder that holds it.
package secretplaceholder

import (
	"bytes"
	"crypto/rand"
	"crypto/subtle"
	"encoding/hex"
	"encoding/json/jsontext"
	"encoding/json/v2"
	"errors"
)

// Key is the key of a placeholder's object.
const Key = "$encore_secret"

// sealKey is the key of a placeholder's seal, beside its name.
const sealKey = "$encore_seal"

// seal is the process's own: random, and never written out.
var seal = func() string {
	b := make([]byte, 16)
	_, _ = rand.Read(b) // never fails
	return hex.EncodeToString(b)
}()

// Seal returns raw, a config's value from the runtime, with each secret
// placeholder in it sealed, for Open to take.
func Seal(raw []byte) ([]byte, error) {
	if !bytes.Contains(raw, []byte(Key)) {
		return raw, nil
	}
	var v jsontext.Value
	if err := json.Unmarshal(raw, &v); err != nil {
		return nil, err
	}
	if sealed, found := sealAll(v); found {
		return sealed, nil
	}
	return raw, nil
}

// sealAll is v, valid JSON, with its placeholders sealed, and whether it
// found one. What it leaves as it is keeps its text: a number may not fit a
// float64.
func sealAll(v jsontext.Value) (jsontext.Value, bool) {
	found := false
	switch v.Kind() {
	case '{':
		var m map[string]jsontext.Value
		_ = json.Unmarshal(v, &m)
		if len(m) == 1 && m[Key].Kind() == '"' {
			m[sealKey] = jsontext.Value(`"` + seal + `"`)
			v, _ = json.Marshal(m)
			return v, true
		}
		for k, e := range m {
			if sealed, ok := sealAll(e); ok {
				m[k], found = sealed, true
			}
		}
		if found {
			v, _ = json.Marshal(m)
		}
	case '[':
		var items []jsontext.Value
		_ = json.Unmarshal(v, &items)
		for i, e := range items {
			if sealed, ok := sealAll(e); ok {
				items[i], found = sealed, true
			}
		}
		if found {
			v, _ = json.Marshal(items)
		}
	}
	return v, found
}

// errUnsealed is the error of JSON that is not a placeholder Seal sealed.
var errUnsealed = errors.New("not a secret placeholder of the runtime")

// Open returns the name of the secret the placeholder data names, which must
// be one Seal sealed.
func Open(data []byte) (name string, err error) {
	var p struct {
		Name string `json:"$encore_secret"`
		Seal string `json:"$encore_seal"`
	}
	if err := json.Unmarshal(data, &p); err != nil || p.Name == "" {
		return "", errUnsealed
	}
	if subtle.ConstantTimeCompare([]byte(p.Seal), []byte(seal)) != 1 {
		return "", errUnsealed
	}
	return p.Name, nil
}
