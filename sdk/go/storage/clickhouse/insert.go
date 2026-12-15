package clickhouse

import (
	"fmt"
	"reflect"
	"slices"
	"strings"
	"sync"
)

// field describes a struct field mapped to a ClickHouse column for inserts.
type field struct {
	column string
	index  []int
	// omitEmpty omits zero values so ClickHouse applies the column's default.
	omitEmpty bool
	// Built-in scalar types have no custom encodings or methods.
	builtin bool
}

var fieldsCache sync.Map // reflect.Type → []field

// fieldsOf returns the column mappings for struct type t as described by [Database.Insert].
func fieldsOf(t reflect.Type) []field {
	if f, ok := fieldsCache.Load(t); ok {
		return f.([]field)
	}
	var out []field
	seen := map[string]bool{}
	var walk func(t reflect.Type, index []int, depth int)
	walk = func(t reflect.Type, index []int, depth int) {
		for i := range t.NumField() {
			sf := t.Field(i)
			name, tagged, omitEmpty := columnName(sf)
			if name == "-" {
				continue
			}
			idx := append(slices.Clone(index), i)
			ft := sf.Type
			if ft.Kind() == reflect.Pointer {
				ft = ft.Elem()
			}
			// Flatten untagged exported embedded structs (unexported ones cannot be read).
			if sf.Anonymous && !tagged && ft.Kind() == reflect.Struct && depth < 8 {
				if !sf.IsExported() {
					continue
				}
				walk(ft, idx, depth+1)
				continue
			}
			if !sf.IsExported() {
				continue
			}
			if seen[name] {
				continue
			}
			seen[name] = true
			builtin := sf.Type.PkgPath() == "" && sf.Type.Name() != "" && sf.Type.Kind() != reflect.Interface
			out = append(out, field{column: name, index: idx, omitEmpty: omitEmpty, builtin: builtin})
		}
	}
	walk(t, nil, 0)
	fieldsCache.Store(t, out)
	return out
}

// columnName returns the mapped column name for sf, whether it was explicitly
// tagged, and whether omitempty was set.
func columnName(sf reflect.StructField) (name string, tagged, omitEmpty bool) {
	for _, key := range []string{"ch", "json"} {
		tag, ok := sf.Tag.Lookup(key)
		if !ok {
			continue
		}
		name, opts, _ := strings.Cut(tag, ",")
		omit := slices.Contains(strings.Split(opts, ","), "omitempty")
		if name != "" {
			return name, true, omit
		}
		if omit {
			return sf.Name, false, true
		}
	}
	return sf.Name, false, false
}

// fieldValue reads a struct field, returning false for a nil embedded pointer.
func fieldValue(v reflect.Value, index []int) (reflect.Value, bool) {
	v = v.Field(index[0])
	for _, x := range index[1:] {
		if v.Kind() == reflect.Pointer {
			if v.IsNil() {
				return reflect.Value{}, false
			}
			v = v.Elem()
		}
		v = v.Field(x)
	}
	return v, true
}

// encodeRows serializes rows into the runtime's insert format (column list
// followed by row values) and returns the encoded bytes and row count.
func encodeRows(rows any) ([]byte, int, error) {
	rv := reflect.ValueOf(rows)
	if rv.Kind() != reflect.Slice && rv.Kind() != reflect.Array {
		return nil, 0, invalid(fmt.Sprintf("rows must be a slice of structs or map[string]any, got %T", rows))
	}
	n := rv.Len()
	if n == 0 {
		return nil, 0, nil
	}

	t := rv.Type().Elem()
	if t.Kind() == reflect.Struct {
		return encodeStructRows(rv, fieldsOf(t))
	}
	if t.Kind() == reflect.Pointer && t.Elem().Kind() == reflect.Struct {
		// Fall back for nil rows to preserve validation error order.
		for i := range n {
			if rv.Index(i).IsNil() {
				return encodeDynamicRows(rv)
			}
		}
		return encodeStructRows(rv, fieldsOf(t.Elem()))
	}

	return encodeDynamicRows(rv)
}

func encodeDynamicRows(rv reflect.Value) ([]byte, int, error) {
	n := rv.Len()
	// Collect values per row and build the ordered union of column names.
	var columns []string
	index := map[string]int{}
	add := func(col string) int {
		if i, ok := index[col]; ok {
			return i
		}
		index[col] = len(columns)
		columns = append(columns, col)
		return len(columns) - 1
	}
	type cell struct {
		col int
		v   reflect.Value
	}
	cells := make([][]cell, n)
	for i := range n {
		row := rv.Index(i)
		for row.Kind() == reflect.Interface || row.Kind() == reflect.Pointer {
			if row.IsNil() {
				return nil, 0, invalid(fmt.Sprintf("row %d is nil", i))
			}
			row = row.Elem()
		}
		switch row.Kind() {
		case reflect.Struct:
			for _, f := range fieldsOf(row.Type()) {
				v, ok := fieldValue(row, f.index)
				if !ok || (f.omitEmpty && v.IsZero()) {
					// Omit from this row so ClickHouse uses the column default.
					add(f.column)
					continue
				}
				cells[i] = append(cells[i], cell{add(f.column), v})
			}
		case reflect.Map:
			if row.Type().Key().Kind() != reflect.String {
				return nil, 0, invalid(fmt.Sprintf("row %d has type %s: row maps must have string keys", i, row.Type()))
			}
			keys := row.MapKeys()
			slices.SortFunc(keys, compareKeys)
			for _, k := range keys {
				cells[i] = append(cells[i], cell{add(k.String()), row.MapIndex(k)})
			}
		default:
			return nil, 0, invalid(fmt.Sprintf("row %d has type %s: expected a struct or map[string]any", i, row.Type()))
		}
	}
	if len(columns) == 0 {
		return nil, 0, invalid("rows contain no columns")
	}

	e := newEncoder()
	e.u32(uint32(len(columns)))
	for _, c := range columns {
		e.str(c)
	}
	e.u32(uint32(n))
	values := make([]reflect.Value, len(columns))
	for i, row := range cells {
		clear(values)
		for _, c := range row {
			values[c.col] = c.v
		}
		for col, v := range values {
			if !v.IsValid() {
				// Column absent in this row: ClickHouse applies its default.
				e.u8(tagAbsent)
				continue
			}
			if err := e.reflected(v); err != nil {
				return nil, 0, invalid(fmt.Sprintf("row %d, column %q: %v", i, columns[col], err))
			}
		}
	}
	return e.b, n, nil
}

// encodeStructRows writes the columns once and streams the values in field
// order. Every row has the same columns, even when some values are absent.
func encodeStructRows(rows reflect.Value, fields []field) ([]byte, int, error) {
	if len(fields) == 0 {
		return nil, 0, invalid("rows contain no columns")
	}

	n := rows.Len()
	e := newEncoder()
	e.u32(uint32(len(fields)))
	for _, f := range fields {
		e.str(f.column)
	}
	e.u32(uint32(n))
	start := len(e.b)
	for i := range n {
		row := reflect.Indirect(rows.Index(i))
		if !row.IsValid() {
			return nil, 0, invalid(fmt.Sprintf("row %d is nil", i))
		}
		for j := range fields {
			f := &fields[j]
			v, ok := fieldValue(row, f.index)
			if !ok || (f.omitEmpty && v.IsZero()) {
				e.u8(tagAbsent)
				continue
			}
			var err error
			if f.builtin {
				err = e.byKind(v)
			} else {
				err = e.reflected(v)
			}
			if err != nil {
				return nil, 0, invalid(fmt.Sprintf("row %d, column %q: %v", i, f.column, err))
			}
		}
		// Use the first row as a size hint, capped to limit over-allocation
		// when it contains unusually large values.
		if i == 0 && n > 1 {
			size := min(len(e.b)-start, 16*len(fields))
			e.b = slices.Grow(e.b, (n-1)*size)
		}
	}
	return e.b, n, nil
}
