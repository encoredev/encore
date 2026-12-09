package clickhouse

import (
	"context"
	"database/sql"
	"errors"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// Kind classifies the category of a ClickHouse [*Error].
type Kind int

const (
	// Server indicates ClickHouse rejected or failed the query. [Error.Code]
	// holds the ClickHouse exception code and [Error.Name] its symbolic name
	// (such as 60 and "UNKNOWN_TABLE").
	Server Kind = iota + 1
	// Unavailable indicates the ClickHouse server could not be reached or is
	// not configured for the requested access level.
	Unavailable
	// Canceled indicates the call was canceled. When the caller's context is
	// canceled or exceeds its deadline, the context's error is returned
	// directly instead.
	Canceled
	// Decode indicates a response from ClickHouse could not be decoded.
	Decode
	// InvalidArgument indicates an invalid caller argument, such as an invalid
	// table name or an unsupported parameter value type.
	InvalidArgument
	// NoRows indicates [Row.Scan] received no rows. Matches [ErrNoRows] and
	// [sql.ErrNoRows].
	NoRows
	// TooManyRows indicates [Row.Scan] received more than one row.
	TooManyRows
)

func (k Kind) String() string {
	switch k {
	case Server:
		return "server"
	case Unavailable:
		return "unavailable"
	case Canceled:
		return "canceled"
	case Decode:
		return "decode"
	case InvalidArgument:
		return "invalid_argument"
	case NoRows:
		return "no_rows"
	case TooManyRows:
		return "too_many_rows"
	}
	return "unknown"
}

// Error represents a failed ClickHouse operation.
//
// [errors.Is] matches an *Error against this package's sentinel errors
// ([ErrNoRows], [ErrUnavailable], etc.) by [Kind], or against an *Error whose
// Kind (and non-zero Code or Name) matches:
//
//	if errors.Is(err, &clickhouse.Error{Kind: clickhouse.Server, Name: "UNKNOWN_TABLE"}) { … }
type Error struct {
	Kind Kind
	// Code is the ClickHouse exception code for [Server] errors, or 0 if unset.
	Code int
	// Name is the symbolic exception name (such as "UNKNOWN_TABLE") for
	// [Server] errors, or empty if unavailable.
	Name string
	// Message is the human-readable error message (for [Server] errors, the
	// exception text from ClickHouse).
	Message string
}

func (e *Error) Error() string { return e.Message }

// Is reports whether target matches e as described on [Error]. It also matches
// [NoRows] against [sql.ErrNoRows] and [Canceled] against [context.Canceled].
func (e *Error) Is(target error) bool {
	switch {
	case e.Kind == NoRows && target == sql.ErrNoRows:
		return true
	case e.Kind == Canceled && target == context.Canceled:
		return true
	}
	t, ok := target.(*Error)
	if !ok {
		return false
	}
	return t.Kind == e.Kind && (t.Code == 0 || t.Code == e.Code) && (t.Name == "" || t.Name == e.Name)
}

// Sentinel errors for each [Kind], for use with [errors.Is].
var (
	// ErrNoRows is returned by [Row.Scan] when a query returns no rows. It
	// also matches [sql.ErrNoRows] via [errors.Is].
	ErrNoRows          = &Error{Kind: NoRows, Message: "clickhouse: no rows returned"}
	ErrTooManyRows     = &Error{Kind: TooManyRows, Message: "clickhouse: query returned more than one row"}
	ErrServer          = &Error{Kind: Server, Message: "clickhouse: server error"}
	ErrUnavailable     = &Error{Kind: Unavailable, Message: "clickhouse: database unavailable"}
	ErrCanceled        = &Error{Kind: Canceled, Message: "clickhouse: call canceled"}
	ErrDecode          = &Error{Kind: Decode, Message: "clickhouse: failed to decode response"}
	ErrInvalidArgument = &Error{Kind: InvalidArgument, Message: "clickhouse: invalid argument"}
)

// invalid returns an InvalidArgument *Error prefixed with "clickhouse: ".
func invalid(msg string) error {
	return &Error{Kind: InvalidArgument, Message: "clickhouse: " + msg}
}

// convertErr converts runtime ClickHouse errors to *Error, prioritizing any
// cancellation or deadline error from ctx.
func convertErr(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	if ctx != nil {
		if ctxErr := ctx.Err(); ctxErr != nil {
			return ctxErr
		}
	}
	var ce *sdkcore.ClickHouseError
	if !errors.As(err, &ce) {
		return err
	}
	e := &Error{Code: int(ce.Code), Name: ce.Name, Message: ce.Message}
	switch ce.Kind {
	case sdkcore.ClickHouseServerError:
		e.Kind = Server
	case sdkcore.ClickHouseUnavailable:
		e.Kind = Unavailable
	case sdkcore.ClickHouseCanceled:
		e.Kind = Canceled
	case sdkcore.ClickHouseDecode:
		e.Kind = Decode
	default:
		e.Kind = InvalidArgument
	}
	return e
}
