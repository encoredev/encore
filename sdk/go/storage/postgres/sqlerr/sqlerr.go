// Package sqlerr provides common error codes for SQL databases.
//
// Not all error codes are supported by every database, and multiple
// underlying database errors may map to the same error code where their
// meanings overlap.
//
// Future releases may add new error codes and refine how underlying
// database errors map to them.
package sqlerr

// Code describes a category of database error.
// Other is reported when an error does not map to any defined code.
//
// Not all error codes are supported by every database, and multiple
// underlying database errors may map to the same error code where their
// meanings overlap.
type Code string

const (
	// Other is reported when an error does not map to any defined code.
	// Consult the underlying database error for more information.
	Other Code = "other"

	// NotNullViolation is reported when a NOT NULL constraint is violated.
	NotNullViolation Code = "not_null_violation"

	// ForeignKeyViolation is reported when a foreign key constraint is violated.
	ForeignKeyViolation Code = "foreign_key_violation"

	// UniqueViolation is reported when a unique constraint is violated.
	UniqueViolation Code = "unique_violation"

	// CheckViolation is reported when a CHECK constraint is violated.
	CheckViolation Code = "check_violation"

	// ExcludeViolation is reported when an exclusion constraint is violated.
	ExcludeViolation Code = "exclude_violation"

	// TransactionFailed is reported when running a command in a failed transaction
	// after a previous command failed.
	TransactionFailed Code = "transaction_failed"

	// DeadlockDetected is reported when a deadlock is detected.
	// Deadlock detection is best-effort and may not detect all deadlocks.
	DeadlockDetected Code = "deadlock_detected"

	// TooManyConnections is reported when the database rejects a connection
	// because it has reached its maximum connection limit.
	// This is distinct from waiting on a client connection pool.
	TooManyConnections Code = "too_many_connections"

	// SerializationFailure is reported when a transaction could not be
	// serialized with concurrent transactions. Retrying the transaction from
	// the beginning may succeed.
	SerializationFailure Code = "serialization_failure"

	// ReadOnlyTransaction is reported when a write statement runs in a
	// read-only transaction.
	ReadOnlyTransaction Code = "read_only_transaction"

	// LockNotAvailable is reported when a lock could not be acquired without
	// waiting (for example, with SELECT ... FOR UPDATE NOWAIT) or within the
	// lock timeout.
	LockNotAvailable Code = "lock_not_available"

	// QueryCanceled is reported when the database canceled a statement,
	// such as when it exceeded the statement timeout.
	QueryCanceled Code = "query_canceled"

	// ConnectionFailure is reported when the database could not be reached
	// or the connection failed.
	ConnectionFailure Code = "connection_failure"
)

// MapCode maps an underlying database error's SQLSTATE to a Code.
//
//publicapigen:drop
func MapCode(code string) Code {
	switch code {
	case "23502":
		return NotNullViolation
	case "23503":
		return ForeignKeyViolation
	case "23505":
		return UniqueViolation
	case "23514":
		return CheckViolation
	case "23P01":
		return ExcludeViolation
	case "25P02":
		return TransactionFailed
	case "40P01":
		return DeadlockDetected
	case "53300":
		return TooManyConnections
	case "40001":
		return SerializationFailure
	case "25006":
		return ReadOnlyTransaction
	case "55P03":
		return LockNotAvailable
	case "57014":
		return QueryCanceled
	}
	// Class 08 is connection exceptions.
	if len(code) == 5 && code[:2] == "08" {
		return ConnectionFailure
	}
	return Other
}

// Severity defines the severity of a database error.
type Severity string

const (
	SeverityError   Severity = "ERROR"
	SeverityFatal   Severity = "FATAL"
	SeverityPanic   Severity = "PANIC"
	SeverityWarning Severity = "WARNING"
	SeverityNotice  Severity = "NOTICE"
	SeverityDebug   Severity = "DEBUG"
	SeverityInfo    Severity = "INFO"
	SeverityLog     Severity = "LOG"
)

// MapSeverity maps the severity string from the underlying database
// to a Severity.
//
//publicapigen:drop
func MapSeverity(severity string) Severity {
	switch severity {
	case "ERROR":
		return SeverityError
	case "FATAL":
		return SeverityFatal
	case "PANIC":
		return SeverityPanic
	case "WARNING":
		return SeverityWarning
	case "NOTICE":
		return SeverityNotice
	case "DEBUG":
		return SeverityDebug
	case "INFO":
		return SeverityInfo
	case "LOG":
		return SeverityLog
	default:
		return SeverityError
	}
}
