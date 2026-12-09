package clients

import (
	"errors"
	"fmt"
	"testing"
)

func TestCode(t *testing.T) {
	for _, tt := range []struct {
		err  error
		want ErrCode
	}{
		{nil, OK},
		{NewCallError(NotFound, "x"), NotFound},
		{fmt.Errorf("getting it: %w", NewCallError(Aborted, "x")), Aborted},
		{errors.New("boom"), Unknown},
	} {
		if got := Code(tt.err); got != tt.want {
			t.Errorf("Code(%v) = %v, want %v", tt.err, got, tt.want)
		}
	}
	if got := NewCallError(DeadlineExceeded, "x").Error(); got != "deadline_exceeded: x" {
		t.Errorf("Error() = %q", got)
	}
}

func TestUnlessNotFound(t *testing.T) {
	product := new(string)
	if got, err := UnlessNotFound(product, nil); got != product || err != nil {
		t.Errorf("an answer = %v, %v", got, err)
	}
	notFound := fmt.Errorf("getting it: %w", NewCallError(NotFound, "no such product"))
	if got, err := UnlessNotFound(product, notFound); got != nil || err != nil {
		t.Errorf("not found = %v, %v", got, err)
	}
	for _, failed := range []error{NewCallError(Unavailable, "down"), errors.New("boom")} {
		if got, err := UnlessNotFound(product, failed); err != failed || got != product {
			t.Errorf("%v = %v, %v", failed, got, err)
		}
	}
}
