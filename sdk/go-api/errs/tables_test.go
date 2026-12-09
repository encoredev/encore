package errs

import (
	"encoding/json/v2"
	"os"
	"testing"
)

// tablesPath is the error tables as the SDK core has them, written by its
// tests: the HTTP status of every code, and the code of SQLSTATEs.
const tablesPath = "../../../crates/encore_sdk_core/src/api/testdata/error_tables.json"

type errorTables struct {
	HTTPStatus map[string]int    `json:"http_status"`
	SQLState   map[string]string `json:"sqlstate"`
}

func readTables(t *testing.T) errorTables {
	t.Helper()
	data, err := os.ReadFile(tablesPath)
	if err != nil {
		t.Fatal(err)
	}
	var tables errorTables
	if err := json.Unmarshal(data, &tables); err != nil {
		t.Fatal(err)
	}
	if len(tables.HTTPStatus) == 0 || len(tables.SQLState) == 0 {
		t.Fatalf("%s has empty tables", tablesPath)
	}
	return tables
}

// The codes and their statuses are the core's: every code but OK, which is
// Go's own, with the status the core gives it.
func TestHTTPStatusIsTheCores(t *testing.T) {
	tables := readTables(t)
	names := make(map[string]bool)
	for c := range codeNames {
		code := ErrCode(c)
		if code == OK {
			continue
		}
		names[code.String()] = true
		want, ok := tables.HTTPStatus[code.String()]
		if !ok {
			t.Errorf("%s is not a code of the core's", code)
			continue
		}
		if got := code.HTTPStatus(); got != want {
			t.Errorf("%s.HTTPStatus() = %d, the core's is %d", code, got, want)
		}
		if got := HTTPStatus(&Error{Code: code}); got != want {
			t.Errorf("HTTPStatus(%s error) = %d, the core's is %d", code, got, want)
		}
	}
	for name := range tables.HTTPStatus {
		if !names[name] {
			t.Errorf("the core's code %q is missing", name)
		}
	}
	if got := ErrCode(len(codeStatus)).HTTPStatus(); got != 500 {
		t.Errorf("an unknown code's HTTPStatus() = %d, want 500", got)
	}
}

func TestSQLStateCodeIsTheCores(t *testing.T) {
	for sqlState, want := range readTables(t).SQLState {
		if got := sqlStateCode(sqlState).String(); got != want {
			t.Errorf("sqlStateCode(%q) = %s, the core's is %s", sqlState, got, want)
		}
	}
}
