package errs

import (
	"encoding/json/v2"
	"math"
	"testing"
)

// The codes the SDK defines keep their names and statuses.
func TestKnownCodes(t *testing.T) {
	want := []struct {
		code   ErrCode
		name   string
		status int
	}{
		{OK, "ok", 200},
		{Canceled, "canceled", 499},
		{Unknown, "unknown", 500},
		{InvalidArgument, "invalid_argument", 400},
		{DeadlineExceeded, "deadline_exceeded", 504},
		{NotFound, "not_found", 404},
		{AlreadyExists, "already_exists", 409},
		{PermissionDenied, "permission_denied", 403},
		{ResourceExhausted, "resource_exhausted", 429},
		{FailedPrecondition, "failed_precondition", 400},
		{Aborted, "aborted", 409},
		{OutOfRange, "out_of_range", 400},
		{Unimplemented, "unimplemented", 501},
		{Internal, "internal", 500},
		{Unavailable, "unavailable", 503},
		{DataLoss, "data_loss", 500},
		{Unauthenticated, "unauthenticated", 401},
	}
	if len(want) != len(codeNames) {
		t.Fatalf("the test covers %d codes, codeNames has %d", len(want), len(codeNames))
	}
	if len(want) != len(codeStatus) {
		t.Fatalf("the test covers %d codes, codeStatus has %d", len(want), len(codeStatus))
	}
	for i, w := range want {
		if int(w.code) != i {
			t.Errorf("%s is %d, want %d", w.name, w.code, i)
		}
		if got := w.code.String(); got != w.name {
			t.Errorf("ErrCode(%d).String() = %q, want %q", w.code, got, w.name)
		}
		if got := w.code.HTTPStatus(); got != w.status {
			t.Errorf("ErrCode(%d).HTTPStatus() = %d, want %d", w.code, got, w.status)
		}
	}
}

// A code outside the defined range, such as one decoded from a wire value or
// converted from an int, is unknown, not a panic.
func TestOutOfRangeCode(t *testing.T) {
	for _, code := range []ErrCode{
		-1, ErrCode(len(codeNames)), 99, -100, math.MinInt, math.MaxInt,
	} {
		if got := code.String(); got != "unknown" {
			t.Errorf("ErrCode(%d).String() = %q, want %q", code, got, "unknown")
		}
		if got := code.HTTPStatus(); got != 500 {
			t.Errorf("ErrCode(%d).HTTPStatus() = %d, want 500", code, got)
		}
		if got, err := code.MarshalJSON(); err != nil || string(got) != `"unknown"` {
			t.Errorf("ErrCode(%d).MarshalJSON() = %s, %v, want %q", code, got, err, `"unknown"`)
		}
		if got := HTTPStatus(&Error{Code: code}); got != 500 {
			t.Errorf("HTTPStatus(&Error{Code: %d}) = %d, want 500", code, got)
		}
		e := &Error{Code: code, Message: "boom"}
		if got, want := e.Error(), "unknown: boom"; got != want {
			t.Errorf("(&Error{Code: %d}).Error() = %q, want %q", code, got, want)
		}
		got, err := json.Marshal(e)
		if err != nil {
			t.Errorf("json.Marshal(&Error{Code: %d}): %v", code, err)
			continue
		}
		var out struct{ Code string }
		if err := json.Unmarshal(got, &out, json.MatchCaseInsensitiveNames(true)); err != nil || out.Code != "unknown" {
			t.Errorf("json.Marshal(&Error{Code: %d}) = %s, want code %q", code, got, "unknown")
		}
	}
}
