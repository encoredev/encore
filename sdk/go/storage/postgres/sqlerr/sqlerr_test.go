package sqlerr

import (
	"encoding/json/v2"
	"os"
	"testing"
)

// fixturePath is the error codes as the SDK core has them, written by its
// tests: every code, and the code of SQLSTATEs.
const fixturePath = "../../../../../crates/encore_sdk_core/src/postgres/testdata/error_codes.json"

// allCodes is every Code this package defines.
var allCodes = []Code{
	Other,
	NotNullViolation,
	ForeignKeyViolation,
	UniqueViolation,
	CheckViolation,
	ExcludeViolation,
	TransactionFailed,
	DeadlockDetected,
	TooManyConnections,
	SerializationFailure,
	ReadOnlyTransaction,
	LockNotAvailable,
	QueryCanceled,
	ConnectionFailure,
}

type errorCodes struct {
	Codes    []string          `json:"codes"`
	SQLState map[string]string `json:"sqlstate"`
}

func readFixture(t *testing.T) errorCodes {
	t.Helper()
	data, err := os.ReadFile(fixturePath)
	if err != nil {
		t.Fatal(err)
	}
	var codes errorCodes
	if err := json.Unmarshal(data, &codes); err != nil {
		t.Fatal(err)
	}
	if len(codes.Codes) == 0 || len(codes.SQLState) == 0 {
		t.Fatalf("%s has empty tables", fixturePath)
	}
	return codes
}

// The codes are the core's, no more and no fewer.
func TestCodesAreTheCores(t *testing.T) {
	fixture := readFixture(t)
	core := make(map[string]bool)
	for _, c := range fixture.Codes {
		core[c] = true
	}
	ours := make(map[string]bool)
	for _, c := range allCodes {
		ours[string(c)] = true
		if !core[string(c)] {
			t.Errorf("%s is not a code of the core's", c)
		}
	}
	for c := range core {
		if !ours[c] {
			t.Errorf("the core's code %q is missing", c)
		}
	}
}

// MapCode gives every SQLSTATE the core's code for it.
func TestMapCodeIsTheCores(t *testing.T) {
	for state, want := range readFixture(t).SQLState {
		if got := MapCode(state); string(got) != want {
			t.Errorf("MapCode(%q) = %s, the core's is %s", state, got, want)
		}
	}
}
