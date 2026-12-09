package redis

import (
	"context"
	"fmt"
)

// Overflow specifies how subsequent Set and IncrBy operations in a bitfield
// handle integer overflow or underflow.
type Overflow string

const (
	// OverflowWrap wraps around using modular arithmetic (the default).
	OverflowWrap Overflow = "WRAP"
	// OverflowSat clamps the result to the type's minimum or maximum value.
	OverflowSat Overflow = "SAT"
	// OverflowFail leaves the value unchanged and returns nil for the operation.
	OverflowFail Overflow = "FAIL"
)

// offsetArg is a bitfield offset as Redis takes it: a bit, an integer, or a
// multiple of the type's width, a string "#2".
func offsetArg(c *command, offset any) {
	switch offset.(type) {
	case int, int32, int64, uint, uint32, uint64, string:
		c.arg(offset)
	default:
		if c.err == nil {
			c.err = fmt.Errorf("redis: %s: bit offset must be an integer or string such as \"#2\", got %T", c.operation, offset)
		}
	}
}

func bitfieldGet(c *command, typ string, offset any) {
	c.arg("GET").arg(typ)
	offsetArg(c, offset)
}

func bitfieldSet(c *command, typ string, offset any, value int64) {
	c.arg("SET").arg(typ)
	offsetArg(c, offset)
	c.arg(value)
}

func bitfieldIncrBy(c *command, typ string, offset any, increment int64) {
	c.arg("INCRBY").arg(typ)
	offsetArg(c, offset)
	c.arg(increment)
}

// bitfieldReplies is a bitfield's reply: one value per Get, Set and IncrBy,
// nil for one an [OverflowFail] stopped.
func bitfieldReplies(r Reply) ([]*int64, error) {
	items, err := r.array()
	if err != nil {
		return nil, err
	}
	out := make([]*int64, len(items))
	for i, item := range items {
		if item == nil {
			continue
		}
		n, err := int64Of(item)
		if err != nil {
			return nil, err
		}
		out[i] = &n
	}
	return out, nil
}

// BitfieldRo builds a read-only BITFIELD_RO command on a string key.
// Chain one or more [BitfieldRo.Get] calls, then execute with [BitfieldRo.Invoke].
type BitfieldRo struct {
	t target
	c *command
}

// Get reads the integer of type typ (such as "u8" or "i5", up to "i64" and
// "u63") at offset, specified as a bit offset or "#n" (the nth integer of the
// type's width).
func (b *BitfieldRo) Get(typ string, offset any) *BitfieldRo {
	bitfieldGet(b.c, typ, offset)
	return b
}

// Invoke executes the queued reads and returns one value per Get, in order.
func (b *BitfieldRo) Invoke(ctx context.Context) ([]*int64, error) {
	return bitfieldReplies(b.t.run(ctx, b.c))
}

// Bitfield builds a BITFIELD command that reads and modifies arbitrary-width
// integers (up to 64 bits) at any bit offset in a string key. Created by
// [BitmapCommands.Bitfield]. Chain operations, then run them together with
// [Bitfield.Invoke].
type Bitfield struct {
	t target
	c *command
}

// Get reads the integer of type typ at offset. See [BitfieldRo.Get].
func (b *Bitfield) Get(typ string, offset any) *Bitfield {
	bitfieldGet(b.c, typ, offset)
	return b
}

// Set sets the integer of type typ at offset to value and returns its previous value.
func (b *Bitfield) Set(typ string, offset any, value int64) *Bitfield {
	bitfieldSet(b.c, typ, offset, value)
	return b
}

// IncrBy adds increment to the integer of type typ at offset and returns the new value.
func (b *Bitfield) IncrBy(typ string, offset any, increment int64) *Bitfield {
	bitfieldIncrBy(b.c, typ, offset, increment)
	return b
}

// Overflow sets the overflow behavior for subsequent Set and IncrBy operations.
func (b *Bitfield) Overflow(mode Overflow) *Bitfield {
	b.c.arg("OVERFLOW").arg(string(mode))
	return b
}

// Invoke executes the bitfield operations in order and returns one value per
// Get, Set, and IncrBy (nil for any operation aborted by [OverflowFail]).
func (b *Bitfield) Invoke(ctx context.Context) ([]*int64, error) {
	return bitfieldReplies(b.t.run(ctx, b.c))
}

// QueuedBitfieldRo builds a [BitfieldRo] command to queue on a pipeline or transaction.
type QueuedBitfieldRo struct {
	q *queue
	c *command
}

// Get reads the integer of type typ at offset. See [BitfieldRo.Get].
func (b *QueuedBitfieldRo) Get(typ string, offset any) *QueuedBitfieldRo {
	bitfieldGet(b.c, typ, offset)
	return b
}

// Queue appends the BITFIELD_RO command to the pipeline or transaction.
func (b *QueuedBitfieldRo) Queue() { b.q.push(b.c) }

// QueuedBitfield builds a [Bitfield] command to queue on a pipeline or transaction.
type QueuedBitfield struct {
	q *queue
	c *command
}

// Get reads the integer of type typ at offset. See [BitfieldRo.Get].
func (b *QueuedBitfield) Get(typ string, offset any) *QueuedBitfield {
	bitfieldGet(b.c, typ, offset)
	return b
}

// Set sets the integer of type typ at offset to value. See [Bitfield.Set].
func (b *QueuedBitfield) Set(typ string, offset any, value int64) *QueuedBitfield {
	bitfieldSet(b.c, typ, offset, value)
	return b
}

// IncrBy adds increment to the integer of type typ at offset. See [Bitfield.IncrBy].
func (b *QueuedBitfield) IncrBy(typ string, offset any, increment int64) *QueuedBitfield {
	bitfieldIncrBy(b.c, typ, offset, increment)
	return b
}

// Overflow sets the overflow behavior for subsequent Set and IncrBy operations.
// See [Bitfield.Overflow].
func (b *QueuedBitfield) Overflow(mode Overflow) *QueuedBitfield {
	b.c.arg("OVERFLOW").arg(string(mode))
	return b
}

// Queue appends the BITFIELD command to the pipeline or transaction.
func (b *QueuedBitfield) Queue() { b.q.push(b.c) }

// Bitfield starts a BITFIELD command on key. Chain operations, then call
// [Bitfield.Invoke].
func (c BitmapCommands) Bitfield(key string) *Bitfield {
	return &Bitfield{t: c.t, c: cmd("bitfield", "BITFIELD", true).key(key)}
}

// BitfieldRo starts a read-only BITFIELD_RO command on key. Chain reads, then
// call [BitfieldRo.Invoke].
func (c BitmapCommands) BitfieldRo(key string) *BitfieldRo {
	return BitmapReadCommands(c).BitfieldRo(key)
}

// BitfieldRo starts a read-only BITFIELD_RO command on key. Chain reads, then
// call [BitfieldRo.Invoke].
func (c BitmapReadCommands) BitfieldRo(key string) *BitfieldRo {
	return &BitfieldRo{t: c.t, c: cmd("bitfield_ro", "BITFIELD_RO", false).key(key)}
}

// Bitfield starts a queued BITFIELD command on key. Chain operations, then call
// [QueuedBitfield.Queue].
func (q BitmapQueue) Bitfield(key string) *QueuedBitfield {
	return &QueuedBitfield{q: q.q, c: cmd("bitfield", "BITFIELD", true).key(key)}
}

// BitfieldRo starts a queued BITFIELD_RO command on key. Chain reads, then call
// [QueuedBitfieldRo.Queue].
func (q BitmapQueue) BitfieldRo(key string) *QueuedBitfieldRo {
	return &QueuedBitfieldRo{q: q.q, c: cmd("bitfield_ro", "BITFIELD_RO", false).key(key)}
}
