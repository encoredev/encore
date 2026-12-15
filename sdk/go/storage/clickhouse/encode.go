package clickhouse

import (
	"cmp"
	"database/sql/driver"
	"encoding"
	"encoding/binary"
	"encoding/json/jsontext"
	"fmt"
	"math"
	"math/big"
	"net"
	"net/netip"
	"reflect"
	"slices"
	"time"
)

// Wire tags for the runtime's value encoding (see crates/encore_sdk_core/src/ffi/clickhouse.rs).
const (
	tagNull       = 0
	tagBool       = 1
	tagInt        = 2
	tagUInt       = 3
	tagInt128     = 4
	tagUInt128    = 5
	tagBigInt     = 6
	tagFloat32    = 7
	tagFloat64    = 8
	tagDecimal    = 9
	tagString     = 10
	tagUUID       = 11
	tagDate       = 12
	tagDateTime   = 13
	tagDateTime64 = 14
	tagTime       = 15
	tagTime64     = 16
	tagEnum       = 17
	tagIPv4       = 18
	tagIPv6       = 19
	tagArray      = 20
	tagTuple      = 21
	tagMap        = 22
	tagJSON       = 23
	// Used only in inserted rows to indicate an omitted column (uses column default).
	tagAbsent = 255
)

// maxDepth is the maximum nesting depth for composite values, matching the runtime limit.
const maxDepth = 64

// encoder serializes Go values into the runtime's binary wire format.
type encoder struct {
	b     []byte
	depth int
}

func newEncoder() *encoder { return &encoder{b: make([]byte, 0, 256)} }

func (e *encoder) u8(v uint8) { e.b = append(e.b, v) }
func (e *encoder) u32(v uint32) {
	e.b = binary.LittleEndian.AppendUint32(e.b, v)
}
func (e *encoder) setU32(at int, v uint32) {
	binary.LittleEndian.PutUint32(e.b[at:], v)
}
func (e *encoder) u64(v uint64) { e.b = binary.LittleEndian.AppendUint64(e.b, v) }
func (e *encoder) bytes(b []byte) {
	e.u32(uint32(len(b)))
	e.b = append(e.b, b...)
}
func (e *encoder) str(s string) {
	e.u32(uint32(len(s)))
	e.b = append(e.b, s...)
}

var (
	timeType      = reflect.TypeFor[time.Time]()
	durationType  = reflect.TypeFor[time.Duration]()
	bigIntType    = reflect.TypeFor[big.Int]()
	ipType        = reflect.TypeFor[net.IP]()
	addrType      = reflect.TypeFor[netip.Addr]()
	jsonValueType = reflect.TypeFor[jsontext.Value]()
	valuerType    = reflect.TypeFor[driver.Valuer]()
	marshalerType = reflect.TypeFor[encoding.TextMarshaler]()
)

// value encodes v according to the conversions documented on [Param].
func (e *encoder) value(v any) error {
	if v == nil {
		e.u8(tagNull)
		return nil
	}
	// Fast path for common scalar types without reflection.
	switch v := v.(type) {
	case string:
		e.u8(tagString)
		e.str(v)
		return nil
	case int:
		e.int(int64(v))
		return nil
	case int64:
		e.int(v)
		return nil
	case uint64:
		e.uint(v)
		return nil
	case float64:
		e.u8(tagFloat64)
		e.u64(math.Float64bits(v))
		return nil
	case bool:
		e.bool(v)
		return nil
	case time.Time:
		e.time(v)
		return nil
	}
	return e.reflected(reflect.ValueOf(v))
}

func (e *encoder) int(v int64) {
	e.u8(tagInt)
	e.u64(uint64(v))
}

func (e *encoder) uint(v uint64) {
	e.u8(tagUInt)
	e.u64(v)
}

func (e *encoder) bool(v bool) {
	e.u8(tagBool)
	if v {
		e.u8(1)
	} else {
		e.u8(0)
	}
}

// time encodes t as a UTC DateTime64(6) timestamp.
func (e *encoder) time(t time.Time) {
	e.u8(tagDateTime64)
	e.u64(uint64(t.UnixMicro()))
	e.u8(6)
	e.str("UTC")
}

func (e *encoder) ip(ip netip.Addr) {
	ip = ip.Unmap()
	if ip.Is4() {
		e.u8(tagIPv4)
		b := ip.As4()
		e.b = append(e.b, b[:]...)
		return
	}
	e.u8(tagIPv6)
	b := ip.As16()
	e.b = append(e.b, b[:]...)
}

func (e *encoder) bigInt(v *big.Int) {
	e.u8(tagBigInt)
	e.str(v.String())
}

func (e *encoder) reflected(rv reflect.Value) error {
	if !rv.IsValid() {
		e.u8(tagNull)
		return nil
	}
	t := rv.Type()
	switch rv.Kind() {
	case reflect.Pointer, reflect.Interface, reflect.Slice, reflect.Map:
		if rv.IsNil() {
			e.u8(tagNull)
			return nil
		}
	}

	// Check named types with custom encodings before switching on Kind.
	switch t {
	case timeType:
		e.time(rv.Interface().(time.Time))
		return nil
	case ipType:
		ip, ok := netip.AddrFromSlice(rv.Interface().(net.IP))
		if !ok {
			return fmt.Errorf("invalid net.IP value %v", rv.Interface())
		}
		e.ip(ip)
		return nil
	case addrType:
		ip := rv.Interface().(netip.Addr)
		if !ip.IsValid() {
			e.u8(tagNull)
			return nil
		}
		e.ip(ip)
		return nil
	case jsonValueType:
		e.u8(tagJSON)
		e.bytes(rv.Bytes())
		return nil
	}
	if t.Kind() == reflect.Pointer && t.Elem() == bigIntType {
		e.bigInt(rv.Interface().(*big.Int))
		return nil
	}
	if t.Implements(valuerType) {
		dv, err := rv.Interface().(driver.Valuer).Value()
		if err != nil {
			return err
		}
		if dv != nil && reflect.TypeOf(dv) == t {
			return fmt.Errorf("%s.Value returned itself", t)
		}
		return e.nested(reflect.ValueOf(dv))
	}
	if t.Kind() == reflect.Array && t.Len() == 16 && t.Elem().Kind() == reflect.Uint8 {
		e.u8(tagUUID)
		for i := range 16 {
			e.u8(uint8(rv.Index(i).Uint()))
		}
		return nil
	}
	if t.Implements(marshalerType) {
		text, err := rv.Interface().(encoding.TextMarshaler).MarshalText()
		if err != nil {
			return err
		}
		e.u8(tagString)
		e.bytes(text)
		return nil
	}

	return e.byKind(rv)
}

// byKind encodes a non-nil value after ruling out custom encodings.
func (e *encoder) byKind(rv reflect.Value) error {
	switch rv.Kind() {
	case reflect.Pointer, reflect.Interface:
		return e.nested(rv.Elem())
	case reflect.Bool:
		e.bool(rv.Bool())
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		e.int(rv.Int())
	case reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64, reflect.Uintptr:
		e.uint(rv.Uint())
	case reflect.Float32:
		e.u8(tagFloat32)
		e.u32(math.Float32bits(float32(rv.Float())))
	case reflect.Float64:
		e.u8(tagFloat64)
		e.u64(math.Float64bits(rv.Float()))
	case reflect.String:
		e.u8(tagString)
		e.str(rv.String())
	case reflect.Slice, reflect.Array:
		if rv.Type().Elem().Kind() == reflect.Uint8 {
			e.u8(tagString)
			if rv.Kind() == reflect.Slice {
				e.bytes(rv.Bytes())
			} else {
				b := make([]byte, rv.Len())
				reflect.Copy(reflect.ValueOf(b), rv)
				e.bytes(b)
			}
			return nil
		}
		e.u8(tagArray)
		e.u32(uint32(rv.Len()))
		for i := range rv.Len() {
			if err := e.nested(rv.Index(i)); err != nil {
				return err
			}
		}
	case reflect.Map:
		keys := rv.MapKeys()
		// Sort keys for deterministic wire encoding when orderable.
		slices.SortFunc(keys, compareKeys)
		e.u8(tagMap)
		e.u32(uint32(len(keys)))
		for _, k := range keys {
			if err := e.nested(k); err != nil {
				return err
			}
			if err := e.nested(rv.MapIndex(k)); err != nil {
				return err
			}
		}
	default:
		return fmt.Errorf("unsupported ClickHouse value type %s (use a supported Go type or implement driver.Valuer)", rv.Type())
	}
	return nil
}

// nested encodes a nested element while enforcing maxDepth.
func (e *encoder) nested(rv reflect.Value) error {
	e.depth++
	defer func() { e.depth-- }()
	if e.depth > maxDepth {
		return fmt.Errorf("value exceeds maximum nesting depth of %d", maxDepth)
	}
	return e.reflected(rv)
}

func compareKeys(a, b reflect.Value) int {
	switch a.Kind() {
	case reflect.String:
		return cmp.Compare(a.String(), b.String())
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		return cmp.Compare(a.Int(), b.Int())
	case reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64, reflect.Uintptr:
		return cmp.Compare(a.Uint(), b.Uint())
	case reflect.Float32, reflect.Float64:
		return cmp.Compare(a.Float(), b.Float())
	}
	return 0
}
