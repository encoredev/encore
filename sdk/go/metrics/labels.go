package metrics

import (
	"fmt"
	"math"
	"reflect"
	"slices"
	"strings"
	"sync"
	"unicode"
	"unsafe"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/metric"
)

// labels maps a label struct's fields to OpenTelemetry attributes using field
// offsets computed once via reflection per metric group.
type labels[L any] struct {
	// fields are sorted by key to match attribute.Set ordering.
	fields []labelField
}

type labelField struct {
	key    attribute.Key
	kind   reflect.Kind
	offset uintptr
}

// newLabels inspects L and panics unless L is a struct whose fields are
// strings, bools, or integers with distinct snake_case names.
func newLabels[L any]() *labels[L] {
	t := reflect.TypeFor[L]()
	if t.Kind() != reflect.Struct {
		panic(fmt.Sprintf("metrics: label type %v must be a struct", t))
	}
	fields := make([]labelField, 0, t.NumField())
	for i := range t.NumField() {
		f := t.Field(i)
		switch f.Type.Kind() {
		case reflect.String, reflect.Bool,
			reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64,
			reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64:
		default:
			panic(fmt.Sprintf("metrics: label field %s on %v has unsupported type %v (must be string, bool, or integer)", f.Name, t, f.Type))
		}
		fields = append(fields, labelField{
			key:    attribute.Key(snakeCase(f.Name)),
			kind:   f.Type.Kind(),
			offset: f.Offset,
		})
	}
	slices.SortFunc(fields, func(a, b labelField) int { return strings.Compare(string(a.key), string(b.key)) })
	for i := 1; i < len(fields); i++ {
		if fields[i].key == fields[i-1].key {
			panic(fmt.Sprintf("metrics: duplicate label name %q on %v", fields[i].key, t))
		}
	}
	return &labels[L]{fields: fields}
}

// option converts l into a measurement attribute option.
func (ls *labels[L]) option(l *L) metric.MeasurementOption {
	p := unsafe.Pointer(l)
	kvs := make([]attribute.KeyValue, len(ls.fields))
	for i, f := range ls.fields {
		v := unsafe.Add(p, f.offset)
		var value attribute.Value
		switch f.kind {
		case reflect.String:
			value = attribute.StringValue(*(*string)(v))
		case reflect.Bool:
			value = attribute.BoolValue(*(*bool)(v))
		case reflect.Int:
			value = attribute.Int64Value(int64(*(*int)(v)))
		case reflect.Int8:
			value = attribute.Int64Value(int64(*(*int8)(v)))
		case reflect.Int16:
			value = attribute.Int64Value(int64(*(*int16)(v)))
		case reflect.Int32:
			value = attribute.Int64Value(int64(*(*int32)(v)))
		case reflect.Int64:
			value = attribute.Int64Value(*(*int64)(v))
		case reflect.Uint:
			value = uintValue(uint64(*(*uint)(v)))
		case reflect.Uint8:
			value = attribute.Int64Value(int64(*(*uint8)(v)))
		case reflect.Uint16:
			value = attribute.Int64Value(int64(*(*uint16)(v)))
		case reflect.Uint32:
			value = attribute.Int64Value(int64(*(*uint32)(v)))
		case reflect.Uint64:
			value = uintValue(*(*uint64)(v))
		}
		kvs[i] = attribute.KeyValue{Key: f.key, Value: value}
	}
	return metric.WithAttributeSet(attribute.NewSet(kvs...))
}

// uintValue converts u to an int64 attribute, clamping at math.MaxInt64
// because OpenTelemetry attributes do not support uint64.
func uintValue(u uint64) attribute.Value {
	return attribute.Int64Value(int64(min(u, math.MaxInt64)))
}

// snakeCase converts a Go identifier to snake_case (for example, UserID ->
// user_id, HTTPStatus -> http_status).
func snakeCase(name string) string {
	runes := []rune(name)
	var b strings.Builder
	for i, r := range runes {
		if unicode.IsUpper(r) && i > 0 {
			prev := runes[i-1]
			nextLower := i+1 < len(runes) && unicode.IsLower(runes[i+1])
			if unicode.IsLower(prev) || unicode.IsDigit(prev) || unicode.IsUpper(prev) && nextLower {
				b.WriteByte('_')
			}
		}
		b.WriteRune(unicode.ToLower(r))
	}
	return b.String()
}

// maxCachedLabels caps the number of label handles cached per metric group.
var maxCachedLabels = 1000

// handles caches metric handles for the first maxCachedLabels distinct label
// combinations; beyond that limit, each With call creates a fresh handle.
type handles[L comparable, H any] struct {
	mu sync.RWMutex
	m  map[L]H
}

// get returns the cached handle for l or creates one with make.
func (hs *handles[L, H]) get(l L, make func(*L) H) H {
	hs.mu.RLock()
	h, ok := hs.m[l]
	hs.mu.RUnlock()
	if ok {
		return h
	}
	key := l
	h = make(&key)
	hs.mu.Lock()
	defer hs.mu.Unlock()
	if kept, ok := hs.m[l]; ok {
		return kept
	}
	if len(hs.m) < maxCachedLabels {
		if hs.m == nil {
			hs.m = map[L]H{}
		}
		hs.m[l] = h
	}
	return h
}
