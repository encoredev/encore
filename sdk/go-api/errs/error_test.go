package errs

import (
	"encoding/json/jsontext"
	"errors"
	"fmt"
	"net/http/httptest"
	"strings"
	"testing"
)

const secret = "postgres://guard:hunter2@10.0.0.5:5432"

type orderDetails struct{ Order string }

func (orderDetails) ErrDetails() {}

func noSuchOrder() error {
	return B().Code(NotFound).Msg("no such order").Details(orderDetails{"o1"}).Meta("order", "o1").Err()
}

func TestHTTPErrorSendsOnlyTheMessagesOfErrors(t *testing.T) {
	inner := noSuchOrder()
	tests := []struct {
		name   string
		err    error
		status int
		body   string
	}{
		{
			name:   "an Error wrapped by fmt.Errorf",
			err:    fmt.Errorf("dial %s: %w", secret, inner),
			status: 404,
			body:   `{"code":"not_found","message":"no such order","details":{"Order":"o1"}}`,
		},
		{
			name:   "an Error wrapped twice",
			err:    fmt.Errorf("loading the order: %w", fmt.Errorf("dial %s: %w", secret, inner)),
			status: 404,
			body:   `{"code":"not_found","message":"no such order","details":{"Order":"o1"}}`,
		},
		{
			name:   "an Error wrapping text wrapped around an Error",
			err:    Wrap(fmt.Errorf("dial %s: %w", secret, inner), "could not load the order"),
			status: 404,
			body:   `{"code":"not_found","message":"could not load the order: no such order","details":{"Order":"o1"}}`,
		},
		{
			name:   "an Error wrapping a plain error",
			err:    WrapCode(fmt.Errorf("dial %s: connection refused", secret), Unavailable, "the database is down"),
			status: 503,
			body:   `{"code":"unavailable","message":"the database is down","details":null}`,
		},
		{
			name:   "a plain error",
			err:    fmt.Errorf("dial %s: connection refused", secret),
			status: 500,
			body:   `{"code":"internal","message":"","details":null}`,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			w := httptest.NewRecorder()
			HTTPError(w, tt.err)
			if w.Code != tt.status {
				t.Errorf("status = %d, want %d", w.Code, tt.status)
			}
			body := jsontext.Value(w.Body.Bytes())
			if err := body.Compact(); err != nil {
				t.Fatal(err)
			}
			if got := string(body); got != tt.body {
				t.Errorf("body = %s, want %s", got, tt.body)
			}
		})
	}
}

func TestConvertKeepsTheWrappingTextInternal(t *testing.T) {
	inner := noSuchOrder()
	err := Convert(fmt.Errorf("dial %s: %w", secret, inner))
	if !strings.Contains(err.Error(), secret) {
		t.Errorf("Error() = %q, lost the wrapping text", err.Error())
	}
	if !errors.Is(err, inner) {
		t.Error("errors.Is does not find the wrapped Error")
	}
	if got := Meta(err)["order"]; got != "o1" {
		t.Errorf("Meta = %v", Meta(err))
	}
	if got, ok := Details(err).(orderDetails); !ok || got.Order != "o1" {
		t.Errorf("Details = %v", Details(err))
	}
	if got := PublicMessage(err); got != "no such order" {
		t.Errorf("PublicMessage = %q", got)
	}
}
