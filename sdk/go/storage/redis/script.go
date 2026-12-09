package redis

import (
	"context"
	"crypto/sha1"
	"encoding/hex"
	"errors"
)

// Script represents a Redis Lua script declared as a package-level variable.
//
//	var Locks = redis.NewDatabase("locks", redis.DatabaseConfig{})
//
//	var Release = redis.NewScript(`
//		if redis.call("get", KEYS[1]) == ARGV[1] then
//			return redis.call("del", KEYS[1])
//		end
//		return 0
//	`)
//
//	func release(ctx context.Context, job, token string) (bool, error) {
//		return Locks.Script(Release).Key("lock:" + job).Arg(token).Invoke(ctx).Bool()
//	}
//
// Encore applies the database's key prefix (see the package documentation) only
// to keys passed through KEYS, not to ARGV or hardcoded key names. Every key a
// script accesses must be passed via [Invocation.Key]; accessing keys any other
// way bypasses database isolation and is not checked by Redis or this package.
type Script struct {
	source   string
	readOnly bool
	// hash is the source's SHA-1, which the server caches the script under.
	hash string
}

// NewScript declares a Redis Lua script.
func NewScript(source string) *Script {
	return newScript(source, false)
}

// NewReadOnlyScript declares a read-only Redis Lua script (executed with
// EVALSHA_RO/EVAL_RO). Redis rejects any writes from the script, allowing it
// to run on a [ReadOnlyDatabaseRef].
func NewReadOnlyScript(source string) *Script {
	return newScript(source, true)
}

func newScript(source string, readOnly bool) *Script {
	sum := sha1.Sum([]byte(source))
	return &Script{source: source, readOnly: readOnly, hash: hex.EncodeToString(sum[:])}
}

// command is the command that runs the script: by its hash, which the server
// has if it has run it before, or by its source.
func (s *Script) command(byHash bool, keys []string, args []any) *command {
	name := "EVAL"
	if byHash {
		name = "EVALSHA"
	}
	if s.readOnly {
		name += "_RO"
	}
	body := s.source
	if byHash {
		body = s.hash
	}
	return cmd("script", name, !s.readOnly).arg(body).arg(len(keys)).keys(keys).argsOf(args)
}

// Invocation builds a call to a [Script], created by [Database.Script].
type Invocation struct {
	t      target
	script *Script
	// readOnly is whether the handle it was made from can only read.
	readOnly bool
	keys     []string
	args     []any
}

// Key appends a key to the script's KEYS array (with the database's key prefix).
func (i *Invocation) Key(key string) *Invocation {
	i.keys = append(i.keys, key)
	return i
}

// Arg appends an argument to the script's ARGV array without applying a key prefix.
func (i *Invocation) Arg(arg any) *Invocation {
	i.args = append(i.args, arg)
	return i
}

// Invoke runs the script and returns Redis's reply.
func (i *Invocation) Invoke(ctx context.Context) Reply {
	if i.readOnly && !i.script.readOnly {
		return errReply(errors.New("redis: read-only handle can only run scripts created with NewReadOnlyScript"))
	}
	reply := i.t.run(ctx, i.script.command(true, i.keys, i.args))
	// The server has not seen the script: send it, which also caches it.
	var serverErr *ServerError
	if errors.As(reply.Err(), &serverErr) && serverErr.Code() == "NOSCRIPT" {
		reply = i.t.run(ctx, i.script.command(false, i.keys, i.args))
	}
	return reply
}

// QueuedInvocation builds a [Script] call to queue on a pipeline or transaction.
type QueuedInvocation struct {
	q      *queue
	script *Script
	keys   []string
	args   []any
}

// Key appends a key to the script's KEYS array (with the database's key prefix).
func (i *QueuedInvocation) Key(key string) *QueuedInvocation {
	i.keys = append(i.keys, key)
	return i
}

// Arg appends an argument to the script's ARGV array without applying a key prefix.
func (i *QueuedInvocation) Arg(arg any) *QueuedInvocation {
	i.args = append(i.args, arg)
	return i
}

// Queue appends the script call to the pipeline or transaction. Queued scripts
// are sent by source rather than hash so a batch cannot fail mid-execution with
// NOSCRIPT.
func (i *QueuedInvocation) Queue() {
	i.q.push(i.script.command(false, i.keys, i.args))
}
