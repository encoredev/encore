// Package postgres provides Encore services with direct access to their
// PostgreSQL databases.
//
// For documentation on using databases in Encore, see https://encore.dev/docs/develop/databases.
//
// # Privileges
//
// Queries called directly on a [Database] run with read-write privileges.
// Because each operation is visible at the call site, Encore's static analysis
// grants each service only the access it uses.
//
// For the same reason, a *Database cannot be passed around as a value. To pass
// a database to other code, create a [DatabaseRef] with the required privileges
// using [Database.Read], [Database.ReadPrimary], [Database.Write], or
// [Database.Admin]:
//
//	var DB = postgres.Named("hello")
//
//	// Library code accepts a Queryable handle.
//	func count(ctx context.Context, db postgres.Queryable) (n int64, err error) {
//		err = db.QueryRow(ctx, "SELECT count(*) FROM users").Scan(&n)
//		return n, err
//	}
//
//	func users(ctx context.Context) (int64, error) {
//		return count(ctx, DB.Read())
//	}
package postgres

import (
	"context"
	"database/sql"
	"encoding/binary"
	"errors"
	"fmt"
	"reflect"
	"runtime"
	"sync"

	"github.com/jackc/pgx/v5/pgtype"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// ErrNoRows is returned by Scan when QueryRow returns no rows.
// Test for it with errors.Is.
var ErrNoRows = sql.ErrNoRows

// ExecResult is the result of an Exec query.
type ExecResult interface {
	// RowsAffected returns the number of rows affected. For commands that do not
	// affect rows (such as "CREATE TABLE"), it returns 0.
	RowsAffected() int64
}

type execResult int64

func (r execResult) RowsAffected() int64 { return int64(r) }

// target is where a query runs: a connection of a database's pool, for an
// access, or a transaction's.
type target struct {
	db     *Database
	access access
	tx     *Tx // nil: the database's pool
}

// run runs r on the target: see sdkcore.PostgresDB.Run.
func (t target) run(ctx context.Context, r sdkcore.PostgresRun) (sdkcore.PostgresRunResult, error) {
	if t.tx != nil {
		return t.tx.run(ctx, r)
	}
	pool, err := t.db.open(ctx)
	if err != nil {
		return sdkcore.PostgresRunResult{}, err
	}
	return pool.Run(ctx, t.access.core(), sdkcore.SpanParent(ctx), r)
}

// encode encodes args for parameters of the types oids names.
func encode(oids []uint32, args []any) ([]byte, error) {
	m := typeMaps.Get().(*pgtype.Map)
	defer typeMaps.Put(m)
	return encodeParams(m, oids, args)
}

// runQuery runs query with args on t, discarding its rows if exec, and
// returns what it did, and for a query the columns to decode its rows by.
//
// When the database described the query before, args are encoded for the
// types that description gives, and the query is prepared, run and its
// first rows read in one call to the runtime. Otherwise, or if the
// statement's parameters prove to be of other types, the runtime prepares it
// and describes it, and it runs once args are encoded for that.
func runQuery(ctx context.Context, t target, query string, args []any, exec bool) (sdkcore.PostgresRunResult, []column, error) {
	if err := ctx.Err(); err != nil {
		return sdkcore.PostgresRunResult{}, nil, convertErr(ctx, err)
	}
	descs := t.db.descriptions()
	r := sdkcore.PostgresRun{Query: query, Exec: exec}
	if d, ok := descs.get(query); ok {
		// Args that cannot be encoded for it may suit the statement as it is
		// now: the runtime describes it.
		if params, err := encode(d.desc.params, args); err == nil {
			r.ParamOIDs, r.Known, r.Params = d.desc.params, true, params
		}
	} else if len(args) == 0 {
		// Without args, a statement without parameters runs at once.
		r.Known = true
		r.Params, _ = encode(nil, nil)
	}
	res, err := t.run(ctx, r)
	if err != nil {
		return res, nil, convertErr(ctx, err)
	}
	if res.Stmt != nil {
		stmt := res.Stmt
		desc, err := descs.put(query, res.Desc)
		var params []byte
		if err == nil {
			params, err = encode(desc.params, args)
		}
		if err != nil {
			stmt.Free(err.Error())
			return sdkcore.PostgresRunResult{}, nil, convertErr(ctx, err)
		}
		if exec {
			n, err := stmt.Exec(ctx, params)
			if err != nil {
				return sdkcore.PostgresRunResult{}, nil, convertErr(ctx, err)
			}
			return sdkcore.PostgresRunResult{Done: true, RowsAffected: n}, nil, nil
		}
		rows, err := stmt.Query(ctx, params)
		if err != nil {
			return sdkcore.PostgresRunResult{}, nil, convertErr(ctx, err)
		}
		return sdkcore.PostgresRunResult{Rows: rows}, desc.cols, nil
	}
	if exec {
		return res, nil, nil
	}
	// The statement may have been prepared again since: decode by its own.
	desc, err := descs.put(query, res.Desc)
	if err != nil {
		res.Rows.Free()
		return sdkcore.PostgresRunResult{}, nil, convertErr(ctx, err)
	}
	return res, desc.cols, nil
}

func exec(ctx context.Context, t target, query string, args []any) (ExecResult, error) {
	res, _, err := runQuery(ctx, t, query, args, true)
	if err != nil {
		return nil, err
	}
	return execResult(res.RowsAffected), nil
}

func queryRows(ctx context.Context, t target, query string, args []any) (*Rows, error) {
	res, cols, err := runQuery(ctx, t, query, args, false)
	if err != nil {
		return nil, err
	}
	rows := &Rows{ctx: ctx, h: res.Rows, cols: cols, done: res.Done}
	if res.Batch != nil {
		if len(res.Batch) < 4 {
			res.Rows.Free()
			return nil, convertErr(ctx, errMalformed)
		}
		rows.left = binary.LittleEndian.Uint32(res.Batch)
		rows.batch = res.Batch[4:]
	}
	if res.Rows != nil {
		// Rows never closed give their connection back once unreachable.
		runtime.AddCleanup(rows, (*sdkcore.PostgresRows).Free, res.Rows)
	}
	return rows, nil
}

// errTxDone is the error of using a transaction that has ended.
var errTxDone = sql.ErrTxDone

// Tx is a handle to a database transaction.
//
// See *database/sql.Tx for additional documentation.
type Tx struct {
	db *Database
	mu sync.Mutex
	h  *sdkcore.PostgresTx // nil once ended
}

func (tx *Tx) run(ctx context.Context, r sdkcore.PostgresRun) (sdkcore.PostgresRunResult, error) {
	tx.mu.Lock()
	defer tx.mu.Unlock()
	if tx.h == nil {
		return sdkcore.PostgresRunResult{}, errTxDone
	}
	return tx.h.Run(ctx, r)
}

// target is where the transaction's queries run.
func (tx *Tx) target() target { return target{db: tx.db, tx: tx} }

// Commit commits the transaction.
//
// See (*database/sql.Tx).Commit() for additional documentation.
func (tx *Tx) Commit() error {
	tx.mu.Lock()
	defer tx.mu.Unlock()
	if tx.h == nil {
		return convertErr(nil, errTxDone)
	}
	err := tx.h.Commit()
	tx.h = nil
	return convertErr(nil, err)
}

// Rollback aborts the transaction.
//
// See (*database/sql.Tx).Rollback() for additional documentation.
func (tx *Tx) Rollback() error {
	tx.mu.Lock()
	defer tx.mu.Unlock()
	if tx.h == nil {
		return convertErr(nil, errTxDone)
	}
	err := tx.h.Rollback()
	tx.h = nil
	return convertErr(nil, err)
}

// Exec executes a query in the transaction without returning any rows.
//
// See (*database/sql.Tx).ExecContext() for additional documentation.
func (tx *Tx) Exec(ctx context.Context, query string, args ...any) (ExecResult, error) {
	return exec(ctx, tx.target(), query, args)
}

// Query executes a query in the transaction that returns rows.
//
// See (*database/sql.Tx).QueryContext() for additional documentation.
func (tx *Tx) Query(ctx context.Context, query string, args ...any) (*Rows, error) {
	return queryRows(ctx, tx.target(), query, args)
}

// QueryRow executes a query in the transaction that is expected to return
// at most one row.
//
// See (*database/sql.Tx).QueryRowContext() for additional documentation.
func (tx *Tx) QueryRow(ctx context.Context, query string, args ...any) *Row {
	rows, err := queryRows(ctx, tx.target(), query, args)
	return &Row{rows: rows, err: err}
}

// Rows is the result of a query. Its cursor starts before the first row
// of the result set. Use Next to advance from row to row.
//
// Rows holds a connection until it is exhausted or closed. It is not safe
// for concurrent use.
//
// See *database/sql.Rows for additional documentation.
type Rows struct {
	ctx  context.Context
	h    *sdkcore.PostgresRows
	cols []column

	batch  []byte   // the rest of the current batch
	left   uint32   // the rows left in it
	done   bool     // whether it is the last
	values [][]byte // the current row's, nil for NULL
	err    error
	closed bool

	// What Scan decodes with, kept from one row to the next: as pgx does,
	// a column's plan is made once, and again only for a destination of
	// another type.
	m     *pgtype.Map
	plans []scanPlan
	// row is the slice values reuses.
	row [][]byte
}

// Close closes the Rows, preventing further enumeration.
//
// See (*database/sql.Rows).Close() for additional documentation.
func (r *Rows) Close() {
	if r.closed {
		return
	}
	r.closed = true
	r.values = nil
	r.batch = nil
	r.h.Free()
	if r.m != nil {
		typeMaps.Put(r.m)
		r.m, r.plans = nil, nil
	}
}

// Err returns the error, if any, encountered during iteration.
// Err may be called after an explicit or implicit Close.
//
// See (*database/sql.Rows).Err() for additional documentation.
func (r *Rows) Err() error { return r.err }

// fail closes the rows with err.
func (r *Rows) fail(err error) {
	if r.err == nil {
		r.err = convertErr(r.ctx, err)
	}
	r.Close()
}

// Next prepares the next result row for reading with the Scan method. It
// returns true on success, or false if there is no next result row or an error
// occurred while preparing it. Consult Err to distinguish between the two cases.
//
// Every call to Scan, including the first, must be preceded by a call to Next.
//
// See (*database/sql.Rows).Next() for additional documentation.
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
		batch, done, _, err := r.h.Next(r.ctx)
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
	if cap(r.row) < len(r.cols) {
		r.row = make([][]byte, len(r.cols))
	}
	values := r.row[:len(r.cols)]
	for i := range values {
		values[i] = rd.value()
	}
	if rd.bad {
		r.fail(errMalformed)
		return false
	}
	r.batch = rd.b
	r.left--
	r.values = values
	return true
}

// Scan copies the columns in the current row into the values pointed
// at by dest. The number of values in dest must match the number of columns
// in Rows. A nil dest skips its column.
//
// See (*database/sql.Rows).Scan() for additional documentation.
func (r *Rows) Scan(dest ...any) error {
	if r.values == nil {
		if r.err != nil {
			return r.err
		}
		return errors.New("postgres: Scan called without calling Next")
	}
	if len(dest) != len(r.cols) {
		err := fmt.Errorf("postgres: query returned %d columns, but Scan received %d destinations", len(r.cols), len(dest))
		r.fail(err)
		return r.err
	}
	if r.m == nil {
		r.m = typeMaps.Get().(*pgtype.Map)
		r.plans = make([]scanPlan, len(r.cols))
	}
	for i, d := range dest {
		if d == nil {
			continue
		}
		p := &r.plans[i]
		if t := reflect.TypeOf(d); p.plan == nil || p.dest != t {
			p.plan, p.dest = r.m.PlanScan(r.cols[i].oid, pgtype.BinaryFormatCode, d), t
		}
		if err := p.plan.Scan(r.values[i], d); err != nil {
			r.fail(fmt.Errorf("postgres: failed to scan column %q into dest[%d]: %w", r.cols[i].name, i, err))
			return r.err
		}
	}
	return nil
}

// scanPlan is how a column is decoded into a destination of type dest.
type scanPlan struct {
	plan pgtype.ScanPlan
	dest reflect.Type
}

// Row is the result of calling QueryRow to select a single row.
//
// See *database/sql.Row for additional documentation.
type Row struct {
	rows *Rows
	err  error
}

// Scan copies the columns from the matched row into the values
// pointed at by dest. If the query returned no rows, Scan returns [ErrNoRows].
//
// See (*database/sql.Row).Scan() for additional documentation.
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
	return r.rows.Scan(dest...)
}

// Err returns any error encountered while running the query.
// Scan also returns this error.
func (r *Row) Err() error {
	if r.err != nil {
		return r.err
	}
	return r.rows.Err()
}
