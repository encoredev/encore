package errs

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"testing"
)

// dbErr is a database error as the Infra SDK's *postgres.Error, pgx's and
// lib/pq's are: it has a SQLState method.
type dbErr string

func (e dbErr) Error() string    { return "ERROR: it failed (SQLSTATE " + string(e) + ")" }
func (e dbErr) SQLState() string { return string(e) }

func TestCodeOfErrorsThatAreNotErrors(t *testing.T) {
	tests := []struct {
		name string
		err  error
		want ErrCode
	}{
		{"unique violation", dbErr("23505"), AlreadyExists},
		{"foreign key violation", dbErr("23503"), FailedPrecondition},
		{"not null violation", dbErr("23502"), FailedPrecondition},
		{"invalid text representation", dbErr("22P02"), InvalidArgument},
		{"serialization failure", dbErr("40001"), Aborted},
		{"deadlock", dbErr("40P01"), Aborted},
		{"failed transaction", dbErr("25P02"), Aborted},
		{"lock not available", dbErr("55P03"), Aborted},
		{"query canceled", dbErr("57014"), Canceled},
		{"admin shutdown", dbErr("57P01"), Unavailable},
		{"too many connections", dbErr("53300"), Unavailable},
		{"cannot connect", dbErr("08001"), Unavailable},
		{"undefined table", dbErr("42P01"), Internal},
		{"syntax error", dbErr("42601"), Internal},
		{"no sqlstate", dbErr(""), Internal},
		{"wrapped", fmt.Errorf("adding user: %w", dbErr("23505")), AlreadyExists},

		{"no rows", sql.ErrNoRows, NotFound},
		{"wrapped no rows", fmt.Errorf("user 42: %w", sql.ErrNoRows), NotFound},
		{"deadline", context.DeadlineExceeded, DeadlineExceeded},
		{"canceled", context.Canceled, Canceled},
		{"anything else", errors.New("boom"), Unknown},
		// An *Error's own code wins over what it wraps.
		{"an Error", WrapCode(sql.ErrNoRows, PermissionDenied, "not yours"), PermissionDenied},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := Code(tt.err); got != tt.want {
				t.Errorf("Code(%v) = %v, want %v", tt.err, got, tt.want)
			}
			if got := Code(Convert(tt.err)); got != tt.want {
				t.Errorf("Code(Convert(%v)) = %v, want %v", tt.err, got, tt.want)
			}
		})
	}
	// Wrapped, it keeps its code.
	if got := Code(Wrap(dbErr("23505"), "adding the user")); got != AlreadyExists {
		t.Errorf("Code(Wrap(unique violation)) = %v", got)
	}
	// Converted, the error is still what it wraps.
	if err := Convert(sql.ErrNoRows); !errors.Is(err, sql.ErrNoRows) {
		t.Errorf("Convert(sql.ErrNoRows) = %v, does not wrap it", err)
	}
}
