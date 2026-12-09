package redis

import (
	"encoding"
	"encoding/binary"
	"errors"
	"fmt"
	"math"
	"strconv"
)

// A command being built: the arguments in order, the keys among them marked.
// It is sent encoded, as the core's `ffi/cache.rs` describes, which is what
// lets the core prefix the keys with the database's own.
type command struct {
	operation string
	name      string
	write     bool
	args      []cmdArg
	// raw is whether the app named the command itself, with Command: the
	// core then checks it against Redis's command table before sending it.
	raw bool
	// readOnly is whether it is sent through a handle that can only read.
	readOnly bool
	// err is the first argument that could not be converted. The command is
	// then not sent, and fails with it.
	err error
}

type cmdArg struct {
	key   bool
	value []byte
}

// cmd starts a command Redis calls name, traced as operation.
func cmd(operation, name string, write bool) *command {
	return &command{operation: operation, name: name, write: write}
}

// key appends a key: an argument the database's key prefix applies to.
func (c *command) key(key string) *command {
	c.args = append(c.args, cmdArg{key: true, value: []byte(key)})
	return c
}

// keys appends several keys.
func (c *command) keys(keys []string) *command {
	for _, k := range keys {
		c.key(k)
	}
	return c
}

// numkeys appends keys preceded by how many there are, as the commands that
// take a variable number of keys before their other arguments want them.
func (c *command) numkeys(keys []string) *command {
	return c.arg(len(keys)).keys(keys)
}

// arg appends an argument that is not a key.
func (c *command) arg(value any) *command {
	b, err := toArg(value)
	if err != nil && c.err == nil {
		c.err = fmt.Errorf("redis: %s: %w", c.operation, err)
	}
	c.args = append(c.args, cmdArg{value: b})
	return c
}

// argsOf appends several arguments that are not keys.
func (c *command) argsOf(values []any) *command {
	for _, v := range values {
		c.arg(v)
	}
	return c
}

// strs appends several string arguments that are not keys.
func (c *command) strs(values []string) *command {
	for _, v := range values {
		c.arg(v)
	}
	return c
}

// argIf appends arg when cond holds.
func (c *command) argIf(cond bool, value any) *command {
	if cond {
		c.arg(value)
	}
	return c
}

// pairs appends each key and its value: MSET's.
func (c *command) pairs(items map[string]any) *command {
	for k, v := range items {
		c.key(k).arg(v)
	}
	return c
}

// fields appends each field and its value, neither a key.
func (c *command) fields(items map[string]any) *command {
	for k, v := range items {
		c.arg(k).arg(v)
	}
	return c
}

// scores appends each member's score, then the member: ZADD's.
func (c *command) scores(items map[string]float64) *command {
	for member, score := range items {
		c.arg(score).arg(member)
	}
	return c
}

// toArg converts a value to the bytes Redis is sent, as the Rust SDK's
// ToRedisArgs does for the same types.
func toArg(v any) ([]byte, error) {
	switch v := v.(type) {
	case string:
		return []byte(v), nil
	case []byte:
		return v, nil
	case int:
		return strconv.AppendInt(nil, int64(v), 10), nil
	case int8:
		return strconv.AppendInt(nil, int64(v), 10), nil
	case int16:
		return strconv.AppendInt(nil, int64(v), 10), nil
	case int32:
		return strconv.AppendInt(nil, int64(v), 10), nil
	case int64:
		return strconv.AppendInt(nil, v, 10), nil
	case uint:
		return strconv.AppendUint(nil, uint64(v), 10), nil
	case uint8:
		return strconv.AppendUint(nil, uint64(v), 10), nil
	case uint16:
		return strconv.AppendUint(nil, uint64(v), 10), nil
	case uint32:
		return strconv.AppendUint(nil, uint64(v), 10), nil
	case uint64:
		return strconv.AppendUint(nil, v, 10), nil
	case float32:
		return strconv.AppendFloat(nil, float64(v), 'f', -1, 32), nil
	case float64:
		return strconv.AppendFloat(nil, v, 'f', -1, 64), nil
	case bool:
		if v {
			return []byte("1"), nil
		}
		return []byte("0"), nil
	case encoding.BinaryMarshaler:
		return v.MarshalBinary()
	case nil:
		return nil, errors.New("cannot send nil as an argument")
	default:
		return nil, fmt.Errorf("unsupported argument type %T: expected string, []byte, number, bool, or encoding.BinaryMarshaler", v)
	}
}

func putBytes(out []byte, b []byte) []byte {
	out = binary.LittleEndian.AppendUint32(out, uint32(len(b)))
	return append(out, b...)
}

// encode appends the command's encoding.
func (c *command) encode(out []byte) []byte {
	var flags byte
	if c.write {
		flags |= 1
	}
	if c.raw {
		flags |= 2
	}
	if c.readOnly {
		flags |= 4
	}
	out = append(out, flags)
	out = putBytes(out, []byte(c.operation))
	out = putBytes(out, []byte(c.name))
	out = binary.LittleEndian.AppendUint32(out, uint32(len(c.args)))
	for _, a := range c.args {
		var kind byte
		if a.key {
			kind = 1
		}
		out = append(out, kind)
		out = putBytes(out, a.value)
	}
	return out
}

// encodeBatch encodes commands as a batch.
func encodeBatch(cmds []*command) []byte {
	out := binary.LittleEndian.AppendUint32(nil, uint32(len(cmds)))
	for _, c := range cmds {
		out = c.encode(out)
	}
	return out
}

// encodeList encodes a list of keys or channels.
func encodeList(items []string) []byte {
	out := binary.LittleEndian.AppendUint32(nil, uint32(len(items)))
	for _, item := range items {
		out = putBytes(out, []byte(item))
	}
	return out
}

// The kinds of value a decoded reply holds, besides nil, int64, float64, bool,
// []byte (a bulk string), []any (an array or a set) and *ServerError.
type (
	// status is a simple string, `OK` among them.
	status string
	// pairs is a map, in the order the server sent it.
	pairs [][2]any
	// bigNumber is a number too big for an int64, as its decimal digits.
	bigNumber string
)

var errMalformedReply = errors.New("redis: malformed reply")

type reader struct{ b []byte }

func (r *reader) take(n int) ([]byte, error) {
	if len(r.b) < n {
		return nil, errMalformedReply
	}
	head := r.b[:n]
	r.b = r.b[n:]
	return head, nil
}

func (r *reader) u32() (int, error) {
	b, err := r.take(4)
	if err != nil {
		return 0, err
	}
	return int(binary.LittleEndian.Uint32(b)), nil
}

func (r *reader) bytes() ([]byte, error) {
	n, err := r.u32()
	if err != nil {
		return nil, err
	}
	return r.take(n)
}

// decodeReply decodes an encoded reply.
func decodeReply(b []byte) (any, error) {
	r := &reader{b: b}
	v, err := r.value()
	if err != nil {
		return nil, err
	}
	if len(r.b) != 0 {
		return nil, errMalformedReply
	}
	return v, nil
}

func (r *reader) value() (any, error) {
	tag, err := r.take(1)
	if err != nil {
		return nil, err
	}
	switch tag[0] {
	case 0:
		return nil, nil
	case 1:
		b, err := r.take(8)
		if err != nil {
			return nil, err
		}
		return int64(binary.LittleEndian.Uint64(b)), nil
	case 2:
		b, err := r.bytes()
		if err != nil {
			return nil, err
		}
		return append([]byte(nil), b...), nil
	case 3:
		b, err := r.bytes()
		return status(b), err
	case 4, 6:
		n, err := r.u32()
		if err != nil {
			return nil, err
		}
		items := make([]any, 0, min(n, len(r.b)))
		for range n {
			item, err := r.value()
			if err != nil {
				return nil, err
			}
			items = append(items, item)
		}
		return items, nil
	case 5:
		n, err := r.u32()
		if err != nil {
			return nil, err
		}
		out := make(pairs, 0, min(n, len(r.b)))
		for range n {
			k, err := r.value()
			if err != nil {
				return nil, err
			}
			v, err := r.value()
			if err != nil {
				return nil, err
			}
			out = append(out, [2]any{k, v})
		}
		return out, nil
	case 7:
		b, err := r.take(8)
		if err != nil {
			return nil, err
		}
		return math.Float64frombits(binary.LittleEndian.Uint64(b)), nil
	case 8:
		b, err := r.take(1)
		if err != nil {
			return nil, err
		}
		return b[0] != 0, nil
	case 9:
		b, err := r.bytes()
		if err != nil {
			return nil, err
		}
		return &ServerError{Message: string(b)}, nil
	case 10:
		b, err := r.bytes()
		return bigNumber(b), err
	default:
		return nil, errMalformedReply
	}
}
