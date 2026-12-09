package postgres

import (
	"context"
	"database/sql"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"testing"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/storage/postgres/sqlerr"
)

func TestErrCode(t *testing.T) {
	tests := []struct {
		err  error
		want sqlerr.Code
	}{
		{err: nil, want: sqlerr.Other},
		{err: io.EOF, want: sqlerr.Other},
		{err: errors.New("some error"), want: sqlerr.Other},
		{err: &Error{Code: sqlerr.UniqueViolation}, want: sqlerr.UniqueViolation},
		{err: fmt.Errorf("wrapped: %w", &Error{Code: sqlerr.UniqueViolation}), want: sqlerr.UniqueViolation},
		{err: convertErr(nil, serverErr("23505")), want: sqlerr.UniqueViolation},
		{err: convertErr(nil, serverErr("08006")), want: sqlerr.ConnectionFailure},
		{err: convertErr(nil, &sdkcore.PostgresUnavailableError{Message: "connection refused"}), want: sqlerr.ConnectionFailure},
		{err: fmt.Errorf("wrapped: %w", convertErr(nil, &sdkcore.PostgresUnavailableError{Message: "connection refused"})), want: sqlerr.ConnectionFailure},
	}
	for _, tt := range tests {
		if got := ErrCode(tt.err); got != tt.want {
			t.Errorf("ErrCode(%v) = %v, want %v", tt.err, got, tt.want)
		}
	}
}

// serverErr is the error the runtime reports for SQLSTATE sqlState.
func serverErr(sqlState string) error {
	var fields []byte
	for _, f := range []string{"ERROR", sqlState, "it failed", "Key (id)=(1) already exists.", "Try another id.", "public", "users", "", "", "users_pkey"} {
		fields = binary.LittleEndian.AppendUint32(fields, uint32(len(f)))
		fields = append(fields, f...)
	}
	return &sdkcore.PostgresServerError{Message: "ERROR: it failed", Fields: fields}
}

// sqlState is the SQLSTATE err reports, by the SQLState method code that
// classifies database errors reads, as Encore's API framework does.
func sqlState(err error) string {
	var e interface{ SQLState() string }
	if errors.As(err, &e) {
		return e.SQLState()
	}
	return ""
}

func TestConvertErr(t *testing.T) {
	for _, code := range []string{"23505", "22P02", "40001", "57014", "08006", "42601"} {
		var pgErr *Error
		err := convertErr(context.Background(), serverErr(code))
		if !errors.As(err, &pgErr) || sqlState(err) != code {
			t.Errorf("convertErr(%s) = %#v, not the server's *Error with its SQLSTATE", code, err)
		}
	}
	unavailable := convertErr(context.Background(), &sdkcore.PostgresUnavailableError{Message: "connection refused"})
	if got := sqlState(unavailable); got != "08001" {
		t.Errorf("an unreachable database's SQLSTATE = %q, want 08001", got)
	}
	if err := convertErr(context.Background(), sdkcore.ErrPostgresCanceled); !errors.Is(err, context.Canceled) {
		t.Errorf("convertErr(canceled) = %v, not context.Canceled", err)
	}
	// The caller's mistakes are as they are, with no SQLSTATE.
	for _, err := range []error{errTxDone, errors.New("failed to encode args[0]"), &sdkcore.PostgresServerError{Message: "?"}} {
		if got := convertErr(context.Background(), err); got != err || sqlState(got) != "" {
			t.Errorf("convertErr(%v) = %v (SQLSTATE %q), want it unchanged", err, got, sqlState(got))
		}
	}

	if err := convertErr(nil, nil); err != nil {
		t.Errorf("convertErr(nil) = %v, want nil", err)
	}
	if err := convertErr(nil, sql.ErrNoRows); !errors.Is(err, sql.ErrNoRows) {
		t.Errorf("convertErr(sql.ErrNoRows) = %v, not sql.ErrNoRows", err)
	}
	var pgErr *Error
	err := convertErr(nil, serverErr("23503"))
	if !errors.As(err, &pgErr) || pgErr.Code != sqlerr.ForeignKeyViolation || pgErr.Message != "it failed" ||
		pgErr.Detail != "Key (id)=(1) already exists." || pgErr.Hint != "Try another id." ||
		pgErr.SchemaName != "public" || pgErr.TableName != "users" || pgErr.ConstraintName != "users_pkey" {
		t.Errorf("convertErr(23503) = %#v, not the server's *Error", pgErr)
	}
}

// A call cut short by its context reports the context's error, whatever it
// failed with.
func TestConvertErrPrefersTheContext(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if err := convertErr(ctx, serverErr("57014")); !errors.Is(err, context.Canceled) {
		t.Errorf("convertErr(canceled ctx) = %v", err)
	}
	ctx, cancel = context.WithDeadline(context.Background(), time.Now())
	defer cancel()
	if err := convertErr(ctx, serverErr("57014")); !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("convertErr(expired ctx) = %v", err)
	}
}
