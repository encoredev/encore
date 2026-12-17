package clickhouse

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// Rows represents the streaming result set of a ClickHouse query. Its cursor
// starts before the first row; call [Rows.Next] to advance through rows.
//
// Always call [Rows.Close] or read until [Rows.Next] returns false; closing
// early cancels a read-only query on the server. Rows is not safe for
// concurrent use.
type Rows struct {
	ctx     context.Context
	h       *sdkcore.ClickHouseRows
	cols    []string
	types   []string
	queryID string

	batch  []byte  // remaining bytes in the current batch
	left   uint32  // unread rows remaining in the current batch
	done   bool    // whether the current batch is the final one
	values []value // decoded values for the current row
	err    error
	closed bool
}

func (r *Rows) readColumns(b []byte) error {
	var err error
	r.queryID, r.cols, r.types, err = decodeColumns(b)
	return err
}

// Columns returns the column names of the result set.
func (r *Rows) Columns() []string { return r.cols }

// ColumnTypes returns the ClickHouse type names of the result columns (for
// example, "UInt64", "Nullable(String)", or "DateTime64(3, 'UTC')").
func (r *Rows) ColumnTypes() []string { return r.types }

// QueryID returns the server's query ID for this result set.
func (r *Rows) QueryID() string { return r.queryID }

// Close closes the result set and releases its resources. Closing early
// cancels a read-only query on the server.
func (r *Rows) Close() {
	if r.closed {
		return
	}
	r.closed = true
	r.values = nil
	r.batch = nil
	r.h.Free()
}

// Err returns any error encountered during iteration (such as a server
// exception raised mid-stream). Err may be called after an explicit or
// implicit [Rows.Close].
func (r *Rows) Err() error { return r.err }

// fail records err (if none is set) and closes the result set.
func (r *Rows) fail(err error) {
	if r.err == nil {
		r.err = convertErr(r.ctx, err)
	}
	r.Close()
}

// Next prepares the next result row for reading with [Rows.Scan]. It returns
// true if a row is available, or false when the result set is exhausted or an
// error occurs; check [Rows.Err] to distinguish the two cases.
//
// Every call to [Rows.Scan], including the first, must be preceded by Next.
func (r *Rows) Next() bool {
	if r.closed {
		return false
	}
	for r.left == 0 {
		if r.done {
			r.Close()
			return false
		}
		if err := r.ctx.Err(); err != nil {
			r.fail(err)
			return false
		}
		batch, done, err := r.h.Next(r.ctx)
		if err != nil {
			r.fail(err)
			return false
		}
		if len(batch) < 4 {
			r.fail(errMalformed)
			return false
		}
		r.left = binary.LittleEndian.Uint32(batch)
		r.batch = batch[4:]
		r.done = done
	}

	rd := &reader{b: r.batch}
	if r.values == nil {
		r.values = make([]value, len(r.cols))
	}
	for i := range r.values {
		r.values[i] = decodeColumn(rd)
	}
	if rd.bad {
		r.fail(errMalformed)
		return false
	}
	r.batch, r.left = rd.b, r.left-1
	return true
}

// Scan copies the columns of the current row into the pointers in dest. The
// number of arguments must match the number of columns; a nil entry skips its
// column.
//
// Supported destination conversions:
//
//   - *any: nil for NULL; bool; int64 (Int8–Int64), uint64 (UInt8–UInt64),
//     *big.Int (128- and 256-bit integers); float32, float64; string (String,
//     FixedString, Enum, exact Decimal text, hyphenated UUID); time.Time
//     (Date, DateTime, DateTime64 in the column's time zone or UTC);
//     time.Duration (Time, Time64); netip.Addr (IPv4, IPv6); []any (Array,
//     Tuple); map[string]any or map[any]any (Map); jsontext.Value (JSON).
//   - **T (pointer to pointer): set to nil for NULL, otherwise populated with
//     the converted T. Scanning NULL into a non-pointer that does not
//     implement sql.Scanner returns an error.
//   - [database/sql.Scanner] (such as sql.NullString): receives a database/sql
//     driver value.
//   - integer types: from any integer, Decimal, or String column (with
//     overflow checks); bool from Bool or integer 0/1.
//   - float32 and float64: from floats, integers, and Decimals.
//   - string and []byte: text form of any non-composite column.
//   - [16]byte (and UUID types) from UUID; [N]byte from FixedString(N).
//   - time.Time from Date, DateTime, and DateTime64; time.Duration from Time
//     and Time64.
//   - net.IP and netip.Addr from IPv4 and IPv6; *big.Int and big.Int from any
//     integer.
//   - [encoding.TextUnmarshaler] (such as decimal or UUID types): from text.
//   - slices and arrays from Array and Tuple; maps from Map (element by
//     element).
//   - jsontext.Value, []byte, and string from JSON as raw text; any other
//     type from JSON via encoding/json/v2.Unmarshal.
func (r *Rows) Scan(dest ...any) error {
	if r.values == nil {
		if r.err != nil {
			return r.err
		}
		return errors.New("clickhouse: Scan called before Next")
	}
	if len(dest) != len(r.cols) {
		err := fmt.Errorf("clickhouse: expected %d destination arguments in Scan, got %d", len(r.cols), len(dest))
		r.fail(err)
		return r.err
	}
	for i, d := range dest {
		if d == nil {
			continue
		}
		if err := scanColumn(&r.values[i], d); err != nil {
			r.fail(fmt.Errorf("clickhouse: failed to scan column %q (%s) into dest[%d]: %w", r.cols[i], r.types[i], i, err))
			return r.err
		}
	}
	return nil
}

// Row represents a single-row result returned by [Database.QueryRow] or
// [DatabaseRef.QueryRow].
type Row struct {
	rows *Rows
	err  error
}

// Scan copies the matched row's columns into dest (see [Rows.Scan]). It
// returns [ErrNoRows] if the query returned no rows, or an [*Error] of kind
// [TooManyRows] if it returned more than one row (add LIMIT 1 if you only
// want the first row).
func (r *Row) Scan(dest ...any) error {
	if r.err != nil {
		return r.err
	}
	defer r.rows.Close()
	if !r.rows.Next() {
		if err := r.rows.Err(); err != nil {
			return err
		}
		return ErrNoRows
	}
	if err := r.rows.Scan(dest...); err != nil {
		return err
	}
	if r.rows.Next() {
		return ErrTooManyRows
	}
	return r.rows.Err()
}

// Err returns any query error without requiring a call to [Row.Scan].
func (r *Row) Err() error {
	if r.err != nil {
		return r.err
	}
	return r.rows.Err()
}
