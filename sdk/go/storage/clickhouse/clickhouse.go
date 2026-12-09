// Package clickhouse provides Encore services access to ClickHouse databases.
//
// For documentation on using ClickHouse databases with Encore, see
// https://encore.dev/docs/go/primitives/clickhouse.
//
// # Parameters
//
// ClickHouse binds query parameters server-side: declare each parameter as
// {name:Type} in the SQL and pass its value with [Param]. Parameter values are
// never interpolated into the SQL text.
//
//	rows, err := Events.Query(ctx,
//		"SELECT id, at FROM events WHERE user_id = {user:UInt64} AND at > {since:DateTime64(3)}",
//		clickhouse.Param("user", userID),
//		clickhouse.Param("since", since))
//
// Calls also accept [Settings] and [QueryID] arguments.
//
// # Access levels
//
// Calling methods directly on a [Database] uses write access so Encore's
// static analyzer can infer each service's required permissions. To pass a
// database handle to helper code with an explicit access level, create a
// [DatabaseRef] using [Database.Read], [Database.Write], or [Database.Admin]:
//
//	var Events = clickhouse.Named("events")
//
//	func countEvents(ctx context.Context, db clickhouse.DatabaseRef) (n uint64, err error) {
//		err = db.QueryRow(ctx, "SELECT count() FROM events").Scan(&n)
//		return n, err
//	}
//
//	func count(ctx context.Context) (uint64, error) {
//		return countEvents(ctx, Events.Read())
//	}
//
// ClickHouse HTTP requests are stateless: there are no transactions, and
// temporary tables or SET statements do not persist across calls. Pass
// per-query [Settings] instead.
package clickhouse

import (
	"context"
	"fmt"
	"sync"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testscope"

	// Installs the runtime's tracer provider.
	_ "sdk.encore.dev/v2/tracing"
)

// NewDatabase declares a new ClickHouse database.
//
// Because Encore discovers databases via static analysis, NewDatabase must be
// called in a package-level variable declaration with constant literal
// arguments.
//
// The database name must be unique across the app's ClickHouse databases and
// use kebab-case (lowercase alphanumeric characters and hyphens). Do not
// rename a deployed database, as doing so provisions a new database instead.
func NewDatabase(name string, config DatabaseConfig) *Database {
	return database(name)
}

// DatabaseConfig configures a new ClickHouse database declared with
// [NewDatabase].
type DatabaseConfig struct {
	// Migrations is the slash-separated path to the directory containing
	// migration files, relative to the declaring package directory (cannot
	// contain "../"), such as "migrations" or "db/migrations".
	//
	// Migrations are ordered SQL files named <number>_<description>.up.sql.
	// Statements in each file run sequentially; because ClickHouse has no
	// transactions, a migration that fails mid-file leaves the database in a
	// dirty state.
	Migrations string

	// Tags attaches key/value metadata for policy evaluation (for example,
	// {"data": "pci"}). Up to 32 tags may be specified. Keys and values may
	// contain lowercase letters, digits, "_", and "-" (up to 63 characters),
	// and keys must start with a letter; keys starting with "encore" are
	// reserved. Must be a map literal of string literals; tags are not visible
	// at runtime.
	Tags map[string]string
}

// Named returns a handle to an existing ClickHouse database declared elsewhere
// with [NewDatabase]. The name must be a string literal constant for static
// analysis.
func Named(name string) *Database {
	return database(name)
}

// Database represents a ClickHouse database declared with [NewDatabase] or
// referenced with [Named].
//
// Calls route through the Encore runtime, which traces each query. Because
// queries run over ClickHouse's HTTP interface, declaring a Database does not
// eagerly open a connection.
type Database struct {
	name string

	mu sync.Mutex
	h  *sdkcore.ClickHouseDB // nil until first use
}

var (
	databasesMu sync.Mutex
	databases   = map[string]*Database{}
)

// database returns the singleton Database handle for name.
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

// open returns the runtime handle for the database (or the test's isolated
// instance when called in a test), opening it lazily on first use.
func (db *Database) open(ctx context.Context) (*sdkcore.ClickHouseDB, error) {
	s, err := testscope.Lookup(ctx)
	if err == nil && s != nil {
		var h *sdkcore.ClickHouseDB
		if h, err = s.ClickHouse(db.name); err == nil {
			return h, nil
		}
	}
	if err != nil {
		return nil, db.unavailable(err)
	}
	db.mu.Lock()
	defer db.mu.Unlock()
	if db.h != nil {
		return db.h, nil
	}
	h, err := sdkcore.OpenClickHouse(db.name)
	if err != nil {
		return nil, db.unavailable(err)
	}
	db.h = h
	return h, nil
}

// unavailable wraps err as an Unavailable [*Error] for this database.
func (db *Database) unavailable(err error) error {
	return &Error{
		Kind:    Unavailable,
		Message: fmt.Sprintf("clickhouse: database %s: %v", db.name, err),
	}
}

// Query executes a query that returns rows (typically SELECT) using write
// access. Pass query parameters with [Param], plus optional [Settings] and
// [QueryID].
//
// Rows stream from the server as they are read. Always close the returned
// [*Rows] or read them to completion; closing early cancels a read-only query
// on the server.
func (db *Database) Query(ctx context.Context, query string, args ...any) (*Rows, error) {
	return db.query(ctx, accessWrite, query, args)
}

// QueryRow executes a query expected to return a single row using write
// access. [Row.Scan] returns [ErrNoRows] if no rows match, or an [*Error] of
// kind [TooManyRows] if more than one row matches.
func (db *Database) QueryRow(ctx context.Context, query string, args ...any) *Row {
	return db.queryRow(ctx, accessWrite, query, args)
}

// Exec executes a statement using write access, discards any returned rows,
// and returns the server's execution summary.
func (db *Database) Exec(ctx context.Context, query string, args ...any) (ExecResult, error) {
	return db.exec(ctx, accessWrite, query, args)
}

// Insert inserts rows into table ("table" or "db.table") using write access
// via JSONEachRow format and returns the server's execution summary.
//
// rows must be a slice of structs, struct pointers, or map[string]any keyed by
// column name. Struct fields map to columns using their `ch:"name"` tag,
// falling back to their `json` tag and then the Go field name; a tag of "-"
// skips the field, and exported embedded structs are flattened. Columns are
// the union of all rows' keys; missing keys or nil values use the column
// default (unless the column is Nullable).
//
// Values convert according to the same rules as [Param]. Because rows are sent
// as JSON, non-UTF-8 byte slices cannot be inserted verbatim—use a
// parameterized INSERT ... VALUES statement for binary data. Pass Date values
// as "2006-01-02" strings rather than time.Time.
func (db *Database) Insert(ctx context.Context, table string, rows any, opts ...InsertOption) (ExecResult, error) {
	return db.insert(ctx, accessWrite, table, rows, opts)
}

// ConnectionString returns a connection URL (http[s]://user:password@host:port/database)
// for the write user, suitable for external ClickHouse HTTP clients such as
// clickhouse-go. For other access levels, call [DatabaseRef.ConnectionString].
//
// Because ConnectionString takes no context, in tests it resolves the test's
// isolated instance from the calling goroutine (see encoretest). Queries made
// through a custom client are not traced by Encore.
func (db *Database) ConnectionString() (string, error) {
	return db.connectionString(accessWrite)
}

func (db *Database) connectionString(access access) (string, error) {
	h, err := db.open(context.Background())
	if err != nil {
		return "", err
	}
	url, err := h.ConnString(access.core())
	if err != nil {
		return "", convertErr(nil, err)
	}
	return url, nil
}
