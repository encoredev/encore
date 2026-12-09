// Package testruntime hands the SDK core a runtime config in tests.
//
// A test writes the config as JSON, which the core reads besides the encoded
// protobuf (see crates/encore_runtimecfg/src/encoding.rs):
//
//   - a message of encore.runtime.v1 is an object with its fields'
//     snake_case names;
//   - a oneof is an object under the oneof's own name, holding the one
//     variant set: "source": {"embedded": ...};
//   - an enum is its value's name in snake_case, without the enum's prefix
//     ("development" for TYPE_DEVELOPMENT);
//   - bytes are base64, which is how encoding/json writes a []byte;
//   - a Duration is written as "1.5s" and a Timestamp in RFC 3339.
//
// A field the core doesn't know is an error.
package testruntime

import (
	"encoding/json/v2"
	"os"
)

// Object is a message of the runtime config, or the runtime config itself.
type Object = map[string]any

// Set puts cfg in ENCORE_RUNTIME_CONFIG, where the core reads it as it boots.
// The core boots on first use, so call it from TestMain. It returns the value
// set, for a test that must also hand it to encoreenv.
func Set(cfg Object) string {
	encoded := Encode(cfg)
	os.Setenv("ENCORE_RUNTIME_CONFIG", encoded)
	return encoded
}

// Encode is cfg as ENCORE_RUNTIME_CONFIG holds it, for a test that hands it to
// a process of its own.
func Encode(cfg Object) string {
	data, err := json.Marshal(cfg)
	if err != nil {
		panic(err)
	}
	return string(data)
}
