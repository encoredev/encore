package postgres

import (
	"context"
	"database/sql"
	"errors"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/storage/postgres/sqlerr"
)

// ErrCode returns the error code for err: the Code of an [*Error], or
// [sqlerr.ConnectionFailure] if the database could not be reached.
// If err is nil or neither of these, ErrCode returns [sqlerr.Other].
func ErrCode(err error) sqlerr.Code {
	var pgerr *Error
	if errors.As(err, &pgerr) {
		return pgerr.Code
	}
	var unavailable *unavailableError
	if errors.As(err, &unavailable) {
		return sqlerr.ConnectionFailure
	}
	return sqlerr.Other
}

// Error represents an error reported by the database server.
// Not all errors returned by this package are of this type; it is only
// returned for server-reported errors. Connection errors are not *Error
// values, though [ErrCode] reports [sqlerr.ConnectionFailure] for them.
//
// Fields such as SchemaName, TableName, ColumnName, DataTypeName, and
// ConstraintName are populated only for certain error types; see
// https://www.postgresql.org/docs/current/errcodes-appendix.html.
// Do not assume the presence of one field guarantees the presence of another.
type Error struct {
	// Code defines the general class of the error.
	// See [sqlerr.Code] for possible values.
	Code sqlerr.Code

	// Severity is the severity of the error.
	Severity sqlerr.Severity

	// DatabaseCode is the underlying database server's SQLSTATE error code.
	DatabaseCode string

	// Message is the primary human-readable error message (typically one line).
	// Always present.
	Message string

	// Detail is an optional secondary message with additional facts about the
	// problem, such as the conflicting key for a unique violation.
	Detail string

	// Hint is an optional suggestion for resolving the problem.
	Hint string

	// SchemaName is the name of the schema containing the database object
	// associated with the error, if any.
	SchemaName string

	// TableName is the name of the table associated with the error, if any.
	// See SchemaName for the table's schema.
	TableName string

	// ColumnName is the name of the column associated with the error, if any.
	// See SchemaName and TableName to identify the table.
	ColumnName string

	// DataTypeName is the name of the data type associated with the error, if any.
	// See SchemaName for the data type's schema.
	DataTypeName string

	// ConstraintName is the name of the constraint associated with the error, if any.
	// Indexes are treated as constraints even if not created with constraint syntax.
	ConstraintName string
}

func (pe *Error) Error() string {
	return string(pe.Severity) + ": " + pe.Message + " (Code " + string(pe.Code) + ": SQLSTATE " + pe.DatabaseCode + ")"
}

// SQLState returns the error's SQLSTATE code (its DatabaseCode). Encore's API
// framework maps this code to an API error code (for example, already_exists
// for a unique violation).
func (pe *Error) SQLState() string { return pe.DatabaseCode }

// unavailableError is an error reaching the database. Its SQLSTATE,
// sqlclient_unable_to_establish_sqlconnection, says so to code that classifies
// database errors by theirs, as Encore's API framework does: unavailable.
// ErrCode reports it as sqlerr.ConnectionFailure.
type unavailableError struct{ err error }

func (e *unavailableError) Error() string    { return e.err.Error() }
func (e *unavailableError) Unwrap() error    { return e.err }
func (e *unavailableError) SQLState() string { return "08001" }

// convertErr is err as this package reports it: an error the server reported
// as an *Error, sql.ErrNoRows as it is, a database that could not be reached
// as an error with SQLSTATE 08001 (see [unavailableError]), and a canceled
// query as context.Canceled; the rest, the caller's mistakes (arguments of
// the wrong type, a closed transaction), as they are. If ctx is done, the
// error is ctx's: whatever the call failed with, it was cut short.
func convertErr(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	if ctx != nil {
		if ctxErr := ctx.Err(); ctxErr != nil {
			return ctxErr
		}
	}

	var serverErr *sdkcore.PostgresServerError
	var unavailable *sdkcore.PostgresUnavailableError
	switch {
	case errors.As(err, &serverErr):
		if pgErr, ok := decodeServerError(serverErr.Fields); ok {
			return pgErr
		}
	case errors.Is(err, sql.ErrNoRows):
		return sql.ErrNoRows
	case errors.As(err, &unavailable):
		return &unavailableError{err}
	case errors.Is(err, sdkcore.ErrPostgresCanceled):
		return context.Canceled
	}
	return err
}
