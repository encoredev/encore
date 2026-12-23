package postgres

import (
	"context"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// Admin returns a handle to the database with admin-level privileges.
func (db *Database) Admin() DatabaseRef {
	return DatabaseRef{db: db, access: accessAdmin}
}

// Write returns a handle to the database with read-write privileges.
func (db *Database) Write() DatabaseRef {
	return DatabaseRef{db: db, access: accessWrite}
}

// Read returns a handle to the database with read-only privileges, which may
// connect to a read replica. To always read from the primary server, use
// [Database.ReadPrimary].
func (db *Database) Read() DatabaseRef {
	return DatabaseRef{db: db, access: accessRead}
}

// ReadPrimary returns a handle to the database with read-only privileges that
// always connects to the primary server, even when read replicas are available.
func (db *Database) ReadPrimary() DatabaseRef {
	return DatabaseRef{db: db, access: accessReadPrimary}
}

// access is the privileges a DatabaseRef was made with.
//
// What the service is granted comes from the calls that make the handles,
// which Encore's parser reads. Which connections a handle's queries run on
// the runtime decides from it: an admin or write handle's on the database's
// pool, read-write. A read handle's on the database's read-only pool, if its
// runtime config has one, which may be on a read replica, and a
// read-primary handle's too if that pool is on the primary. Otherwise they
// share the database's pool, each connection made read-only as a read handle
// takes it, and read-write again as a write handle does.
type access int

const (
	accessAdmin access = iota
	accessWrite
	accessRead
	accessReadPrimary
	accessImplicit
)

// DatabaseRef is a scoped handle to a [Database] created by [Database.Admin],
// [Database.Write], [Database.Read], or [Database.ReadPrimary]. Unlike
// *Database, a DatabaseRef can be passed freely to other code.
//
// Its methods mirror those on [Database]. On a read-only handle, queries run
// on read-only connections where writes fail with read_only_sql_transaction
// (SQLSTATE 25006), and started transactions are always read-only. When no
// dedicated read-only pool is configured, read handles share the primary pool
// with default_transaction_read_only enabled per checkout, which guards against
// accidental writes rather than untrusted SQL (a session can run
// SET default_transaction_read_only = off). When a read-only pool is
// configured, its database role enforces read-only access.
type DatabaseRef struct {
	db     *Database
	access access
}

// core is the access the runtime runs the handle's queries with.
func (a access) core() sdkcore.PostgresAccess {
	switch a {
	case accessImplicit:
		return sdkcore.PostgresImplicit
	case accessAdmin:
		return sdkcore.PostgresAdmin
	case accessRead:
		return sdkcore.PostgresRead
	case accessReadPrimary:
		return sdkcore.PostgresReadPrimary
	default:
		return sdkcore.PostgresReadWrite
	}
}

// Exec executes a query without returning any rows. See [Database.Exec].
func (r DatabaseRef) Exec(ctx context.Context, query string, args ...any) (ExecResult, error) {
	return exec(ctx, target{db: r.db, access: r.access}, query, args)
}

// Query executes a query that returns rows. See [Database.Query].
func (r DatabaseRef) Query(ctx context.Context, query string, args ...any) (*Rows, error) {
	return queryRows(ctx, target{db: r.db, access: r.access}, query, args)
}

// QueryRow executes a query expected to return at most one row. See [Database.QueryRow].
func (r DatabaseRef) QueryRow(ctx context.Context, query string, args ...any) *Row {
	rows, err := queryRows(ctx, target{db: r.db, access: r.access}, query, args)
	return &Row{rows: rows, err: err}
}

// Begin starts a new transaction. See [Database.Begin].
// Transactions started on a read handle are always read-only.
func (r DatabaseRef) Begin(ctx context.Context) (*Tx, error) {
	return r.db.begin(ctx, r.access, TxOptions{})
}

// BeginTx starts a new transaction with the given options. See [Database.BeginTx].
// Transactions started on a read handle are always read-only regardless of opts.
func (r DatabaseRef) BeginTx(ctx context.Context, opts TxOptions) (*Tx, error) {
	return r.db.begin(ctx, r.access, opts)
}

// ConnectionString returns a connection string for this handle's access level.
// See [Database.ConnectionString]. Write and admin handles connect read-write.
// Read handles connect through the read-only pool (using a read replica for
// [Database.Read]) when available, or to the primary with
// default_transaction_read_only enabled.
//
// Queries made through this connection string are not traced.
func (r DatabaseRef) ConnectionString() (string, error) {
	return r.db.connectionString(r.access)
}

// Queryable is implemented by [DatabaseRef] and [*Tx], allowing shared library
// code to run queries against either a database handle or a transaction.
//
// Although [*Database] implements these methods, Encore rejects passing a
// *Database to helper functions; pass a [DatabaseRef] with the required
// privileges instead.
type Queryable interface {
	Exec(ctx context.Context, query string, args ...any) (ExecResult, error)
	Query(ctx context.Context, query string, args ...any) (*Rows, error)
	QueryRow(ctx context.Context, query string, args ...any) *Row
}

var (
	_ Queryable = DatabaseRef{}
	_ Queryable = (*Tx)(nil)
)
