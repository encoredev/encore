package sdkcore

/*
#include <stdlib.h>
#include "encore_sdk_core.h"
#include "trampolines.h"
*/
import "C"

import (
	"context"
	"errors"
	"sync"
	"unsafe"
)

// Commands and replies cross the boundary encoded, as the core's
// `ffi/cache.rs` describes; the redis package encodes and decodes them. These
// wrappers only carry the bytes. Operations take parent, the wire context of
// the caller's span (see SpanParent), or nil.

// RedisErrorReply is the error a command the server rejected fails with: its
// message as Redis spells it, `WRONGTYPE Operation against a key …`.
type RedisErrorReply string

func (e RedisErrorReply) Error() string { return string(e) }

// ErrRedisAborted is returned by a transaction on a connection that did not
// run, because a key the connection watched changed.
var ErrRedisAborted = errors.New("encore: the transaction did not run: a watched key changed")

// RedisRefused is the error a command the core refused to send fails with,
// saying why: a command the app named itself that may not run as it is, or
// one that blocks where it would hold up a connection.
type RedisRefused string

func (e RedisRefused) Error() string { return string(e) }

// RedisClient is an open, connection-pooled client for one Redis database.
type RedisClient struct {
	c *C.EncoreCacheClient

	mu sync.Mutex
	// readers are the clients made by WithAccess, freed with this one.
	readers map[RedisAccess]*RedisClient
}

// RedisAccess is what a handle to a Redis database may do, which decides the
// client its commands run on: see (*RedisClient).WithAccess.
type RedisAccess int

const (
	// RedisReadWrite is for a handle that reads and writes.
	RedisReadWrite RedisAccess = C.ENCORE_REDIS_ACCESS_READ_WRITE
	// RedisRead is for a handle that only reads, from a read replica if the
	// database has a read-only pool on one.
	RedisRead RedisAccess = C.ENCORE_REDIS_ACCESS_READ
	// RedisReadPrimary is for a handle that only reads, from the primary.
	RedisReadPrimary RedisAccess = C.ENCORE_REDIS_ACCESS_READ_PRIMARY
)

// OpenRedis opens a client for the named Redis database. Free it with
// (*RedisClient).Free.
func OpenRedis(name string) (*RedisClient, error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	var cErr *C.char
	c := C.encore_cache_client(rt.h, cName, &cErr)
	if c == nil {
		return nil, goErr(cErr)
	}
	return &RedisClient{c: c}, nil
}

// WithAccess is the client a handle with access runs its commands on: c for
// one that reads and writes, and for one that only reads, a client that
// refuses every command that writes, on the database's read-only pool if its
// runtime config has one and otherwise on c's. Made the first time it is
// asked for, and freed with c.
func (c *RedisClient) WithAccess(access RedisAccess) (*RedisClient, error) {
	if access == RedisReadWrite {
		return c, nil
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if r := c.readers[access]; r != nil {
		return r, nil
	}
	var cErr *C.char
	r := C.encore_cache_client_access(c.c, C.int(access), &cErr)
	if r == nil {
		return nil, goErr(cErr)
	}
	if c.readers == nil {
		c.readers = make(map[RedisAccess]*RedisClient)
	}
	reader := &RedisClient{c: r}
	c.readers[access] = reader
	return reader, nil
}

// Free releases the client, and the ones WithAccess made from it.
func (c *RedisClient) Free() {
	c.mu.Lock()
	readers := c.readers
	c.readers = nil
	c.mu.Unlock()
	for _, r := range readers {
		r.Free()
	}
	C.encore_cache_client_free(c.c)
}

// KeyPrefix is the prefix every key of the database is stored under, if any.
func (c *RedisClient) KeyPrefix() string {
	return goStringFree(C.encore_cache_key_prefix(c.c))
}

// ConnectionURL is the URL another client connects to the database with.
func (c *RedisClient) ConnectionURL() (string, error) {
	var cErr *C.char
	url := C.encore_cache_connection_url(c.c, &cErr)
	if url == nil {
		return "", goErr(cErr)
	}
	return goStringFree(url), nil
}

// Execute runs an encoded command, returning its encoded reply. A command
// that blocks runs on a connection of its own; once ctx is done the call
// returns ctx's error, and that connection is closed.
func (c *RedisClient) Execute(ctx context.Context, parent, cmd []byte) ([]byte, error) {
	k := newCall()
	defer k.release()
	var cancel *C.EncoreCacheCancel
	var cancelFn func()
	if ctx != nil && ctx.Done() != nil {
		cancel = C.encore_cache_cancel_new()
		defer C.encore_cache_cancel_free(cancel)
		cancelFn = func() { C.encore_cache_cancel(cancel) }
	}
	rc := C.encore_cache_execute(c.c, ctxPtr(parent), bytesPtr(cmd), C.size_t(len(cmd)), cancel,
		&k.out.reply, &k.out.err, k.completion())
	rc = k.wait(ctx, rc, cancelFn)
	if rc == C.ENCORE_REDIS_CANCELED {
		C.encore_string_free(k.out.err)
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		return nil, context.Canceled
	}
	return redisReply(rc, k.out.reply, k.out.err)
}

// ExecuteEach runs an encoded batch — as a transaction if atomic — returning
// its replies, encoded as one array. A command the server rejects fails alone.
func (c *RedisClient) ExecuteEach(parent, batch []byte, atomic bool) ([]byte, error) {
	k := newCall()
	defer k.release()
	rc := C.encore_cache_execute_each(c.c, ctxPtr(parent), bytesPtr(batch), C.size_t(len(batch)), C.bool(atomic),
		&k.out.reply, &k.out.err, k.completion())
	return redisReply(k.wait(nil, rc, nil), k.out.reply, k.out.err)
}

// Acquire takes a connection out of the client's pool. Return it with
// (*RedisConn).Free.
func (c *RedisClient) Acquire(parent []byte) (*RedisConn, error) {
	k := newCall()
	defer k.release()
	rc := C.encore_cache_acquire(c.c, ctxPtr(parent), (**C.EncoreCacheConn)(unsafe.Pointer(&k.out.ptr)),
		&k.out.err, k.completion())
	if k.wait(nil, rc, nil) != C.ENCORE_OK {
		return nil, goErr(k.out.err)
	}
	return &RedisConn{c: (*C.EncoreCacheConn)(k.out.ptr)}, nil
}

// Subscribe subscribes to channels and to the channels matching patterns, each
// an encoded list. Free the subscription with (*RedisSubscription).Free.
func (c *RedisClient) Subscribe(parent, channels, patterns []byte) (*RedisSubscription, error) {
	k := newCall()
	defer k.release()
	rc := C.encore_cache_subscribe(c.c, ctxPtr(parent),
		bytesPtr(channels), C.size_t(len(channels)),
		bytesPtr(patterns), C.size_t(len(patterns)),
		(**C.EncoreCacheSubscription)(unsafe.Pointer(&k.out.ptr)), &k.out.err, k.completion())
	if k.wait(nil, rc, nil) != C.ENCORE_OK {
		return nil, goErr(k.out.err)
	}
	return &RedisSubscription{s: (*C.EncoreCacheSubscription)(k.out.ptr)}, nil
}

// RedisConn is a connection taken out of a client's pool. Its commands run one
// at a time.
type RedisConn struct{ c *C.EncoreCacheConn }

// Free returns the connection to its pool.
func (c *RedisConn) Free() { C.encore_cache_conn_free(c.c) }

// Execute runs an encoded command on the connection.
func (c *RedisConn) Execute(parent, cmd []byte) ([]byte, error) {
	k := newCall()
	defer k.release()
	rc := C.encore_cache_conn_execute(c.c, ctxPtr(parent), bytesPtr(cmd), C.size_t(len(cmd)),
		&k.out.reply, &k.out.err, k.completion())
	return redisReply(k.wait(nil, rc, nil), k.out.reply, k.out.err)
}

// ExecuteEach runs an encoded batch on the connection. A transaction that did
// not run because a watched key changed fails with ErrRedisAborted.
func (c *RedisConn) ExecuteEach(parent, batch []byte, atomic bool) ([]byte, error) {
	k := newCall()
	defer k.release()
	rc := C.encore_cache_conn_execute_each(c.c, ctxPtr(parent), bytesPtr(batch), C.size_t(len(batch)), C.bool(atomic),
		&k.out.reply, &k.out.err, k.completion())
	return redisReply(k.wait(nil, rc, nil), k.out.reply, k.out.err)
}

// Watch watches keys, an encoded list.
func (c *RedisConn) Watch(parent, keys []byte) error {
	k := newCall()
	defer k.release()
	rc := C.encore_cache_conn_watch(c.c, ctxPtr(parent), bytesPtr(keys), C.size_t(len(keys)),
		&k.out.err, k.completion())
	_, err := redisReply(k.wait(nil, rc, nil), C.EncoreBuf{}, k.out.err)
	return err
}

// Unwatch stops watching every key.
func (c *RedisConn) Unwatch(parent []byte) error {
	k := newCall()
	defer k.release()
	rc := C.encore_cache_conn_unwatch(c.c, ctxPtr(parent), &k.out.err, k.completion())
	_, err := redisReply(k.wait(nil, rc, nil), C.EncoreBuf{}, k.out.err)
	return err
}

// RedisSubscription is an open subscription, on a connection of its own.
type RedisSubscription struct{ s *C.EncoreCacheSubscription }

// Next waits for the next message: the channel it was published to and its
// payload. ok is false once the subscription is closed.
func (s *RedisSubscription) Next() (channel, payload []byte, ok bool, err error) {
	k := newCall()
	defer k.release()
	rc := C.encore_cache_subscription_next(s.s, &k.out.reply, &k.out.buf2, &k.out.err, k.completion())
	switch k.wait(nil, rc, nil) {
	case C.ENCORE_OK:
		return bufBytes(k.out.reply), bufBytes(k.out.buf2), true, nil
	case C.ENCORE_REDIS_CLOSED:
		return nil, nil, false, nil
	default:
		return nil, nil, false, goErr(k.out.err)
	}
}

// Close closes the subscription: a waiting Next, and any later one, returns
// with ok false. Safe to call concurrently with Next, and more than once.
func (s *RedisSubscription) Close() { C.encore_cache_subscription_close(s.s) }

// Free releases the subscription, closing its connection. No Next may be in
// progress.
func (s *RedisSubscription) Free() { C.encore_cache_subscription_free(s.s) }

func redisReply(rc C.int, out C.EncoreBuf, cErr *C.char) ([]byte, error) {
	switch rc {
	case C.ENCORE_OK:
		return bufBytes(out), nil
	case C.ENCORE_REDIS_ERROR_REPLY:
		defer C.encore_string_free(cErr)
		return nil, RedisErrorReply(C.GoString(cErr))
	case C.ENCORE_REDIS_ABORTED:
		return nil, ErrRedisAborted
	case C.ENCORE_REDIS_REFUSED:
		defer C.encore_string_free(cErr)
		return nil, RedisRefused(C.GoString(cErr))
	default:
		return nil, goErr(cErr)
	}
}
