package redis

import "context"

// rawCommand is the command an app names itself: the core checks it against
// Redis's command table before it sends it.
func rawCommand(name string, readOnly bool) *command {
	c := cmd("", name, !readOnly)
	c.raw = true
	c.readOnly = readOnly
	return c
}

// CommandInvocation builds an arbitrary Redis command created by
// [Database.Command]. Add arguments in order using [CommandInvocation.Key] and
// [CommandInvocation.Arg], then execute it with [CommandInvocation.Invoke].
type CommandInvocation struct {
	t target
	c *command
}

// Key appends a key argument, which receives the database's key prefix.
func (i *CommandInvocation) Key(key string) *CommandInvocation {
	i.c.key(key)
	return i
}

// Arg appends a non-key argument, sent without modification.
func (i *CommandInvocation) Arg(arg any) *CommandInvocation {
	i.c.arg(arg)
	return i
}

// Invoke executes the command and returns Redis's reply (with the database key
// prefix stripped from keys returned by pop and stream commands). If the
// runtime refuses the command, the reply contains an error wrapping [ErrRefused].
func (i *CommandInvocation) Invoke(ctx context.Context) Reply {
	return i.t.run(ctx, i.c)
}

// QueuedCommandInvocation builds an arbitrary Redis command to queue on a
// pipeline or transaction.
type QueuedCommandInvocation struct {
	q *queue
	c *command
}

// Key appends a key argument, which receives the database's key prefix.
func (i *QueuedCommandInvocation) Key(key string) *QueuedCommandInvocation {
	i.c.key(key)
	return i
}

// Arg appends a non-key argument, sent without modification.
func (i *QueuedCommandInvocation) Arg(arg any) *QueuedCommandInvocation {
	i.c.arg(arg)
	return i
}

// Queue appends the command to the pipeline or transaction. Blocking commands
// cannot be queued and cause Exec to fail with an error wrapping [ErrRefused].
func (i *QueuedCommandInvocation) Queue() { i.q.push(i.c) }

// Command prepares an arbitrary Redis command by name (such as "OBJECT") when
// it is not covered by the typed command groups. The name must be a string
// literal. Add arguments in order, marking keys with Key, then call Invoke:
//
//	freq, err := DB.Command("OBJECT").Arg("FREQ").Key("hot").Invoke(ctx).Int64()
//
// Encore inspects the command name to grant the required access. Before sending
// the command, the runtime validates it against Redis's command table and
// returns an error wrapping [ErrRefused] if a key argument was not passed with
// Key, or if the command affects other databases, modifies shared connection
// state, or has a dedicated API (MULTI, SUBSCRIBE, EVAL, SCAN, FLUSHALL, etc.).
// Unknown commands (such as Redis module commands) are sent with the keys as
// marked.
func (db *Database) Command(name string) *CommandInvocation {
	return &CommandInvocation{t: target{db: db}, c: rawCommand(name, false)}
}

// Command prepares an arbitrary Redis command. See [Database.Command].
func (r DatabaseRef) Command(name string) *CommandInvocation { return r.db.Command(name) }

// Command prepares an arbitrary read-only Redis command. See [Database.Command].
// Commands that Redis does not classify as read-only are refused with [ErrRefused].
func (r ReadOnlyDatabaseRef) Command(name string) *CommandInvocation {
	return &CommandInvocation{t: r.t, c: rawCommand(name, true)}
}

// Command prepares an arbitrary Redis command on this connection. See
// [Database.Command]. Blocking commands are refused on a [Conn].
func (c *Conn) Command(name string) *CommandInvocation {
	return &CommandInvocation{t: target{conn: c}, c: rawCommand(name, false)}
}

// Command prepares an arbitrary Redis command to queue on this pipeline. See
// [Database.Command]. Finish by calling [QueuedCommandInvocation.Queue].
func (p *Pipeline) Command(name string) *QueuedCommandInvocation {
	return &QueuedCommandInvocation{q: &p.q, c: rawCommand(name, false)}
}

// Command prepares an arbitrary Redis command to queue in this transaction.
// See [Pipeline.Command].
func (tx *Transaction) Command(name string) *QueuedCommandInvocation {
	return &QueuedCommandInvocation{q: &tx.q, c: rawCommand(name, false)}
}

// Command prepares an arbitrary Redis command to queue in this watched
// transaction. See [Pipeline.Command].
func (tx *WatchedTransaction) Command(name string) *QueuedCommandInvocation {
	return &QueuedCommandInvocation{q: &tx.q, c: rawCommand(name, false)}
}
