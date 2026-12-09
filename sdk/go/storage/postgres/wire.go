package postgres

// What crosses the boundary to the runtime, encoded as its
// crates/encore_sdk_core/src/ffi/postgres.rs describes. Values are as
// PostgreSQL encodes them on the wire, which pgtype encodes and decodes as
// pgx does.

import (
	"bytes"
	"encoding/binary"
	"errors"
	"fmt"
	"reflect"
	"sync"
	"sync/atomic"

	"github.com/jackc/pgx/v5/pgtype"

	"sdk.encore.dev/v2/storage/postgres/sqlerr"
)

// errMalformed is a reply from the runtime this package cannot read.
var errMalformed = errors.New("postgres: malformed reply from the runtime")

// typeMaps holds pgtype.Maps, which are not safe for concurrent use and
// costly to make.
var typeMaps = sync.Pool{New: func() any { return pgtype.NewMap() }}

// description is what the server says of a prepared statement.
type description struct {
	params []uint32 // the parameters' type OIDs
	cols   []column
}

type column struct {
	name string
	oid  uint32
}

// reader reads the encodings, recording the first failure.
type reader struct {
	b   []byte
	bad bool
}

func (r *reader) u32() uint32 {
	if len(r.b) < 4 {
		r.bad = true
		return 0
	}
	v := binary.LittleEndian.Uint32(r.b)
	r.b = r.b[4:]
	return v
}

func (r *reader) bytes(n int) []byte {
	if n < 0 || len(r.b) < n {
		r.bad = true
		return nil
	}
	v := r.b[:n:n]
	r.b = r.b[n:]
	return v
}

func (r *reader) str() string { return string(r.bytes(int(r.u32()))) }

// value reads a column value: nil for NULL.
func (r *reader) value() []byte {
	n := int32(r.u32())
	if n == -1 {
		return nil
	}
	if v := r.bytes(int(n)); v != nil {
		return v
	}
	return []byte{}
}

func decodeDescription(b []byte) (description, error) {
	r := &reader{b: b}
	var d description
	n := r.u32()
	for i := uint32(0); i < n && !r.bad; i++ {
		d.params = append(d.params, r.u32())
	}
	n = r.u32()
	for i := uint32(0); i < n && !r.bad; i++ {
		d.cols = append(d.cols, column{name: r.str(), oid: r.u32()})
	}
	if r.bad || len(r.b) > 0 {
		return description{}, errMalformed
	}
	return d, nil
}

// decodeServerError is the server's error encoded in b.
func decodeServerError(b []byte) (*Error, bool) {
	r := &reader{b: b}
	severity, code := r.str(), r.str()
	e := &Error{
		Code:           sqlerr.MapCode(code),
		Severity:       sqlerr.MapSeverity(severity),
		DatabaseCode:   code,
		Message:        r.str(),
		Detail:         r.str(),
		Hint:           r.str(),
		SchemaName:     r.str(),
		TableName:      r.str(),
		ColumnName:     r.str(),
		DataTypeName:   r.str(),
		ConstraintName: r.str(),
	}
	return e, !r.bad
}

// encodeParams encodes args for the parameters of types oids, as pgx does:
// in the binary format when pgtype has one for the type, in the text format
// otherwise, and strings always as text, for the server to parse.
func encodeParams(m *pgtype.Map, oids []uint32, args []any) ([]byte, error) {
	if len(args) != len(oids) {
		return nil, fmt.Errorf("postgres: query expects %d parameters, but received %d arguments", len(oids), len(args))
	}
	out := binary.LittleEndian.AppendUint32(nil, uint32(len(args)))
	// pgtype appends a value to the buffer it is given and returns nil for
	// NULL, so the buffer must not be nil: an empty string or byte slice
	// appended to nil is nil too.
	scratch := make([]byte, 0, 128)
	for i, arg := range args {
		if isNil(arg) {
			out = append(out, 0)
			continue
		}
		format := parameterFormat(m, oids[i], arg)
		value, err := m.Encode(oids[i], format, arg, scratch[:0])
		if err != nil {
			return nil, fmt.Errorf("postgres: failed to encode args[%d]: %w", i, err)
		}
		switch {
		case value == nil:
			out = append(out, 0)
			continue
		case format == pgtype.BinaryFormatCode:
			out = append(out, 1)
		default:
			out = append(out, 2)
		}
		out = binary.LittleEndian.AppendUint32(out, uint32(len(value)))
		out = append(out, value...)
		scratch = value
	}
	return out, nil
}

// isNil reports whether arg is nil or a nil pointer, slice, map, and so on,
// which pgx sends as NULL before any encoder sees it: a nil map is NULL, not
// the JSON null.
func isNil(arg any) bool {
	if arg == nil {
		return true
	}
	v := reflect.ValueOf(arg)
	switch v.Kind() {
	case reflect.Chan, reflect.Func, reflect.Map, reflect.Pointer, reflect.UnsafePointer, reflect.Interface, reflect.Slice:
		return v.IsNil()
	}
	return false
}

func parameterFormat(m *pgtype.Map, oid uint32, arg any) int16 {
	switch arg.(type) {
	case string, *string:
		return pgtype.TextFormatCode
	}
	return m.FormatCodeForOID(oid)
}

// descCache holds the descriptions of the queries run on a database, by
// query, for the next run to encode its parameters by: see runQuery. Up to
// maxDescriptions of them; beyond, it starts over.
type descCache struct {
	m sync.Map // string -> *cachedDesc
	n atomic.Int64
}

// maxDescriptions is the most queries a descCache holds descriptions of.
const maxDescriptions = 4096

type cachedDesc struct {
	raw  []byte
	desc description
}

func (c *descCache) get(query string) (*cachedDesc, bool) {
	d, ok := c.m.Load(query)
	if !ok {
		return nil, false
	}
	return d.(*cachedDesc), true
}

// put decodes raw, the description of query, and holds it, unless it holds
// that one already.
func (c *descCache) put(query string, raw []byte) (description, error) {
	if d, ok := c.get(query); ok && bytes.Equal(d.raw, raw) {
		return d.desc, nil
	}
	desc, err := decodeDescription(raw)
	if err != nil {
		return description{}, err
	}
	if _, loaded := c.m.Swap(query, &cachedDesc{raw: raw, desc: desc}); !loaded {
		if c.n.Add(1) > maxDescriptions {
			c.m.Clear()
			c.n.Store(0)
		}
	}
	return desc, nil
}
