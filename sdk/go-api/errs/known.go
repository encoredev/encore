package errs

import (
	"context"
	"database/sql"
	"errors"
)

// knownCode is the code of an error that is not an *Error but says what went
// wrong all the same: a context's error, sql.ErrNoRows, or a database error
// with its SQLSTATE (an error with a SQLState method, as the Infra SDK's
// *postgres.Error, pgx's *pgconn.PgError and lib/pq's *pq.Error have).
func knownCode(err error) (ErrCode, bool) {
	var sqlErr interface{ SQLState() string }
	switch {
	case errors.Is(err, context.DeadlineExceeded):
		return DeadlineExceeded, true
	case errors.Is(err, context.Canceled):
		return Canceled, true
	case errors.Is(err, sql.ErrNoRows):
		return NotFound, true
	case errors.As(err, &sqlErr):
		return sqlStateCode(sqlErr.SQLState()), true
	}
	return Unknown, false
}

// sqlStateCode is the code of a database error with the given SQLSTATE: see
// https://www.postgresql.org/docs/current/errcodes-appendix.html.
func sqlStateCode(sqlState string) ErrCode {
	switch sqlState {
	case "23505": // unique_violation
		return AlreadyExists
	case "25P02", // in_failed_sql_transaction
		"55P03": // lock_not_available
		return Aborted
	case "57014": // query_canceled
		return Canceled
	}
	class := sqlState[:min(2, len(sqlState))]
	switch class {
	case "22": // data exception: a value the query was given
		return InvalidArgument
	case "23": // integrity constraint violation
		return FailedPrecondition
	case "40": // transaction rollback: serialization failure, deadlock
		return Aborted
	case "08", // connection exception
		"53", // insufficient resources
		"57", // operator intervention: shutting down, cannot connect now
		"58": // system error
		return Unavailable
	default: // syntax errors, undefined objects, privileges, …
		return Internal
	}
}
