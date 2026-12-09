// Package redis provides access to Redis databases in Encore applications.
// Declare a database as a package-level variable; its connection pool is
// created on first use and reused for subsequent calls.
//
//	var Sessions = redis.NewDatabase("sessions", redis.DatabaseConfig{})
//
//	func touch(ctx context.Context, user string) (string, error) {
//		if _, err := Sessions.String.Incr(ctx, "visits:"+user, 1); err != nil {
//			return "", err
//		}
//		return Sessions.String.Get(ctx, "name:"+user).Text()
//	}
//
// Each database is a standalone resource with no cluster or keyspace
// declarations required; pass keys directly to commands.
//
// # Commands
//
// Commands are grouped by data type on fields of [Database]: String, Hash,
// List, Set, SortedSet, Stream, Geo, Bitmap, HyperLogLog, Pubsub, and Generic
// for commands that operate on any key (see [Commands]). Within each group,
// methods are named after the Redis command they run (Get, Hset, Zadd, Xadd),
// with distinct names for variants (SetEx, ZrangeWithscores).
//
// Commands with a single fixed reply type return it directly (for example,
// Strlen returns int64 and Sismember returns bool). Commands whose reply can be
// interpreted in multiple ways return a [Reply] with typed accessors:
//
//	name, err := Sessions.String.Get(ctx, "name:1").Text()
//	visits, err := Sessions.String.Get(ctx, "visits:1").Int64()
//	fields, err := Sessions.Hash.Hgetall(ctx, "user:1").TextMap()
//
// Reading a missing key returns [ErrNil].
//
// Call each command directly on its database group field (for example,
// Sessions.String.Get) so Encore's static analysis can determine which
// permissions the service needs. Storing or passing a command group field by
// itself is a compile error; pass a handle from [Database.Write],
// [Database.Read], or [Database.ReadPrimary] instead.
//
// Blocking commands (such as List.Blpop, SortedSet.Bzpopmin, and
// Stream.XreadBlock) run on dedicated connections so they do not block other
// calls. A timeout returns a nil reply; if ctx is canceled first, the call
// returns ctx.Err(). Blocking commands cannot be queued or run on a [Conn].
//
// # Arbitrary Commands
//
// [Database.Command] invokes Redis commands not covered by the typed command
// groups, marking key arguments with Key:
//
//	freq, err := Sessions.Command("OBJECT").Arg("FREQ").Key("hot").Invoke(ctx).Int64()
//
// The command name must be a string literal so Encore can grant the required
// access. Before sending the command, the runtime validates it against Redis's
// command table: key arguments must be passed via Key, and commands that affect
// other databases, alter shared connection state, or have dedicated APIs
// (MULTI, SUBSCRIBE, EVAL, SCAN, FLUSHALL, etc.) fail with an error wrapping
// [ErrRefused]. Read-only handles only allow commands that Redis classifies as
// read-only.
//
// # Handles
//
// A *Database cannot be passed around as a value. To pass a database to helper
// or library code, create a scoped handle with [Database.Write],
// [Database.Read], or [Database.ReadPrimary]:
//
//	// Library code accepts a handle and is restricted to its permissions.
//	func nameOf(ctx context.Context, db redis.ReadOnlyDatabaseRef, user string) (string, error) {
//		return db.String.Get(ctx, "name:"+user).Text()
//	}
//
//	func greet(ctx context.Context, user string) (string, error) {
//		return nameOf(ctx, Sessions.Read(), user)
//	}
//
// # Keys
//
// Every key is transparently stored under a database-specific prefix so
// databases sharing a Redis server remain isolated. The prefix is added to
// outgoing key arguments and stripped from returned keys automatically. Keep
// two caveats in mind:
//
//   - A [Script] must receive every key it accesses through KEYS (not ARGV or
//     hardcoded names), because only KEYS receive the database prefix.
//   - [Database.ConnectionString] connects directly without the prefix, so an
//     external client will not see keys written through this package under the
//     same names.
package redis

//go:generate go run ./internal/gencommands

import (
	"context"
	"errors"
	"fmt"
	"sync"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testscope"
)

// DatabaseConfig configures a Redis database. Encore reads it from the
// declaration at build time, so all fields must be constants.
type DatabaseConfig struct {
	// Persistent retains data across restarts and disables eviction.
	// When false, the database behaves as a cache whose entries may be lost or evicted.
	Persistent bool

	// Tags classify the database for policies using key-value pairs such as
	// {"data": "pci"}. Keys and values may contain lowercase letters, digits, "_",
	// and "-", up to 63 characters, and keys must start with a letter. Keys
	// starting with "encore" are reserved for Encore. A database may have at most
	// 32 tags. Encore reads tags from source code, so the map must be a literal of
	// string literals; tags are not visible to the running application.
	Tags map[string]string
}

// NewDatabase declares a new Redis database.
//
// Encore uses static analysis to identify databases and their configuration,
// so the name and configuration must be constants and NewDatabase must be
// called in a package-level variable declaration.
//
// The database name must be unique within the Encore application and use
// kebab-case (lowercase alphanumeric characters separated by hyphens). Do not
// rename a database after deployment, as doing so creates a new database.
func NewDatabase(name string, cfg DatabaseConfig) *Database {
	return newDatabase(name)
}

// Named returns a handle to an existing Redis database by name. To declare a
// new database, use [NewDatabase] instead.
//
// The name must be a string literal for static analysis. Configuration is
// defined at the [NewDatabase] declaration.
func Named(name string) *Database {
	return newDatabase(name)
}

func newDatabase(name string) *Database {
	db := &Database{name: name}
	db.Commands = newCommands(target{db: db})
	return db
}

// Database represents a Redis database backed by a lazily initialized
// connection pool. Invoke commands through its command group fields
// (for example, DB.String.Get or DB.Hash.Hset).
type Database struct {
	Commands

	name string

	mu     sync.Mutex
	client *sdkcore.RedisClient
	// prefix is the key prefix of the client's database, set with it.
	prefix string
}

// Write returns a read-write handle to the database.
func (db *Database) Write() DatabaseRef {
	return DatabaseRef{Commands: db.Commands, db: db}
}

// Read returns a read-only handle to the database. It reads from a read
// replica when one is configured, and otherwise from the primary server. Write
// commands are refused before being sent. To always read from the primary
// server, use [Database.ReadPrimary].
func (db *Database) Read() ReadOnlyDatabaseRef {
	return db.reader(sdkcore.RedisRead)
}

// ReadPrimary returns a read-only handle to the database that always reads
// from the primary server, even when read replicas are available. Write
// commands are refused before being sent.
func (db *Database) ReadPrimary() ReadOnlyDatabaseRef {
	return db.reader(sdkcore.RedisReadPrimary)
}

func (db *Database) reader(access sdkcore.RedisAccess) ReadOnlyDatabaseRef {
	t := target{db: db, access: access}
	return ReadOnlyDatabaseRef{ReadCommands: newReadCommands(t), t: t}
}

// Pipeline creates a batch of commands to send in a single round trip.
// A pipeline is not atomic: commands from other clients may interleave, and a
// failed command does not stop the remaining commands.
//
//	pipe := Sessions.Pipeline()
//	pipe.String.Get("name:1")
//	pipe.String.Get("name:2")
//	replies, err := pipe.Exec(ctx)
func (db *Database) Pipeline() *Pipeline {
	return newPipeline(target{db: db})
}

// Transaction creates a Redis transaction (MULTI/EXEC) whose queued commands
// execute atomically without interleaving commands from other clients.
//
// Nothing is sent until [Transaction.Exec] is called, so a transaction is never
// held open while application code waits.
//
//	tx := Ledger.Transaction()
//	tx.String.Incr("hits", 1)
//	tx.Hash.Hset("user:1", "seen", now)
//	replies, err := tx.Exec(ctx)
func (db *Database) Transaction() *Transaction {
	return newTransaction(target{db: db})
}

// Acquire checks out a dedicated connection from the pool for operations that
// must share a single connection, such as watching keys before a transaction.
// Call [Conn.Close] to return the connection to the pool.
func (db *Database) Acquire(ctx context.Context) (*Conn, error) {
	return acquire(ctx, db)
}

// Watch runs body as an optimistic transaction on keys. Within body, read
// current values through conn and queue mutations on tx. The transaction runs
// only if none of keys changed in the meantime; if any key changed, body is
// retried automatically.
//
//	err := Ledger.Watch(ctx, []string{"balance"}, func(ctx context.Context, conn *redis.Conn, tx *redis.WatchedTransaction) error {
//		balance, err := conn.String.Get(ctx, "balance").Int64()
//		if err != nil {
//			return err
//		}
//		tx.String.Set("balance", balance-10)
//		return nil
//	})
func (db *Database) Watch(ctx context.Context, keys []string, body func(ctx context.Context, conn *Conn, tx *WatchedTransaction) error) error {
	return watch(ctx, db, keys, body)
}

// Script prepares an invocation of Lua script s. Add keys and arguments, then
// call [Invocation.Invoke].
func (db *Database) Script(s *Script) *Invocation {
	return &Invocation{t: target{db: db}, script: s}
}

// ConnectionString returns a connection string for connecting to this database
// with an external Redis client.
//
// The connection bypasses Encore's key prefix (see the package documentation),
// so keys written by an external client will not match keys written through
// this package.
//
// Because ConnectionString takes no context, in tests it resolves to the active
// test's database instance when called from the test goroutine or a goroutine
// started by the test (see encoretest).
func (db *Database) ConnectionString() (string, error) {
	client, _, err := db.openClient(context.Background())
	if err != nil {
		return "", err
	}
	return client.ConnectionURL()
}

// open returns the client a call made with ctx through a handle with access
// runs on, opening it the first time, and the prefix its keys are stored
// under. In a test it is one of the test's own instance (see encoretest).
func (db *Database) open(ctx context.Context, access sdkcore.RedisAccess) (*sdkcore.RedisClient, string, error) {
	client, prefix, err := db.openClient(ctx)
	if err != nil {
		return nil, "", err
	}
	if client, err = client.WithAccess(access); err != nil {
		return nil, "", fmt.Errorf("redis: database %s: %w", db.name, err)
	}
	return client, prefix, nil
}

// openClient returns the database's own client for a call made with ctx,
// which reads and writes: see open.
func (db *Database) openClient(ctx context.Context) (*sdkcore.RedisClient, string, error) {
	s, err := testscope.Lookup(ctx)
	if err == nil && s != nil {
		var client *sdkcore.RedisClient
		var prefix string
		if client, prefix, err = s.Redis(db.name); err == nil {
			return client, prefix, nil
		}
	}
	if err != nil {
		return nil, "", fmt.Errorf("redis: database %s: %w", db.name, err)
	}
	db.mu.Lock()
	defer db.mu.Unlock()
	if db.client != nil {
		return db.client, db.prefix, nil
	}
	client, err := sdkcore.OpenRedis(db.name)
	if err != nil {
		return nil, "", fmt.Errorf("redis: database %s: %w", db.name, err)
	}
	db.prefix = client.KeyPrefix()
	db.client = client
	return client, db.prefix, nil
}

// DatabaseRef is a read-write handle to a [Database] created by
// [Database.Write]. Unlike *Database, a DatabaseRef can be passed freely to
// other code.
type DatabaseRef struct {
	Commands

	db *Database
}

// Pipeline creates a command pipeline. See [Database.Pipeline].
func (r DatabaseRef) Pipeline() *Pipeline { return r.db.Pipeline() }

// Transaction creates a transaction. See [Database.Transaction].
func (r DatabaseRef) Transaction() *Transaction { return r.db.Transaction() }

// Acquire checks out a dedicated connection. See [Database.Acquire].
func (r DatabaseRef) Acquire(ctx context.Context) (*Conn, error) { return r.db.Acquire(ctx) }

// Watch runs an optimistic transaction on keys. See [Database.Watch].
func (r DatabaseRef) Watch(ctx context.Context, keys []string, body func(ctx context.Context, conn *Conn, tx *WatchedTransaction) error) error {
	return r.db.Watch(ctx, keys, body)
}

// Script prepares a script invocation. See [Database.Script].
func (r DatabaseRef) Script(s *Script) *Invocation { return r.db.Script(s) }

// ConnectionString returns a connection string for this database. See [Database.ConnectionString].
func (r DatabaseRef) ConnectionString() (string, error) { return r.db.ConnectionString() }

// ReadOnlyDatabaseRef is a read-only handle to a [Database] created by
// [Database.Read] or [Database.ReadPrimary]. Unlike *Database, a
// ReadOnlyDatabaseRef can be passed freely to other code.
//
// Its command groups expose only read commands.
type ReadOnlyDatabaseRef struct {
	ReadCommands

	// t is where its commands run: the database, through the client for its
	// access.
	t target
}

// Script prepares an invocation of a read-only script created with
// [NewReadOnlyScript].
func (r ReadOnlyDatabaseRef) Script(s *Script) *Invocation {
	return &Invocation{t: r.t, script: s, readOnly: true}
}

// ErrNil is returned when reading a nil reply, such as for a missing key,
// field, or member.
var ErrNil = errors.New("redis: nil")

// ErrAborted is returned when a [WatchedTransaction] is aborted because a
// watched key changed before execution.
var ErrAborted = sdkcore.ErrRedisAborted

// ErrRefused is wrapped by errors when the runtime refuses to send a command,
// such as a disallowed command passed to [Database.Command] or a blocking
// command used inside a pipeline, transaction, or [Conn]. The error message
// explains why the command was refused.
var ErrRefused = errors.New("redis: command refused")

// ServerError represents an error returned by the Redis server.
type ServerError struct {
	// Message is the error message returned by Redis, such as
	// "WRONGTYPE Operation against a key holding the wrong kind of value".
	Message string
}

func (e *ServerError) Error() string { return "redis: " + e.Message }

// Code returns the Redis error code (the first word of Message, such as
// "WRONGTYPE").
func (e *ServerError) Code() string {
	for i, c := range e.Message {
		if c == ' ' {
			return e.Message[:i]
		}
	}
	return e.Message
}
