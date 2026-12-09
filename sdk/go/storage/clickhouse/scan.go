package clickhouse

import (
	"database/sql"
	"encoding"
	"encoding/json/v2"
	"fmt"
	"math"
	"math/big"
	"net"
	"reflect"
	"strconv"
)

var (
	scannerType   = reflect.TypeFor[sql.Scanner]()
	unmarshalType = reflect.TypeFor[encoding.TextUnmarshaler]()
)

// scan assigns v into dest according to the conversions documented on [Rows.Scan].
func scan(v value, dest any) error {
	switch d := dest.(type) {
	case *any:
		*d = v.native()
		return nil
	case sql.Scanner:
		return d.Scan(v.driverValue())
	}
	rv := reflect.ValueOf(dest)
	if rv.Kind() != reflect.Pointer || rv.IsNil() {
		return fmt.Errorf("destination must be a non-nil pointer, got %T", dest)
	}
	return assign(rv.Elem(), v)
}

// assign stores v into settable reflect.Value dst.
func assign(dst reflect.Value, v value) error {
	t := dst.Type()

	// Pointers accept NULL (set to nil) and otherwise allocate and dereference.
	if t.Kind() == reflect.Pointer {
		if v.isNull() {
			dst.SetZero()
			return nil
		}
		if dst.IsNil() {
			dst.Set(reflect.New(t.Elem()))
		}
		return assign(dst.Elem(), v)
	}
	if dst.CanAddr() && reflect.PointerTo(t).Implements(scannerType) {
		return dst.Addr().Interface().(sql.Scanner).Scan(v.driverValue())
	}
	if t.Kind() == reflect.Interface && t.NumMethod() == 0 {
		if n := v.native(); n != nil {
			dst.Set(reflect.ValueOf(n))
		} else {
			dst.SetZero()
		}
		return nil
	}
	if v.isNull() {
		return fmt.Errorf("cannot scan NULL into %s (use a pointer type to accept NULL)", t)
	}
	fail := func() error {
		return fmt.Errorf("cannot scan %s into %s", v.typeName(), t)
	}

	// Check named types with custom decoding before switching on Kind.
	switch t {
	case timeType:
		tm, ok := v.time()
		if !ok {
			return fail()
		}
		dst.Set(reflect.ValueOf(tm))
		return nil
	case durationType:
		if d, ok := v.duration(); ok {
			dst.SetInt(int64(d))
			return nil
		}
	case bigIntType:
		n, ok := v.bigInt()
		if !ok {
			if text, isText := v.text(); isText && (v.tag == tagString || v.tag == tagDecimal) {
				n, ok = new(big.Int).SetString(string(text), 10)
			}
			if !ok {
				return fail()
			}
		}
		dst.Set(reflect.ValueOf(*n))
		return nil
	case ipType:
		a, ok := v.addr()
		if !ok {
			return fail()
		}
		dst.Set(reflect.ValueOf(net.IP(a.AsSlice())))
		return nil
	case addrType:
		a, ok := v.addr()
		if !ok {
			return fail()
		}
		dst.Set(reflect.ValueOf(a))
		return nil
	case jsonValueType:
		if v.tag != tagJSON && v.tag != tagString {
			return fail()
		}
		dst.SetBytes(append([]byte(nil), v.b...))
		return nil
	}

	// Decode JSON columns into non-text Go destinations via encoding/json/v2.
	if v.tag == tagJSON && !isText(t) {
		if !dst.CanAddr() {
			return fail()
		}
		return json.Unmarshal(v.b, dst.Addr().Interface())
	}

	// Support encoding.TextUnmarshaler for scalar types (such as UUID or decimal).
	if dst.CanAddr() && reflect.PointerTo(t).Implements(unmarshalType) && !isComposite(v) {
		if text, ok := v.text(); ok && !(t.Kind() == reflect.Array && v.tag == tagUUID) {
			return dst.Addr().Interface().(encoding.TextUnmarshaler).UnmarshalText(text)
		}
	}

	switch t.Kind() {
	case reflect.Bool:
		switch v.tag {
		case tagBool, tagUInt:
			if v.u > 1 {
				return fail()
			}
			dst.SetBool(v.u != 0)
		case tagInt:
			if v.i != 0 && v.i != 1 {
				return fail()
			}
			dst.SetBool(v.i != 0)
		default:
			return fail()
		}
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		n, err := v.int64()
		if err != nil {
			return fmt.Errorf("cannot scan %s into %s: %w", v.typeName(), t, err)
		}
		if dst.OverflowInt(n) {
			return fmt.Errorf("value %d overflows %s", n, t)
		}
		dst.SetInt(n)
	case reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64, reflect.Uintptr:
		n, err := v.uint64()
		if err != nil {
			return fmt.Errorf("cannot scan %s into %s: %w", v.typeName(), t, err)
		}
		if dst.OverflowUint(n) {
			return fmt.Errorf("value %d overflows %s", n, t)
		}
		dst.SetUint(n)
	case reflect.Float32, reflect.Float64:
		f, err := v.float64()
		if err != nil {
			return fmt.Errorf("cannot scan %s into %s: %w", v.typeName(), t, err)
		}
		if t.Kind() == reflect.Float32 && !math.IsInf(f, 0) && math.Abs(f) > math.MaxFloat32 {
			return fmt.Errorf("value %v overflows %s", f, t)
		}
		dst.SetFloat(f)
	case reflect.String:
		text, ok := v.text()
		if !ok {
			return fail()
		}
		dst.SetString(string(text))
	case reflect.Slice:
		if t.Elem().Kind() == reflect.Uint8 {
			text, ok := v.text()
			if !ok {
				return fail()
			}
			dst.SetBytes(append([]byte(nil), text...))
			return nil
		}
		if v.tag != tagArray && v.tag != tagTuple {
			return fail()
		}
		s := reflect.MakeSlice(t, len(v.items), len(v.items))
		for i, item := range v.items {
			if err := assign(s.Index(i), item); err != nil {
				return fmt.Errorf("element %d: %w", i, err)
			}
		}
		dst.Set(s)
	case reflect.Array:
		if t.Elem().Kind() == reflect.Uint8 && (v.tag == tagUUID || v.tag == tagString) {
			if len(v.b) != t.Len() {
				return fmt.Errorf("cannot scan %d bytes into %s", len(v.b), t)
			}
			reflect.Copy(dst, reflect.ValueOf(v.b))
			return nil
		}
		if v.tag != tagArray && v.tag != tagTuple {
			return fail()
		}
		if len(v.items) != t.Len() {
			return fmt.Errorf("cannot scan %d elements into %s", len(v.items), t)
		}
		for i, item := range v.items {
			if err := assign(dst.Index(i), item); err != nil {
				return fmt.Errorf("element %d: %w", i, err)
			}
		}
	case reflect.Map:
		if v.tag != tagMap {
			return fail()
		}
		m := reflect.MakeMapWithSize(t, len(v.items)/2)
		for i := 0; i < len(v.items); i += 2 {
			k := reflect.New(t.Key()).Elem()
			if err := assign(k, v.items[i]); err != nil {
				return fmt.Errorf("map key: %w", err)
			}
			e := reflect.New(t.Elem()).Elem()
			if err := assign(e, v.items[i+1]); err != nil {
				return fmt.Errorf("map value for key %v: %w", k, err)
			}
			m.SetMapIndex(k, e)
		}
		dst.Set(m)
	default:
		return fail()
	}
	return nil
}

// isText reports whether t accepts raw JSON text without unmarshaling.
func isText(t reflect.Type) bool {
	return t.Kind() == reflect.String || (t.Kind() == reflect.Slice && t.Elem().Kind() == reflect.Uint8)
}

func isComposite(v value) bool {
	return v.tag == tagArray || v.tag == tagTuple || v.tag == tagMap
}

func (v value) int64() (int64, error) {
	switch v.tag {
	case tagInt:
		return v.i, nil
	case tagUInt:
		if v.u > math.MaxInt64 {
			return 0, fmt.Errorf("%d overflows int64", v.u)
		}
		return int64(v.u), nil
	case tagInt128, tagUInt128, tagBigInt:
		if !v.big.IsInt64() {
			return 0, fmt.Errorf("%s overflows int64", v.big)
		}
		return v.big.Int64(), nil
	case tagDecimal, tagString:
		return strconv.ParseInt(string(v.b), 10, 64)
	}
	return 0, fmt.Errorf("value is not an integer")
}

func (v value) uint64() (uint64, error) {
	switch v.tag {
	case tagUInt:
		return v.u, nil
	case tagInt:
		if v.i < 0 {
			return 0, fmt.Errorf("%d is negative", v.i)
		}
		return uint64(v.i), nil
	case tagInt128, tagUInt128, tagBigInt:
		if !v.big.IsUint64() {
			return 0, fmt.Errorf("%s overflows uint64", v.big)
		}
		return v.big.Uint64(), nil
	case tagDecimal, tagString:
		return strconv.ParseUint(string(v.b), 10, 64)
	}
	return 0, fmt.Errorf("value is not an integer")
}

func (v value) float64() (float64, error) {
	switch v.tag {
	case tagFloat32, tagFloat64:
		return v.f, nil
	case tagInt:
		return float64(v.i), nil
	case tagUInt:
		return float64(v.u), nil
	case tagInt128, tagUInt128, tagBigInt:
		f, _ := new(big.Float).SetInt(v.big).Float64()
		return f, nil
	case tagDecimal, tagString:
		return strconv.ParseFloat(string(v.b), 64)
	}
	return 0, fmt.Errorf("value is not a number")
}
