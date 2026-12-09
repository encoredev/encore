package clickhouse

import (
	"context"
	"encoding/binary"
	"errors"
	"runtime"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// Read returns a [DatabaseRef] with read-only access (SELECT and SHOW).
// Requests execute as the database's read user (or a higher-privilege user
// with readonly=2), rejecting write statements.
func (db *Database) Read() DatabaseRef {
	return DatabaseRef{db: db, access: accessRead}
}

// Write returns a [DatabaseRef] with write access (reads, INSERT, and
// ALTER ... UPDATE/DELETE).
func (db *Database) Write() DatabaseRef {
	return DatabaseRef{db: db, access: accessWrite}
}

// Admin returns a [DatabaseRef] with full admin access, including DDL
// statements.
func (db *Database) Admin() DatabaseRef {
	return DatabaseRef{db: db, access: accessAdmin}
}

// access selects which ClickHouse user executes a request. Required permissions
// are inferred statically by Encore from calls to Read, Write, and Admin.
type access int

const (
	accessRead access = iota
	accessWrite
	accessAdmin
)

func (a access) core() sdkcore.ClickHouseAccess {
	switch a {
	case accessRead:
		return sdkcore.ClickHouseRead
	case accessAdmin:
		return sdkcore.ClickHouseAdmin
	default:
		return sdkcore.ClickHouseWrite
	}
}

// DatabaseRef is an access-scoped handle to a [Database], created with
// [Database.Read], [Database.Write], or [Database.Admin]. Unlike *Database,
// a DatabaseRef can be passed freely to helper functions and libraries.
type DatabaseRef struct {
	db     *Database
	access access
}

// Query runs [Database.Query] using this handle's access level.
func (r DatabaseRef) Query(ctx context.Context, query string, args ...any) (*Rows, error) {
	return r.db.query(ctx, r.access, query, args)
}

// QueryRow runs [Database.QueryRow] using this handle's access level.
func (r DatabaseRef) QueryRow(ctx context.Context, query string, args ...any) *Row {
	return r.db.queryRow(ctx, r.access, query, args)
}

// Exec runs [Database.Exec] using this handle's access level.
func (r DatabaseRef) Exec(ctx context.Context, query string, args ...any) (ExecResult, error) {
	return r.db.exec(ctx, r.access, query, args)
}

// Insert runs [Database.Insert] using this handle's access level. Calling
// Insert on a read-only handle fails.
func (r DatabaseRef) Insert(ctx context.Context, table string, rows any, opts ...InsertOption) (ExecResult, error) {
	return r.db.insert(ctx, r.access, table, rows, opts)
}

// ConnectionString returns [Database.ConnectionString] for this handle's
// access level. When a database does not have a dedicated read user, a read
// handle may return a higher-privilege user's credentials; external clients
// should set readonly=2 themselves to enforce read-only access.
func (r DatabaseRef) ConnectionString() (string, error) {
	return r.db.connectionString(r.access)
}

// ExecResult holds the execution summary reported by ClickHouse
// (from X-ClickHouse-Summary) for a statement or insert.
type ExecResult struct {
	// RowsWritten and BytesWritten report rows and bytes written.
	RowsWritten  uint64
	BytesWritten uint64
	// RowsRead and BytesRead report rows and bytes read.
	RowsRead  uint64
	BytesRead uint64
	// ResultRows is the number of rows in the result set.
	ResultRows uint64
	// Elapsed is the server-side execution time reported in the response.
	Elapsed time.Duration
	// QueryID is the server's query ID.
	QueryID string
}

// request builds the runtime ClickHouseRequest for query and args.
func request(ctx context.Context, query string, args []any) (sdkcore.ClickHouseRequest, error) {
	a, err := parseArgs(args)
	if err != nil {
		return sdkcore.ClickHouseRequest{}, err
	}
	return sdkcore.ClickHouseRequest{
		Parent:   sdkcore.SpanParent(ctx),
		SQL:      query,
		Params:   a.params,
		Settings: a.settings,
		QueryID:  a.queryID,
	}, nil
}

func (db *Database) query(ctx context.Context, access access, query string, args []any) (*Rows, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	req, err := request(ctx, query, args)
	if err != nil {
		return nil, err
	}
	h, err := db.open(ctx)
	if err != nil {
		return nil, err
	}
	rows, rawCols, err := h.Query(ctx, access.core(), req)
	if err != nil {
		return nil, convertErr(ctx, err)
	}
	r := &Rows{ctx: ctx, h: rows}
	// Ensure unclosed Rows release their runtime handle when garbage collected.
	runtime.AddCleanup(r, (*sdkcore.ClickHouseRows).Free, rows)
	if err := r.readColumns(rawCols); err != nil {
		r.Close()
		return nil, err
	}
	return r, nil
}

func (db *Database) queryRow(ctx context.Context, access access, query string, args []any) *Row {
	rows, err := db.query(ctx, access, query, args)
	return &Row{rows: rows, err: err}
}

func (db *Database) exec(ctx context.Context, access access, query string, args []any) (ExecResult, error) {
	if err := ctx.Err(); err != nil {
		return ExecResult{}, err
	}
	req, err := request(ctx, query, args)
	if err != nil {
		return ExecResult{}, err
	}
	h, err := db.open(ctx)
	if err != nil {
		return ExecResult{}, err
	}
	summary, err := h.Exec(ctx, access.core(), req)
	if err != nil {
		return ExecResult{}, convertErr(ctx, err)
	}
	return decodeSummary(summary)
}

func (db *Database) insert(ctx context.Context, access access, table string, rows any, opts []InsertOption) (ExecResult, error) {
	if err := ctx.Err(); err != nil {
		return ExecResult{}, err
	}
	var o insertOptions
	for _, opt := range opts {
		if opt != nil {
			opt.applyInsert(&o)
		}
	}
	payload, n, err := encodeRows(rows)
	if err != nil {
		return ExecResult{}, err
	}
	if n == 0 {
		return ExecResult{}, nil
	}
	settings, err := encodeSettings(o.settings)
	if err != nil {
		return ExecResult{}, err
	}
	h, err := db.open(ctx)
	if err != nil {
		return ExecResult{}, err
	}
	summary, err := h.Insert(ctx, access.core(), sdkcore.SpanParent(ctx), table, payload, settings, o.queryID)
	if err != nil {
		return ExecResult{}, convertErr(ctx, err)
	}
	return decodeSummary(summary)
}

func decodeSummary(b []byte) (ExecResult, error) {
	rd := &reader{b: b}
	id := rd.str()
	var n [6]uint64
	for i := range n {
		n[i] = rd.u64()
	}
	if rd.bad {
		return ExecResult{}, errMalformed
	}
	return ExecResult{
		QueryID:      id,
		RowsRead:     n[0],
		BytesRead:    n[1],
		RowsWritten:  n[2],
		BytesWritten: n[3],
		ResultRows:   n[4],
		Elapsed:      time.Duration(n[5]),
	}, nil
}

// errMalformed indicates an unexpected binary payload from the Encore runtime.
var errMalformed = errors.New("clickhouse: malformed data from Encore runtime")

// reader decodes little-endian binary data from the runtime, setting bad on truncation.
type reader struct {
	b   []byte
	bad bool
}

func (r *reader) take(n int) []byte {
	if r.bad || n < 0 || len(r.b) < n {
		r.bad = true
		return nil
	}
	out := r.b[:n:n]
	r.b = r.b[n:]
	return out
}

func (r *reader) u8() uint8 {
	if b := r.take(1); b != nil {
		return b[0]
	}
	return 0
}

func (r *reader) u32() uint32 {
	if b := r.take(4); b != nil {
		return binary.LittleEndian.Uint32(b)
	}
	return 0
}

func (r *reader) u64() uint64 {
	if b := r.take(8); b != nil {
		return binary.LittleEndian.Uint64(b)
	}
	return 0
}

func (r *reader) bytes() []byte {
	n := r.u32()
	return r.take(int(n))
}

func (r *reader) str() string { return string(r.bytes()) }
