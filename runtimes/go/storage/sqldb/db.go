package sqldb

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"database/sql"
	"database/sql/driver"
	"errors"
	"fmt"
	"net"
	"strings"
	"sync"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"

	"encore.dev/appruntime/exported/config"
	"encore.dev/appruntime/exported/model"
	"encore.dev/appruntime/exported/stack"
	"encore.dev/appruntime/exported/trace2"
	"encore.dev/storage/sqldb/internal/stdlibdriver"
)

type Database struct {
	name     string
	origName string // original name if this was cloned.
	mgr      *Manager
	hooks    *hookList

	noopDB bool // true if this is a dummy database that does nothing and returns errors for all operations

	initOnce sync.Once
	pool     *pgxpool.Pool
	connStr  string

	stdlibOnce sync.Once
	stdlib     *sql.DB
}

// Hooks defines callbacks that can be registered for database lifecycle events.
type Hooks struct {
	// AfterConnect is called whenever a new database connection is established.
	// Returning an error aborts creation of that connection.
	AfterConnect func(context.Context, *pgx.Conn) error
}

type hookList struct {
	mu    sync.RWMutex
	hooks []Hooks
}

// AddHooks registers callbacks to run for this database.
// Does not have any effect when using the database/sql integration via the (*Database).Stdlib method.
func (db *Database) AddHooks(h Hooks) {
	db.hooks.mu.Lock()
	db.hooks.hooks = append(db.hooks.hooks, h)
	db.hooks.mu.Unlock()
}

func (hooks *hookList) runAfterConnectHooks(ctx context.Context, conn *pgx.Conn) error {
	if hooks == nil {
		return nil
	}
	hooks.mu.RLock()
	registered := hooks.hooks
	hooks.mu.RUnlock()

	for _, hook := range registered {
		if hook.AfterConnect != nil {
			if err := hook.AfterConnect(ctx, conn); err != nil {
				return err
			}
		}
	}

	return nil
}

var errNoopDB = errors.New("sqldb: this service is not configured to use this database. Use sqldb.Named in this service to get a reference and access to the database from this service")

func (db *Database) init() {
	if db.noopDB {
		return
	}

	db.initOnce.Do(func() {
		if db.pool == nil {
			pool, found := db.mgr.getPool(db.origName, db.name, db.hooks)
			db.pool, db.noopDB = pool, !found
		}

		if !db.noopDB {
			cfg := db.pool.Config()
			db.connStr = stdlibdriver.RegisterConnConfig(cfg.ConnConfig, cfg.BeforeConnect)
		}
	})
}

// Stdlib returns a *sql.DB object that is connected to the same db,
// for use with libraries that expect a *sql.DB.
func (db *Database) Stdlib() *sql.DB {
	// If this is a noop database, return a dummy *sql.DB that returns errors for all operations.
	if db.noopDB {
		registerNoopDriverOnce.Do(func() {
			sql.Register(noopDriverName, noopDriver{})
		})

		return sql.OpenDB(noopConnector{})
	}

	db.init()

	var openErr error
	db.stdlibOnce.Do(func() {
		c, err := registerStdlibDriver(db.mgr).(driver.DriverContext).OpenConnector(db.connStr)
		if err == nil {
			db.stdlib = sql.OpenDB(c)

			// Set the pool size based on the config.
			cfg := db.pool.Config()
			maxConns := int(cfg.MaxConns)
			db.stdlib.SetMaxOpenConns(maxConns)
			db.stdlib.SetConnMaxIdleTime(cfg.MaxConnIdleTime)
			db.stdlib.SetMaxIdleConns(maxConns)
		}
		openErr = err
	})
	if openErr != nil {
		// This should never happen as (*stdlib.Driver).OpenConnector is hard-coded to never return nil.
		// Guard it with a panic so we detect it as early as possible in case this changes.
		panic("sqldb: stdlib.OpenConnector failed: " + openErr.Error())
	}
	return db.stdlib
}

func (db *Database) shutdown() {
	if db.pool != nil {
		db.pool.Close()
	}
	if db.stdlib != nil {
		_ = db.stdlib.Close()
	}
}

// dbConf computes a suitable pgxpool config given a database config.
// If dbNameOverride is provided, it overrides the database name used when connecting,
// for testing purposes.
func dbConf(srv *config.SQLServer, db *config.SQLDatabase, dbNameOverride string) (*pgxpool.Config, error) {
	dbName := dbNameOverride
	if dbName == "" {
		dbName = db.DatabaseName
	}
	uri := fmt.Sprintf("user=%s dbname=%s", db.User, dbName)

	// The password stays in the connection string, as apps read it back with
	// ConnString to open connections of their own. It is quoted, and left out
	// when empty: an unquoted empty one ("password= dbname=x") would take the
	// next setting as its value, as keyword/value strings allow spaces after
	// the "=".
	if db.Password != "" {
		uri += " password=" + quoteConnValue(db.Password)
	}

	// Handle different ways of expressing the host
	if strings.HasPrefix(srv.Host, "/") {
		uri += " host=" + srv.Host // unix socket
	} else if host, port, err := net.SplitHostPort(srv.Host); err == nil {
		uri += fmt.Sprintf(" host=%s port=%s", host, port) // host:port
	} else {
		uri += " host=" + srv.Host // hostname
	}

	switch {
	case srv.ServerCACert != "":
		uri += " sslmode=verify-ca"
	case db.AuthMethod == config.SQLAuthGCPIAM:
		// Never fall back to plaintext: the token is a credential to more than
		// this database.
		uri += " sslmode=require"
	default:
		uri += " sslmode=prefer"
	}

	cfg, err := pgxpool.ParseConfig(uri)
	if err != nil {
		return nil, fmt.Errorf("invalid database uri: %v", err)
	}

	// Set the socket level settings, if any, before the pool opens connections.
	if dialer := newDialer(srv); dialer != nil {
		cfg.ConnConfig.DialFunc = dialer.DialContext
	}

	// Set the pool size based on the config.
	cfg.MaxConns = 30
	if n := db.MaxConnections; n > 0 {
		cfg.MaxConns = int32(n)
	}

	// Spread out connection retirement so connections opened together,
	// such as after a deploy, don't all reconnect at the same moment.
	cfg.MaxConnLifetimeJitter = 10 * time.Minute

	// If we have a server CA, set it in the TLS config.
	if srv.ServerCACert != "" {
		caCertPool := x509.NewCertPool()
		if !caCertPool.AppendCertsFromPEM([]byte(srv.ServerCACert)) {
			return nil, fmt.Errorf("invalid server ca cert")
		}
		cfg.ConnConfig.TLSConfig.RootCAs = caCertPool
		cfg.ConnConfig.TLSConfig.ClientCAs = caCertPool
	}

	// If we have a client cert, set it in the TLS config.
	if srv.ClientCert != "" {
		cert, err := tls.X509KeyPair([]byte(srv.ClientCert), []byte(srv.ClientKey))
		if err != nil {
			return nil, fmt.Errorf("parse client cert: %v", err)
		}
		cfg.ConnConfig.TLSConfig.Certificates = []tls.Certificate{cert}
	}

	switch db.AuthMethod {
	case config.SQLAuthPassword:
	case config.SQLAuthGCPIAM:
		cfg.BeforeConnect = gcpIAMBeforeConnect
	default:
		return nil, fmt.Errorf("unknown auth method %q", db.AuthMethod)
	}

	return cfg, nil
}

// quoteConnValue quotes s as a value in a keyword/value connection string,
// escaping the backslashes and single quotes in it.
func quoteConnValue(s string) string {
	s = strings.ReplaceAll(s, `\`, `\\`)
	s = strings.ReplaceAll(s, `'`, `\'`)
	return "'" + s + "'"
}

// Exec executes a query without returning any rows.
// The args are for any placeholder parameters in the query.
//
// See (*database/sql.DB).ExecContext() for additional documentation.
func (db *Database) Exec(ctx context.Context, query string, args ...interface{}) (ExecResult, error) {
	if db.noopDB {
		return nil, errNoopDB
	}

	db.init()

	var (
		startEventID model.TraceEventID
		eventParams  trace2.EventParams
	)

	curr := db.mgr.rt.Current()
	if curr.Req != nil && curr.Trace != nil {
		eventParams = trace2.EventParams{
			TraceID: curr.Req.TraceID,
			SpanID:  curr.Req.SpanID,
			Goid:    curr.Goctr,
			DefLoc:  0,
		}
		startEventID = curr.Trace.DBQueryStart(trace2.DBQueryStartParams{
			EventParams: eventParams,
			Query:       query,
			TxStartID:   0,
			Stack:       stack.Build(4),
		})
	}

	res, err := db.pool.Exec(markTraced(ctx), query, args...)
	err = convertErr(err)

	if curr.Trace != nil {
		curr.Trace.DBQueryEnd(eventParams, startEventID, err)
	}

	return res, err
}

// Query executes a query that returns rows, typically a SELECT.
// The args are for any placeholder parameters in the query.
//
// See (*database/sql.DB).QueryContext() for additional documentation.
func (db *Database) Query(ctx context.Context, query string, args ...interface{}) (*Rows, error) {
	if db.noopDB {
		return nil, errNoopDB
	}

	db.init()

	var (
		startEventID model.TraceEventID
		eventParams  trace2.EventParams
	)

	curr := db.mgr.rt.Current()
	if curr.Req != nil && curr.Trace != nil {
		eventParams = trace2.EventParams{
			TraceID: curr.Req.TraceID,
			SpanID:  curr.Req.SpanID,
			Goid:    curr.Goctr,
			DefLoc:  0,
		}
		startEventID = curr.Trace.DBQueryStart(trace2.DBQueryStartParams{
			EventParams: eventParams,
			Query:       query,
			Stack:       stack.Build(4),
		})
	}

	rows, err := db.pool.Query(markTraced(ctx), query, args...)
	err = convertErr(err)

	if curr.Trace != nil {
		curr.Trace.DBQueryEnd(eventParams, startEventID, err)
	}

	if err != nil {
		return nil, err
	}
	return &Rows{std: rows}, nil
}

// QueryRow executes a query that is expected to return at most one row.
//
// See (*database/sql.DB).QueryRowContext() for additional documentation.
func (db *Database) QueryRow(ctx context.Context, query string, args ...interface{}) *Row {
	if db.noopDB {
		return &Row{err: errNoopDB}
	}

	db.init()

	var (
		startEventID model.TraceEventID
		eventParams  trace2.EventParams
	)

	curr := db.mgr.rt.Current()
	if curr.Req != nil && curr.Trace != nil {
		eventParams = trace2.EventParams{
			TraceID: curr.Req.TraceID,
			SpanID:  curr.Req.SpanID,
			Goid:    curr.Goctr,
			DefLoc:  0,
		}
		startEventID = curr.Trace.DBQueryStart(trace2.DBQueryStartParams{
			EventParams: eventParams,
			Query:       query,
			Stack:       stack.Build(4),
		})
	}

	rows, err := db.pool.Query(markTraced(ctx), query, args...)
	err = convertErr(err)
	r := &Row{rows: rows, err: err}

	if curr.Trace != nil {
		curr.Trace.DBQueryEnd(eventParams, startEventID, err)
	}

	return r
}

// Begin opens a new database transaction.
//
// See (*database/sql.DB).Begin() for additional documentation.
func (db *Database) Begin(ctx context.Context) (*Tx, error) {
	if db.noopDB {
		return nil, errNoopDB
	}

	db.init()
	tx, err := db.pool.Begin(markTraced(ctx))
	err = convertErr(err)
	if err != nil {
		return nil, err
	}

	var startID model.TraceEventID
	curr := db.mgr.rt.Current()
	if curr.Req != nil && curr.Trace != nil {
		startID = curr.Trace.DBTransactionStart(trace2.EventParams{
			TraceID: curr.Req.TraceID,
			SpanID:  curr.Req.SpanID,
			Goid:    curr.Goctr,
		}, stack.Build(4))
	}

	return &Tx{mgr: db.mgr, std: tx, startID: startID}, nil
}

// Driver returns the underlying database driver for this database connection pool.
//
//	var db = sqldb.Driver[*pgxpool.Pool](sqldb.Named("mydatabase"))
//
// This is defined as a generic function to allow compile-time type checking
// that the Encore application is expecting a driver that is supported.
//
// At some point in the future where Encore adds support for a different database driver
// this will be made with backwards compatibility in mind, providing ample notice and
// time to migrate in an opt-in fashion.
func Driver[T SupportedDrivers](db *Database) T {
	db.init()
	if db.noopDB {
		var zero T
		return zero
	}

	return any(db.pool).(T)
}

// SupportedDrivers is a type list of all supported database drivers.
// Currently only [*pgxpool.Pool] is supported.
type SupportedDrivers interface {
	*pgxpool.Pool
}

// DriverConn provides access to the underlying driver connection given a stdlib
// *sql.Conn connection. The driverConn must not be used outside of f, and conn
// must be a *sql.Conn originating from sqldb.Database or this function panics.
//
//	conn, _ := db.Stdlib().Conn(ctx) // Checkout a connection from the pool
//	sqldb.DriverConn(conn, func(driverConn *pgx.Conn) error) error {
//	  // do stuff with *pgx.Conn
//	}
//
// This is defined as a generic function to allow compile-time type checking
// that the Encore application is expecting a driver that is supported.
//
// At some point in the future where Encore adds support for a different
// database driver this will be made with backwards compatibility in mind,
// providing ample notice and time to migrate in an opt-in fashion.
func DriverConn[T SupportedDriverConns](conn *sql.Conn, f func(driverConn T) error) error {
	return conn.Raw(func(c any) error {
		switch c := c.(type) {
		case wrappedConn:
			parentConn := c.parent
			rawConn := (parentConn).(*stdlibdriver.Conn).Conn()
			return f(rawConn)
		case noopConn:
			return errNoopDB
		default:
			panic(fmt.Sprintf("sqldb.DriverConn: unsupported connection type %T", c))
		}
	})
}

// SupportedDriverConns is a type list of all supported database drivers
// connections. Currently only [*pgx.Conn] is supported.
type SupportedDriverConns interface {
	*pgx.Conn
}
