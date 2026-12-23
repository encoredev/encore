package sdkcore

/*
#include "encore_sdk_core.h"
#include "trampolines.h"
*/
import "C"

import (
	"context"
	"errors"
	"unsafe"
)

// PostgresProxyConnString returns the local proxy connection string for the named
// database, for a handle with access: the directory of a Unix socket
// (postgresql://encore:...@/<db>?host=<dir>&sslmode=disable), or on Windows a
// loopback TCP port (postgresql://encore:...@127.0.0.1:<port>/<db>?sslmode=disable).
// Connecting to
// it with a standard PostgreSQL driver routes through the runtime's managed
// proxy, which in a container dials the container's infra proxy. A read
// access's connects as the handle's queries run, its session read-only, as the
// core's encore_postgres_proxy_conn_string describes. A connection string is
// returned even for databases not yet explicitly configured, so this succeeds
// for any valid name.
func PostgresProxyConnString(name string, access PostgresAccess) (string, error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	var out *C.char
	var cErr *C.char
	if C.encore_postgres_proxy_conn_string(rt.h, cName, C.int(access), &out, &cErr) != C.ENCORE_OK {
		return "", goErr(cErr)
	}
	return goStringFree(out), nil
}

// Queries run on the core's connection pools. Statements, parameters, rows
// and server errors cross the boundary encoded, as the core's
// `ffi/postgres.rs` describes; the postgres package encodes and decodes
// them. These wrappers only carry the bytes. Blocking calls take a context,
// whose cancellation cancels them as the core describes.

// PostgresServerError is an error the database server reported. Fields holds
// its fields, encoded.
type PostgresServerError struct {
	Message string
	Fields  []byte
}

func (e *PostgresServerError) Error() string { return e.Message }

// PostgresUnavailableError reports that the database could not be reached.
type PostgresUnavailableError struct{ Message string }

func (e *PostgresUnavailableError) Error() string { return e.Message }

// ErrPostgresCanceled is returned by a call whose context was done before
// the server was involved.
var ErrPostgresCanceled = errors.New("encore: canceled")

// pgErr is the error of a call that returned status, with the message
// cErr and the server's error serverErr.
func pgErr(status C.int, cErr *C.char, serverErr C.EncoreBuf) error {
	msg := goErr(cErr).Error()
	switch status {
	case C.ENCORE_POSTGRES_SERVER_ERROR:
		return &PostgresServerError{Message: msg, Fields: bufBytes(serverErr)}
	case C.ENCORE_POSTGRES_UNAVAILABLE:
		return &PostgresUnavailableError{Message: msg}
	case C.ENCORE_POSTGRES_CANCELED:
		return ErrPostgresCanceled
	default:
		return errors.New(msg)
	}
}

// pgCancel is a cancel handle for a call that takes ctx, what cancels it,
// and what frees it once the call has completed; none if ctx is never done.
func pgCancel(ctx context.Context) (*C.EncorePostgresCancel, func(), func()) {
	if ctx == nil || ctx.Done() == nil {
		return nil, nil, func() {}
	}
	c := C.encore_postgres_cancel_new()
	return c, func() { C.encore_postgres_cancel(c) }, func() { C.encore_postgres_cancel_free(c) }
}

// PostgresDB is a database's connection pool in the core. It is never
// freed: the core closes its pools when it shuts down.
type PostgresDB struct{ h *C.EncorePostgresDb }

// PostgresAccess is what a handle to a database may do, which decides the
// connections its statements run on: a read one's run on the database's
// read-only pool, if its runtime config has one, and otherwise on
// connections of its pool made read-only, so writes fail with SQLSTATE
// 25006 and transactions are read-only.
type PostgresAccess C.int

const (
	PostgresImplicit    PostgresAccess = C.ENCORE_POSTGRES_ACCESS_IMPLICIT
	PostgresReadWrite   PostgresAccess = C.ENCORE_POSTGRES_ACCESS_READ_WRITE
	PostgresRead        PostgresAccess = C.ENCORE_POSTGRES_ACCESS_READ
	PostgresReadPrimary PostgresAccess = C.ENCORE_POSTGRES_ACCESS_READ_PRIMARY
	PostgresAdmin       PostgresAccess = C.ENCORE_POSTGRES_ACCESS_ADMIN
)

// OpenPostgres opens the named database's connection pool, which connects on
// first use. Every access shares it.
func OpenPostgres(name string) (*PostgresDB, error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	var cErr *C.char
	h := C.encore_postgres_open(rt.h, cName, &cErr)
	if h == nil {
		return nil, goErr(cErr)
	}
	return &PostgresDB{h: h}, nil
}

// Prepare prepares query on a connection from the pool for access, which the
// statement holds until it runs, and returns its description. The query's
// span is a child of parent (see SpanParent), or a root if nil.
func (db *PostgresDB) Prepare(ctx context.Context, access PostgresAccess, parent []byte, query string) (*PostgresStmt, []byte, error) {
	return prepare(ctx, db.h, nil, access, parent, query)
}

// PostgresIsolation is the isolation level of a transaction: the database's
// default, or the one named.
type PostgresIsolation C.int

const (
	PostgresIsolationDefault        PostgresIsolation = C.ENCORE_POSTGRES_ISOLATION_DEFAULT
	PostgresIsolationReadCommitted  PostgresIsolation = C.ENCORE_POSTGRES_ISOLATION_READ_COMMITTED
	PostgresIsolationRepeatableRead PostgresIsolation = C.ENCORE_POSTGRES_ISOLATION_REPEATABLE_READ
	PostgresIsolationSerializable   PostgresIsolation = C.ENCORE_POSTGRES_ISOLATION_SERIALIZABLE
)

// PostgresTxOptions says how a transaction runs. A false ReadOnly or
// Deferrable leaves the database's default.
type PostgresTxOptions struct {
	Isolation  PostgresIsolation
	ReadOnly   bool
	Deferrable bool
}

// Begin begins a transaction for access, on a connection of its own, run as
// opts say. A read access's transaction is read-only whatever they say. Its
// span is a child of parent.
func (db *PostgresDB) Begin(ctx context.Context, access PostgresAccess, opts PostgresTxOptions, parent []byte) (*PostgresTx, error) {
	var flags C.uint32_t
	if opts.ReadOnly {
		flags |= C.ENCORE_POSTGRES_TX_READ_ONLY
	}
	if opts.Deferrable {
		flags |= C.ENCORE_POSTGRES_TX_DEFERRABLE
	}
	c := newCall()
	defer c.release()
	cancel, cancelFn, free := pgCancel(ctx)
	defer free()
	status := C.encore_postgres_begin(db.h, C.int(access), C.int(opts.Isolation), flags,
		ctxPtr(parent), cancel, &c.out.tx, &c.out.server_err, &c.out.err, c.completion())
	if status = c.wait(ctx, status, cancelFn); status != C.ENCORE_OK {
		return nil, pgErr(status, c.out.err, c.out.server_err)
	}
	return &PostgresTx{h: c.out.tx}, nil
}

func prepare(ctx context.Context, db *C.EncorePostgresDb, tx *C.EncorePostgresTx, access PostgresAccess, parent []byte, query string) (*PostgresStmt, []byte, error) {
	c := newCall()
	defer c.release()
	cancel, cancelFn, free := pgCancel(ctx)
	defer free()
	q := unsafe.StringData(query)
	status := C.encore_postgres_prepare(db, tx, C.int(access), ctxPtr(parent), cancel,
		(*C.uint8_t)(unsafe.Pointer(q)), C.size_t(len(query)),
		&c.out.stmt, &c.out.desc, &c.out.server_err, &c.out.err, c.completion())
	if status = c.wait(ctx, status, cancelFn); status != C.ENCORE_OK {
		return nil, nil, pgErr(status, c.out.err, c.out.server_err)
	}
	return &PostgresStmt{h: c.out.stmt}, bufBytes(c.out.desc), nil
}

// PostgresRun is a query to run in one call: see PostgresDB.Run.
type PostgresRun struct {
	Query string
	// ParamOIDs are the types Params is encoded for, as a description of
	// the query from before says, when Known.
	ParamOIDs []uint32
	Known     bool
	Params    []byte
	// Exec discards the rows, for the number of rows affected.
	Exec bool
}

// PostgresRunResult is what running a query did: see PostgresDB.Run.
type PostgresRunResult struct {
	// Stmt is the statement prepared and not run, for parameters of other
	// types than the run said, which Desc describes; nil if it ran.
	Stmt *PostgresStmt
	// Desc describes the statement, for a query that ran or a statement
	// prepared.
	Desc []byte
	// Batch is the first batch of a query's rows, and Rows the rest of
	// them, nil once Done.
	Batch []byte
	Rows  *PostgresRows
	// Done is set with the last batch, and RowsAffected with it.
	Done         bool
	RowsAffected int64
}

// Run prepares r's query on a connection from the pool for access and runs
// it with its parameters, in one call, if they are encoded for the types the
// statement's are; otherwise returns it prepared, with its description, to
// encode them for and run with Query or Exec. The query's span is a child of
// parent.
func (db *PostgresDB) Run(ctx context.Context, access PostgresAccess, parent []byte, r PostgresRun) (PostgresRunResult, error) {
	return run(ctx, db.h, nil, access, parent, r)
}

func run(ctx context.Context, db *C.EncorePostgresDb, tx *C.EncorePostgresTx, access PostgresAccess, parent []byte, r PostgresRun) (PostgresRunResult, error) {
	c := newCall()
	defer c.release()
	cancel, cancelFn, free := pgCancel(ctx)
	defer free()
	q := unsafe.StringData(r.Query)
	status := C.encore_postgres_run(db, tx, C.int(access), ctxPtr(parent), cancel,
		(*C.uint8_t)(unsafe.Pointer(q)), C.size_t(len(r.Query)),
		C.bool(r.Known), (*C.uint32_t)(unsafe.SliceData(r.ParamOIDs)), C.size_t(len(r.ParamOIDs)),
		bytesPtr(r.Params), C.size_t(len(r.Params)), C.bool(r.Exec),
		&c.out.stmt, &c.out.desc, &c.out.rows, &c.out.batch, &c.out.done, &c.out.rows_affected,
		&c.out.server_err, &c.out.err, c.completion())
	status = c.wait(ctx, status, cancelFn)
	switch status {
	case C.ENCORE_OK:
		res := PostgresRunResult{
			Desc:         bufBytes(c.out.desc),
			Batch:        bufBytes(c.out.batch),
			Done:         bool(c.out.done),
			RowsAffected: int64(c.out.rows_affected),
		}
		if c.out.rows != nil {
			res.Rows = &PostgresRows{h: c.out.rows}
		}
		return res, nil
	case C.ENCORE_POSTGRES_DESCRIBED:
		return PostgresRunResult{Stmt: &PostgresStmt{h: c.out.stmt}, Desc: bufBytes(c.out.desc)}, nil
	default:
		return PostgresRunResult{}, pgErr(status, c.out.err, c.out.server_err)
	}
}

// PostgresTx is an open transaction. Not for concurrent use.
type PostgresTx struct{ h *C.EncorePostgresTx }

// Prepare prepares query in the transaction. Its span is a child of the
// transaction's.
func (tx *PostgresTx) Prepare(ctx context.Context, query string) (*PostgresStmt, []byte, error) {
	// The transaction runs as it was begun, whatever the access.
	return prepare(ctx, nil, tx.h, PostgresReadWrite, nil, query)
}

// Run runs r in the transaction, as PostgresDB.Run does.
func (tx *PostgresTx) Run(ctx context.Context, r PostgresRun) (PostgresRunResult, error) {
	return run(ctx, nil, tx.h, PostgresReadWrite, nil, r)
}

// Commit commits the transaction, and frees it whatever the result.
func (tx *PostgresTx) Commit() error {
	return tx.finish(true)
}

// Rollback rolls the transaction back, and frees it whatever the result.
func (tx *PostgresTx) Rollback() error {
	return tx.finish(false)
}

func (tx *PostgresTx) finish(commit bool) error {
	c := newCall()
	defer c.release()
	var status C.int
	if commit {
		status = C.encore_postgres_commit(tx.h, &c.out.server_err, &c.out.err, c.completion())
	} else {
		status = C.encore_postgres_rollback(tx.h, &c.out.server_err, &c.out.err, c.completion())
	}
	tx.h = nil
	if status = c.wait(nil, status, nil); status != C.ENCORE_OK {
		return pgErr(status, c.out.err, c.out.server_err)
	}
	return nil
}

// Free frees a transaction that has not ended, rolling it back.
func (tx *PostgresTx) Free() {
	if tx.h != nil {
		C.encore_postgres_tx_free(tx.h)
		tx.h = nil
	}
}

// PostgresStmt is a prepared statement, to run once with Query or Exec, or
// to Free.
type PostgresStmt struct{ h *C.EncorePostgresStmt }

// Query runs the statement with params, encoded, and returns its rows.
func (s *PostgresStmt) Query(ctx context.Context, params []byte) (*PostgresRows, error) {
	h := s.h
	s.h = nil
	c := newCall()
	defer c.release()
	cancel, cancelFn, free := pgCancel(ctx)
	defer free()
	status := C.encore_postgres_query(h, cancel, bytesPtr(params), C.size_t(len(params)),
		&c.out.rows, &c.out.server_err, &c.out.err, c.completion())
	if status = c.wait(ctx, status, cancelFn); status != C.ENCORE_OK {
		return nil, pgErr(status, c.out.err, c.out.server_err)
	}
	return &PostgresRows{h: c.out.rows}, nil
}

// Exec runs the statement with params, encoded, discarding its rows, and
// returns the number of rows it affected.
func (s *PostgresStmt) Exec(ctx context.Context, params []byte) (int64, error) {
	h := s.h
	s.h = nil
	c := newCall()
	defer c.release()
	cancel, cancelFn, free := pgCancel(ctx)
	defer free()
	status := C.encore_postgres_exec(h, cancel, bytesPtr(params), C.size_t(len(params)),
		&c.out.rows_affected, &c.out.server_err, &c.out.err, c.completion())
	if status = c.wait(ctx, status, cancelFn); status != C.ENCORE_OK {
		return 0, pgErr(status, c.out.err, c.out.server_err)
	}
	return int64(c.out.rows_affected), nil
}

// Free frees a statement that will not run, its span failed with reason.
func (s *PostgresStmt) Free(reason string) {
	if s.h == nil {
		return
	}
	cReason, free := cString(reason)
	defer free()
	C.encore_postgres_stmt_free(s.h, cReason)
	s.h = nil
}

// PostgresRows are the rows of a running query. Not for concurrent use.
type PostgresRows struct{ h *C.EncorePostgresRows }

// Next reads the next batch of rows, encoded. done is set with the last
// batch, which may hold rows, and rowsAffected with it.
func (r *PostgresRows) Next(ctx context.Context) (batch []byte, done bool, rowsAffected int64, err error) {
	c := newCall()
	defer c.release()
	cancel, cancelFn, free := pgCancel(ctx)
	defer free()
	status := C.encore_postgres_rows_next(r.h, cancel, &c.out.batch, &c.out.done,
		&c.out.rows_affected, &c.out.server_err, &c.out.err, c.completion())
	if status = c.wait(ctx, status, cancelFn); status != C.ENCORE_OK {
		return nil, false, 0, pgErr(status, c.out.err, c.out.server_err)
	}
	return bufBytes(c.out.batch), bool(c.out.done), int64(c.out.rows_affected), nil
}

// Free frees the rows, read to their end or not. A nil PostgresRows has
// nothing to free.
func (r *PostgresRows) Free() {
	if r != nil && r.h != nil {
		C.encore_postgres_rows_free(r.h)
		r.h = nil
	}
}
