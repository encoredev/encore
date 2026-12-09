package metrics

import (
	"context"
	"hash/maphash"
	"math"
	"strconv"
	"sync"
	"sync/atomic"
	"unicode/utf8"
	"unsafe"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// A measurement's attributes cross to the runtime as the text of a JSON
// object (the contract in crates/encore_telemetry/src/metrics/attributes.rs).
// The runtime finds a series by the text's bytes, so equal sets must encode
// to equal bytes: a Set iterates sorted by key, without duplicates, and each
// value has one spelling.

// encoded caches recent attribute sets' encodings, direct-mapped by the
// set's hash: a measurement with the attributes of a recent one takes their
// text, without iterating the set, which reads it by reflection.
var (
	encoded     [1 << 10]atomic.Pointer[encodedSet]
	encodedSeed = maphash.MakeSeed()
	emptySet    = attribute.EmptySet().Equivalent()
)

type encodedSet struct {
	set  attribute.Set
	text []byte
}

// encodeAttrs is set's encoding, empty for an empty set. The text is shared:
// it is never written to.
func encodeAttrs(set *attribute.Set) []byte {
	d := set.Equivalent()
	if d == emptySet {
		return nil
	}
	slot := &encoded[maphash.Comparable(encodedSeed, d)%uint64(len(encoded))]
	if e := slot.Load(); e != nil && e.set.Equals(set) {
		return e.text
	}
	text := appendAttrs(nil, set)
	slot.Store(&encodedSet{set: *set, text: text})
	return text
}

// spans hold a measurement's span context while it crosses to the runtime.
var spans = sync.Pool{New: func() any { return new([sdkcore.SpanContextLen]byte) }}

// sampledSpan is ctx's span context when sampled, the only one an exemplar
// is kept for, in its wire form in a buffer from spans; else nil.
func sampledSpan(ctx context.Context) *[sdkcore.SpanContextLen]byte {
	if ctx == nil {
		return nil
	}
	sc := trace.SpanContextFromContext(ctx)
	if !sc.IsSampled() || !sc.IsValid() {
		return nil
	}
	b := spans.Get().(*[sdkcore.SpanContextLen]byte)
	tid, sid := sc.TraceID(), sc.SpanID()
	copy(b[:16], tid[:])
	copy(b[16:24], sid[:])
	b[24] = byte(sc.TraceFlags())
	return b
}

// appendAttrs appends set as a JSON object, nothing for an empty set.
func appendAttrs(b []byte, set *attribute.Set) []byte {
	if set.Len() == 0 {
		return b
	}
	b = append(b, '{')
	first := true
	for iter := set.Iter(); iter.Next(); {
		kv := iter.Attribute()
		start := len(b)
		if !first {
			b = append(b, ',')
		}
		b = appendString(b, string(kv.Key))
		b = append(b, ':')
		var ok bool
		if b, ok = appendValue(b, kv.Value); !ok {
			// A value the contract has no form for is no attribute.
			b = b[:start]
			continue
		}
		first = false
	}
	return append(b, '}')
}

// appendValue appends v; false for a type the contract does not carry.
func appendValue(b []byte, v attribute.Value) ([]byte, bool) {
	switch v.Type() {
	case attribute.BOOL:
		return strconv.AppendBool(b, v.AsBool()), true
	case attribute.INT64:
		return strconv.AppendInt(b, v.AsInt64(), 10), true
	case attribute.FLOAT64:
		return appendFloat(b, v.AsFloat64())
	case attribute.STRING:
		return appendString(b, v.AsString()), true
	case attribute.BOOLSLICE:
		b = append(b, '[')
		for i, x := range v.AsBoolSlice() {
			if i > 0 {
				b = append(b, ',')
			}
			b = strconv.AppendBool(b, x)
		}
		return append(b, ']'), true
	case attribute.INT64SLICE:
		b = append(b, '[')
		for i, x := range v.AsInt64Slice() {
			if i > 0 {
				b = append(b, ',')
			}
			b = strconv.AppendInt(b, x, 10)
		}
		return append(b, ']'), true
	case attribute.FLOAT64SLICE:
		b = append(b, '[')
		for i, x := range v.AsFloat64Slice() {
			if i > 0 {
				b = append(b, ',')
			}
			var ok bool
			if b, ok = appendFloat(b, x); !ok {
				return b, false
			}
		}
		return append(b, ']'), true
	case attribute.STRINGSLICE:
		b = append(b, '[')
		for i, x := range v.AsStringSlice() {
			if i > 0 {
				b = append(b, ',')
			}
			b = appendString(b, x)
		}
		return append(b, ']'), true
	default:
		return b, false
	}
}

// appendFloat appends f with a fraction or an exponent, which makes it a
// double: 1 is written 1.0. JSON has no NaN or infinity: false for those.
func appendFloat(b []byte, f float64) ([]byte, bool) {
	if math.IsNaN(f) || math.IsInf(f, 0) {
		return b, false
	}
	start := len(b)
	b = strconv.AppendFloat(b, f, 'g', -1, 64)
	for _, c := range b[start:] {
		if c == '.' || c == 'e' {
			return b, true
		}
	}
	return append(b, '.', '0'), true
}

const hex = "0123456789abcdef"

// plain are the bytes a JSON string holds as they are: printable ASCII but
// for '"' and '\\'.
var plain = func() (t [256]bool) {
	for c := 0x20; c < utf8.RuneSelf; c++ {
		t[c] = c != '"' && c != '\\'
	}
	return t
}()

// plainPrefix is the length of s's longest prefix of plain bytes, read
// eight at a time.
func plainPrefix(s string) int {
	const (
		ones = 0x0101010101010101
		high = 0x8080808080808080
	)
	p := unsafe.Pointer(unsafe.StringData(s))
	i := 0
	for ; i+8 <= len(s); i += 8 {
		x := *(*uint64)(unsafe.Add(p, i))
		// A byte with its high bit set, below 0x20, or '"' or '\\'.
		quote, backslash := x^(ones*'"'), x^(ones*'\\')
		special := x | (x-ones*0x20)&^x | (quote-ones)&^quote | (backslash-ones)&^backslash
		if special&high != 0 {
			break
		}
	}
	for i < len(s) && plain[s[i]] {
		i++
	}
	return i
}

// appendString appends s as a JSON string, an invalid UTF-8 byte as U+FFFD.
func appendString(b []byte, s string) []byte {
	b = append(b, '"')
	i := plainPrefix(s)
	if i == len(s) {
		b = append(b, s...)
		return append(b, '"')
	}
	start := 0
	for i < len(s) {
		c := s[i]
		if plain[c] {
			i++
			continue
		}
		if c < utf8.RuneSelf {
			b = append(b, s[start:i]...)
			switch c {
			case '"', '\\':
				b = append(b, '\\', c)
			case '\n':
				b = append(b, '\\', 'n')
			case '\r':
				b = append(b, '\\', 'r')
			case '\t':
				b = append(b, '\\', 't')
			default:
				b = append(b, '\\', 'u', '0', '0', hex[c>>4], hex[c&0xf])
			}
			i++
			start = i
			continue
		}
		r, size := utf8.DecodeRuneInString(s[i:])
		if r == utf8.RuneError && size == 1 {
			b = append(b, s[start:i]...)
			b = append(b, "\ufffd"...)
			i++
			start = i
			continue
		}
		i += size
	}
	b = append(b, s[start:]...)
	return append(b, '"')
}
