package redis

import (
	"context"
	"errors"
	"fmt"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// target is where a command runs: on a connection from the database's pool,
// or on one taken out of it.
type target struct {
	db   *Database
	conn *Conn
	// access is what the handle the command was made from may do, which
	// decides the client it runs on. Unset, it reads and writes.
	access sdkcore.RedisAccess
}

func (t target) database() *Database {
	if t.conn != nil {
		return t.conn.db
	}
	return t.db
}

// open returns the client a command runs on and the database's key prefix.
// A connection keeps those it was acquired with, so it stays with the test
// whose context acquired it, whatever context its commands are given.
func (t target) open(ctx context.Context) (*sdkcore.RedisClient, string, error) {
	if t.conn != nil {
		return t.conn.client, t.conn.prefix, nil
	}
	return t.db.open(ctx, t.access)
}

// run runs c, returning Redis's reply.
func (t target) run(ctx context.Context, c *command) Reply {
	if c.err != nil {
		return errReply(c.err)
	}
	client, _, err := t.open(ctx)
	if err != nil {
		return errReply(err)
	}
	parent := sdkcore.SpanParent(ctx)
	var out []byte
	if t.conn != nil {
		out, err = t.conn.c.Execute(parent, c.encode(nil))
	} else {
		out, err = client.Execute(ctx, parent, c.encode(nil))
	}
	if err != nil {
		return errReply(commandErr(err))
	}
	v, err := decodeReply(out)
	if err != nil {
		return errReply(err)
	}
	return Reply{v: v}
}

// runAll runs cmds in one round trip — as a transaction, if atomic — and
// returns each one's reply, and the first of their errors. Commands the
// server rejects fail alone.
func (t target) runAll(ctx context.Context, cmds []*command, atomic bool) ([]Reply, error) {
	for _, c := range cmds {
		if c.err != nil {
			return nil, c.err
		}
	}
	if len(cmds) == 0 {
		return nil, nil
	}
	client, _, err := t.open(ctx)
	if err != nil {
		return nil, err
	}
	parent := sdkcore.SpanParent(ctx)
	var out []byte
	if t.conn != nil {
		out, err = t.conn.c.ExecuteEach(parent, encodeBatch(cmds), atomic)
	} else {
		out, err = client.ExecuteEach(parent, encodeBatch(cmds), atomic)
	}
	if err != nil {
		return nil, commandErr(err)
	}
	v, err := decodeReply(out)
	if err != nil {
		return nil, err
	}
	items, ok := v.([]any)
	if !ok || len(items) != len(cmds) {
		return nil, fmt.Errorf("redis: expected %d batch replies, got %s", len(cmds), kindOf(v))
	}
	replies := make([]Reply, len(items))
	var first error
	for i, item := range items {
		replies[i] = Reply{v: item}
		if err := replies[i].Err(); err != nil && first == nil {
			first = err
		}
	}
	return replies, first
}

// commandErr is the error a command failed with, as this package reports it.
func commandErr(err error) error {
	var reply sdkcore.RedisErrorReply
	if errors.As(err, &reply) {
		return &ServerError{Message: string(reply)}
	}
	var refused sdkcore.RedisRefused
	if errors.As(err, &refused) {
		return fmt.Errorf("%w: %s", ErrRefused, string(refused))
	}
	return err
}

// queue is the commands queued on a pipeline or a transaction.
type queue struct {
	cmds []*command
}

func (q *queue) push(c *command) { q.cmds = append(q.cmds, c) }

// take empties the queue, returning what it held.
func (q *queue) take() []*command {
	cmds := q.cmds
	q.cmds = nil
	return cmds
}

// Pipeline batches commands to send in a single round trip, created by
// [Database.Pipeline]. Pipelines are not atomic. Queue commands through its
// command groups (for example, pipe.String.Get).
type Pipeline struct {
	Queues

	t target
	q queue
}

func newPipeline(t target) *Pipeline {
	p := &Pipeline{t: t}
	p.Queues = newQueues(&p.q)
	return p
}

// Len returns the number of queued commands.
func (p *Pipeline) Len() int { return len(p.q.cmds) }

// Script prepares a call to script s to queue on this pipeline.
// Finish by calling [QueuedInvocation.Queue].
func (p *Pipeline) Script(s *Script) *QueuedInvocation {
	return &QueuedInvocation{q: &p.q, script: s}
}

// Exec sends all queued commands and returns their replies in order.
// Each reply carries its own error if that command failed; Exec returns the
// first command error or any error that prevented sending the batch.
// The pipeline is cleared after Exec returns.
func (p *Pipeline) Exec(ctx context.Context) ([]Reply, error) {
	return p.t.runAll(ctx, p.q.take(), false)
}

// Transaction batches commands into an atomic Redis transaction (MULTI/EXEC),
// created by [Database.Transaction]. Queue commands through its command groups.
type Transaction struct {
	Queues

	t target
	q queue
}

func newTransaction(t target) *Transaction {
	tx := &Transaction{t: t}
	tx.Queues = newQueues(&tx.q)
	return tx
}

// Len returns the number of queued commands.
func (tx *Transaction) Len() int { return len(tx.q.cmds) }

// Script prepares a call to script s to queue in this transaction.
// Finish by calling [QueuedInvocation.Queue].
func (tx *Transaction) Script(s *Script) *QueuedInvocation {
	return &QueuedInvocation{q: &tx.q, script: s}
}

// Exec runs all queued commands in a single transaction and returns their
// replies in order, as in [Pipeline.Exec]. A command rejected by Redis at
// runtime does not abort the remaining commands, as Redis does not support
// rollback.
func (tx *Transaction) Exec(ctx context.Context) ([]Reply, error) {
	return tx.t.runAll(ctx, tx.q.take(), true)
}

// Discard clears all queued commands without sending them.
func (tx *Transaction) Discard() { tx.q.take() }

// WatchedTransaction is a transaction on a [Conn], created by
// [Conn.Transaction], that aborts if any key watched by the connection changes
// before execution.
type WatchedTransaction struct {
	Queues

	conn *Conn
	q    queue
}

// Len returns the number of queued commands.
func (tx *WatchedTransaction) Len() int { return len(tx.q.cmds) }

// Script prepares a call to script s to queue in this transaction.
// Finish by calling [QueuedInvocation.Queue].
func (tx *WatchedTransaction) Script(s *Script) *QueuedInvocation {
	return &QueuedInvocation{q: &tx.q, script: s}
}

// Exec runs all queued commands as a transaction and returns their replies as
// in [Transaction.Exec]. If a watched key changed before execution, none of
// the commands run and Exec returns [ErrAborted]. In either case, all watched
// keys on the connection are cleared afterward.
func (tx *WatchedTransaction) Exec(ctx context.Context) ([]Reply, error) {
	cmds := tx.q.take()
	// No commands, or one that cannot be encoded, send nothing: no EXEC
	// forgets the watched keys, so UNWATCH does.
	for _, c := range cmds {
		if c.err != nil {
			return nil, errors.Join(c.err, tx.conn.Unwatch(ctx))
		}
	}
	if len(cmds) == 0 {
		return nil, tx.conn.Unwatch(ctx)
	}
	return target{conn: tx.conn}.runAll(ctx, cmds, true)
}

// Conn is a dedicated connection checked out from a database's connection pool
// via [Database.Acquire]. Commands executed through its command groups run
// sequentially on this connection. Call [Conn.Close] to return it to the pool.
type Conn struct {
	Commands

	db *Database
	c  *sdkcore.RedisConn
	// client and prefix are the database's as the context that acquired the
	// connection had it: its test's, under test.
	client *sdkcore.RedisClient
	prefix string
}

func acquire(ctx context.Context, db *Database) (*Conn, error) {
	client, prefix, err := db.openClient(ctx)
	if err != nil {
		return nil, err
	}
	c, err := client.Acquire(sdkcore.SpanParent(ctx))
	if err != nil {
		return nil, fmt.Errorf("redis: %w", err)
	}
	conn := &Conn{db: db, c: c, client: client, prefix: prefix}
	conn.Commands = newCommands(target{conn: conn})
	return conn, nil
}

// Close returns the connection to its pool, unwatching any watched keys first.
func (c *Conn) Close() error {
	if c.c != nil {
		c.c.Free()
		c.c = nil
	}
	return nil
}

// Watch marks keys to be watched for modifications before the next
// [Conn.Transaction]. If any watched key changes, the transaction aborts with
// [ErrAborted].
func (c *Conn) Watch(ctx context.Context, keys ...string) error {
	return commandErr(c.c.Watch(sdkcore.SpanParent(ctx), encodeList(keys)))
}

// Unwatch clears all watched keys on this connection.
func (c *Conn) Unwatch(ctx context.Context) error {
	return commandErr(c.c.Unwatch(sdkcore.SpanParent(ctx)))
}

// Transaction creates a watched transaction on this connection.
func (c *Conn) Transaction() *WatchedTransaction {
	tx := &WatchedTransaction{conn: c}
	tx.Queues = newQueues(&tx.q)
	return tx
}

// Pipeline creates a command pipeline on this connection.
func (c *Conn) Pipeline() *Pipeline {
	return newPipeline(target{conn: c})
}

// Script prepares a script invocation on this connection.
func (c *Conn) Script(s *Script) *Invocation {
	return &Invocation{t: target{conn: c}, script: s}
}

// watchAttempts is how many times a key may change under [Database.Watch]
// before it gives up: more is not contention another attempt will get past.
const watchAttempts = 64

func watch(ctx context.Context, db *Database, keys []string, body func(ctx context.Context, conn *Conn, tx *WatchedTransaction) error) error {
	conn, err := acquire(ctx, db)
	if err != nil {
		return err
	}
	defer conn.Close()
	for range watchAttempts {
		if err := conn.Watch(ctx, keys...); err != nil {
			return err
		}
		tx := conn.Transaction()
		if err := body(ctx, conn, tx); err != nil {
			return err
		}
		_, err := tx.Exec(ctx)
		if errors.Is(err, ErrAborted) {
			continue
		}
		return err
	}
	return fmt.Errorf("redis: watched keys changed too many times (gave up after %d attempts): %w", watchAttempts, ErrAborted)
}
