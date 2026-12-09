package gateway

import (
	"encoding/json/v2"
	"os"
	"testing"
)

// tablesPath is the error tables as the SDK core has them, written by its
// tests.
const tablesPath = "../../../crates/encore_sdk_core/src/api/testdata/error_tables.json"

// The codes and their statuses are the core's.
func TestHTTPStatusIsTheCores(t *testing.T) {
	data, err := os.ReadFile(tablesPath)
	if err != nil {
		t.Fatal(err)
	}
	var tables struct {
		HTTPStatus map[string]int `json:"http_status"`
	}
	if err := json.Unmarshal(data, &tables); err != nil {
		t.Fatal(err)
	}
	if len(tables.HTTPStatus) != len(codeStatus) {
		t.Errorf("the core has %d codes, the gateway %d", len(tables.HTTPStatus), len(codeStatus))
	}
	for name, want := range tables.HTTPStatus {
		code := ErrCode(name)
		if _, ok := codeStatus[code]; !ok {
			t.Errorf("the core's code %q is missing", name)
			continue
		}
		if got := code.HTTPStatus(); got != want {
			t.Errorf("%s.HTTPStatus() = %d, the core's is %d", code, got, want)
		}
	}
}
