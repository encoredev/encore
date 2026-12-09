package api

import (
	"encoding"
	"fmt"
	"reflect"
	"strconv"
)

// isScalar reports whether a value of t has a text form a path, query,
// header or cookie value is parsed from: a type with text methods (like
// time.Time), or a string, a boolean, an integer or a float, or a named type
// of one without JSON methods.
func isScalar(t reflect.Type) bool {
	if implementsAny(t, textMethodInterfaces) {
		return true
	}
	if implementsAny(t, jsonMethodInterfaces) {
		return false
	}
	switch t.Kind() {
	case reflect.String, reflect.Bool,
		reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64,
		reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64,
		reflect.Float32, reflect.Float64:
		return true
	}
	return false
}

// checkParamType checks that a field of type t can travel in loc: a scalar,
// or for a query or header value a slice of one, repeated.
func checkParamType(f field, loc location) error {
	if isScalar(f.typ) {
		return nil
	}
	if (loc == locQuery || loc == locHeader) && f.typ.Kind() == reflect.Slice &&
		!implementsAny(f.typ, jsonMethodInterfaces) && isScalar(f.typ.Elem()) {
		return nil
	}
	allowed := "a string, a boolean, a number or a type with text methods (like time.Time)"
	if loc == locQuery || loc == locHeader {
		allowed = "a string, a boolean, a number, a type with text methods (like time.Time), or a slice of one"
	}
	return fmt.Errorf("the field %s, a %s, is a %s, which must be %s", f.goName, loc, f.typ, allowed)
}

// setParam sets v, a field checkParamType accepts, from the values its
// location holds: all of them for a slice, else the first. An empty value
// leaves a number or boolean zero.
func setParam(v reflect.Value, values []string) error {
	if v.Kind() == reflect.Slice && !implementsAny(v.Type(), textMethodInterfaces) {
		s := reflect.MakeSlice(v.Type(), len(values), len(values))
		for i, raw := range values {
			if err := setScalar(s.Index(i), raw); err != nil {
				return err
			}
		}
		v.Set(s)
		return nil
	}
	return setScalar(v, values[0])
}

func setScalar(v reflect.Value, raw string) error {
	// A type with text methods parses its own text: time.Time takes RFC 3339.
	if u, ok := v.Addr().Interface().(encoding.TextUnmarshaler); ok {
		if raw == "" {
			return nil
		}
		if err := u.UnmarshalText([]byte(raw)); err != nil {
			return fmt.Errorf("%q is not a %s: %v", raw, v.Type(), err)
		}
		return nil
	}
	if v.Kind() == reflect.String {
		v.SetString(raw)
		return nil
	}
	if raw == "" {
		return nil
	}
	switch v.Kind() {
	case reflect.Bool:
		b, err := strconv.ParseBool(raw)
		if err != nil {
			return fmt.Errorf("%q is not a boolean", raw)
		}
		v.SetBool(b)
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		n, err := strconv.ParseInt(raw, 10, v.Type().Bits())
		if err != nil {
			return fmt.Errorf("%q is not an integer of %d bits", raw, v.Type().Bits())
		}
		v.SetInt(n)
	case reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64:
		n, err := strconv.ParseUint(raw, 10, v.Type().Bits())
		if err != nil {
			return fmt.Errorf("%q is not an unsigned integer of %d bits", raw, v.Type().Bits())
		}
		v.SetUint(n)
	case reflect.Float32, reflect.Float64:
		n, err := strconv.ParseFloat(raw, v.Type().Bits())
		if err != nil {
			return fmt.Errorf("%q is not a number", raw)
		}
		v.SetFloat(n)
	default:
		return fmt.Errorf("a %s cannot be parsed from text", v.Type())
	}
	return nil
}

// formatParam is the text form of v, a field checkParamType accepts: one
// value for a scalar, one per element for a slice.
func formatParam(v reflect.Value) []string {
	if v.Kind() == reflect.Slice && !implementsAny(v.Type(), textMethodInterfaces) {
		out := make([]string, v.Len())
		for i := range out {
			out[i] = formatScalar(v.Index(i))
		}
		return out
	}
	return []string{formatScalar(v)}
}

func formatScalar(v reflect.Value) string {
	if v.CanInterface() {
		if m, ok := v.Interface().(encoding.TextMarshaler); ok {
			if b, err := m.MarshalText(); err == nil {
				return string(b)
			}
		} else if v.CanAddr() {
			if m, ok := v.Addr().Interface().(encoding.TextMarshaler); ok {
				if b, err := m.MarshalText(); err == nil {
					return string(b)
				}
			}
		}
	}
	switch v.Kind() {
	case reflect.String:
		return v.String()
	case reflect.Bool:
		return strconv.FormatBool(v.Bool())
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		return strconv.FormatInt(v.Int(), 10)
	case reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64:
		return strconv.FormatUint(v.Uint(), 10)
	case reflect.Float32, reflect.Float64:
		return strconv.FormatFloat(v.Float(), 'g', -1, v.Type().Bits())
	}
	return fmt.Sprint(v.Interface())
}
