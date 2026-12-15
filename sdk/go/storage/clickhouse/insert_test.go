package clickhouse

import (
	"bytes"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"
)

func TestStructRowsMatchDynamicRows(t *testing.T) {
	type row struct {
		*Extra
		ID     uint64 `ch:"id"`
		Note   string `ch:"note"` // The embedded column takes precedence.
		Name   string `json:"name,omitempty"`
		At     time.Time
		Custom valuer
		Tags   []string
		Value  any
		Skip   bool `ch:"-"`
	}
	rows := []row{
		{ID: 1, Note: "ignored", Custom: valuer{"a"}, Tags: []string{"a", "b"}},
		{Extra: &Extra{Note: "set"}, ID: 2, Name: "second", At: time.Unix(42, 0), Value: mood("happy")},
	}
	want, _, err := encodeRows([]any{rows[0], rows[1]})
	if err != nil {
		t.Fatal(err)
	}
	for _, input := range []any{rows, []*row{&rows[0], &rows[1]}, [2]row{rows[0], rows[1]}} {
		got, n, err := encodeRows(input)
		if err != nil || n != len(rows) || !bytes.Equal(got, want) {
			t.Errorf("%T: got %d rows, %x, %v, want %x", input, n, got, err, want)
		}
	}
}

func TestStructRowErrors(t *testing.T) {
	type row struct {
		Value any `ch:"value"`
	}
	bad := row{Value: make(chan int)}
	for _, tt := range []struct {
		rows any
		want string
	}{
		{[]struct{}{{}}, "rows contain no columns"},
		{[]row{{}, bad}, `row 1, column "value"`},
		{[]*row{&bad, nil}, "row 1 is nil"},
	} {
		got, n, err := encodeRows(tt.rows)
		if got != nil || n != 0 || !errors.Is(err, ErrInvalidArgument) || !strings.Contains(err.Error(), tt.want) {
			t.Errorf("%T: got %x, %d, %v, want invalid argument containing %q", tt.rows, got, n, err, tt.want)
		}
	}
}

type insertEvent struct {
	UserID  uint64
	Page    string
	Region  string
	Elapsed int64
	Bytes   uint64
	Cached  bool
}

func insertEvents(n int) []insertEvent {
	rows := make([]insertEvent, n)
	for i := range rows {
		rows[i] = insertEvent{uint64(i), "/dashboard", "eu", int64(i % 100), 4096, i%2 == 0}
	}
	return rows
}

func BenchmarkEncodeRows(b *testing.B) {
	for _, n := range []int{1, 100, 10000} {
		rows := insertEvents(n)
		b.Run(fmt.Sprintf("struct/%d", n), func(b *testing.B) {
			b.ReportAllocs()
			for b.Loop() {
				if _, _, err := encodeRows(rows); err != nil {
					b.Fatal(err)
				}
			}
		})
	}
}
