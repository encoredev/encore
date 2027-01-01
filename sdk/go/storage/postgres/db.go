package postgres

import (
	"context"
	"fmt"
	"runtime"
	"sync"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testscope"

	// Installs the runtime's tracer provider.
	_ "sdk.encore.dev/v2/tracing"
)

// Database represents a PostgreSQL database declared with [NewDatabase] or
// referenced with [Named].
//
// Queries run on the Encore runtime's connection pool, which records tracing
// spans. Declaring a database does not open a connection; the pool connects on
// first use.
type Database struct {
	name string

	mu   sync.Mutex
	pool *sdkcore.PostgresDB // nil until first use

	descs descCache
}

var (
	databasesMu sync.Mutex
	databases   = map[string]*Database{}
)

// database is the Database named name, the same for every declaration of it.
func database(name string) *Database {
	databasesMu.Lock()
	defer databasesMu.Unlock()
	if db, ok := databases[name]; ok {
		return db
	}
	db := &Database{name: name}
	databases[name] = db
	return db
}

// open returns the database's connection pool for a call made with ctx,
// opening it the first time. The runtime closes it when it shuts down. In a
// test it is the pool of the test's own instance (see encoretest).
func (db *Database) open(ctx context.Context) (*sdkcore.PostgresDB, error) {
	s, err := testscope.Lookup(ctx)
	if err == nil && s != nil {
		var pool *sdkcore.PostgresDB
		if pool, err = s.Postgres(db.name); err == nil {
			return pool, nil
		}
	}
	if err != nil {
		return nil, &unavailableError{fmt.Errorf("postgres: database %s: %w", db.name, err)}
	}
	db.mu.Lock()
	defer db.mu.Unlock()
	if db.pool != nil {
		return db.pool, nil
	}
	pool, err := sdkcore.OpenPostgres(db.name)
	if err != nil {
		return nil, &unavailableError{fmt.Errorf("postgres: database %s: %w", db.name, err)}
	}
	db.pool = pool
	return pool, nil
}

// descriptions are the descriptions of the queries run on the database.
func (db *Database) descriptions() *descCache { return &db.descs }

// ConnectionString returns a connection string for connecting to this database
// with an external driver or custom connection pool. It connects with
// read-write privileges through the runtime's local proxy; use
// [DatabaseRef.ConnectionString] on a read handle for a read-only connection.
//
// Because ConnectionString takes no context, in tests it resolves to the active
// test's database instance when called from the test goroutine or a goroutine
// started by the test (see encoretest).
//
// Queries made through this connection string are not traced.
func (db *Database) ConnectionString() (string, error) {
	return db.connectionString(accessImplicit)
}

// connectionString is the connection string for a handle with access (see
// [access]).
func (db *Database) connectionString(access access) (string, error) {
	s, err := testscope.Lookup(context.Background())
	var connStr string
	if err == nil {
		if s != nil {
			connStr, err = s.PostgresConnString(db.name, access.core())
		} else {
			connStr, err = sdkcore.PostgresProxyConnString(db.name, access.core())
		}
	}
	if err != nil {
		return "", &unavailableError{fmt.Errorf("postgres: database %s: %w", db.name, err)}
	}
	return connStr, nil
}

// Exec executes a query without returning any rows.
// The args are for any placeholder parameters in the query.
//
// See (*database/sql.DB).ExecContext() for additional documentation.
func (db *Database) Exec(ctx context.Context, query string, args ...any) (ExecResult, error) {
	return exec(ctx, target{db: db, access: accessImplicit}, query, args)
}

// Query executes a query that returns rows, typically a SELECT.
// The args are for any placeholder parameters in the query.
//
// See (*database/sql.DB).QueryContext() for additional documentation.
func (db *Database) Query(ctx context.Context, query string, args ...any) (*Rows, error) {
	return queryRows(ctx, target{db: db, access: accessImplicit}, query, args)
}

// QueryRow executes a query that is expected to return at most one row.
//
// See (*database/sql.DB).QueryRowContext() for additional documentation.
func (db *Database) QueryRow(ctx context.Context, query string, args ...any) *Row {
	rows, err := queryRows(ctx, target{db: db, access: accessImplicit}, query, args)
	return &Row{rows: rows, err: err}
}

// Begin starts a new database transaction on its own connection.
//
// See (*database/sql.DB).Begin() for additional documentation.
func (db *Database) Begin(ctx context.Context) (*Tx, error) {
	return db.begin(ctx, accessImplicit, TxOptions{})
}

// BeginTx starts a new database transaction on its own connection with the
// specified options (such as isolation level and read-only mode).
//
// See (*database/sql.DB).BeginTx() for additional documentation.
func (db *Database) BeginTx(ctx context.Context, opts TxOptions) (*Tx, error) {
	return db.begin(ctx, accessImplicit, opts)
}

// IsolationLevel specifies the isolation level for a database transaction.
type IsolationLevel int

const (
	// DefaultIsolation uses the database's default isolation level
	// (typically READ COMMITTED).
	DefaultIsolation IsolationLevel = iota
	ReadCommitted
	RepeatableRead
	Serializable
)

// TxOptions configures a database transaction. The zero value uses the
// database's defaults, matching [Database.Begin].
type TxOptions struct {
	// Isolation is the transaction's isolation level.
	Isolation IsolationLevel
	// ReadOnly marks the transaction READ ONLY so any write statement fails with
	// read_only_sql_transaction (SQLSTATE 25006). Transactions started from a
	// read handle are always read-only regardless of this field.
	ReadOnly bool
	// Deferrable marks the transaction DEFERRABLE. Only applies to serializable,
	// read-only transactions, causing them to wait until they can run without
	// serialization failures.
	Deferrable bool
}

// core is the options the runtime begins the transaction with.
func (o TxOptions) core() (sdkcore.PostgresTxOptions, error) {
	var isolation sdkcore.PostgresIsolation
	switch o.Isolation {
	case DefaultIsolation:
		isolation = sdkcore.PostgresIsolationDefault
	case ReadCommitted:
		isolation = sdkcore.PostgresIsolationReadCommitted
	case RepeatableRead:
		isolation = sdkcore.PostgresIsolationRepeatableRead
	case Serializable:
		isolation = sdkcore.PostgresIsolationSerializable
	default:
		return sdkcore.PostgresTxOptions{}, fmt.Errorf("postgres: unknown isolation level %d", o.Isolation)
	}
	return sdkcore.PostgresTxOptions{
		Isolation:  isolation,
		ReadOnly:   o.ReadOnly,
		Deferrable: o.Deferrable,
	}, nil
}

// begin opens a transaction for access (see [access]), run as opts say.
func (db *Database) begin(ctx context.Context, access access, opts TxOptions) (*Tx, error) {
	if err := ctx.Err(); err != nil {
		return nil, convertErr(ctx, err)
	}
	coreOpts, err := opts.core()
	if err != nil {
		return nil, err
	}
	pool, err := db.open(ctx)
	if err != nil {
		return nil, err
	}
	tx, err := pool.Begin(ctx, access.core(), coreOpts, sdkcore.SpanParent(ctx))
	if err != nil {
		return nil, convertErr(ctx, err)
	}
	t := &Tx{db: db, h: tx}
	// A transaction never ended rolls back once unreachable.
	runtime.AddCleanup(t, (*sdkcore.PostgresTx).Free, tx)
	return t, nil
}
