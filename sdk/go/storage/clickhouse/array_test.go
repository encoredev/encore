package clickhouse

import (
	"math"
	"reflect"
	"testing"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

func TestNumericArrayColumns(t *testing.T) {
	for _, tc := range []struct {
		name string
		vals any
	}{
		{"Float32", []float32{-1.25, 0, 3.5}},
		{"Float64", []float64{math.SmallestNonzeroFloat64, math.Inf(-1)}},
		{"Int64", []int64{math.MinInt64, 1}},
		{"UInt64", []uint64{0, math.MaxUint64}},
		{"empty", []float32{}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			e := newEncoder()
			if err := e.value(tc.vals); err != nil {
				t.Fatal(err)
			}
			wantAny := decode(t, e.b).native()
			e.uint(42)
			r := &Rows{h: new(sdkcore.ClickHouseRows), batch: e.b, left: 1, done: true, cols: []string{"v", "id"}, types: []string{"Array", "UInt64"}}
			if !r.Next() {
				t.Fatal(r.Err())
			}
			var id uint64
			var first reflect.Value
			for i := range 2 {
				dst := reflect.New(reflect.TypeOf(tc.vals))
				if err := r.Scan(dst.Interface(), &id); err != nil {
					t.Fatal(err)
				}
				if got := dst.Elem().Interface(); !reflect.DeepEqual(got, tc.vals) || id != 42 {
					t.Fatalf("got %v and %d", got, id)
				}
				if i == 0 {
					first = dst.Elem()
				} else if first.Len() > 0 && first.Pointer() == dst.Elem().Pointer() {
					t.Fatal("scans share a slice")
				}
			}
			var got any
			if err := r.Scan(&got, nil); err != nil || !reflect.DeepEqual(got, wantAny) {
				t.Fatalf("scan into any got %#v, %v, want %#v", got, err, wantAny)
			}
			if r.Next() || r.Err() != nil {
				t.Fatalf("expected end of rows, got %v", r.Err())
			}
			if !reflect.DeepEqual(first.Interface(), tc.vals) {
				t.Fatal("closing rows changed the result")
			}
		})
	}
}

func TestNumericArrayFallback(t *testing.T) {
	one := encoded(tagInt, le64(1))
	for _, tc := range []struct {
		b    []byte
		want any
	}{
		{encoded(tagArray, le32(2), one, one), []int32{1, 1}},
		{encoded(tagArray, le32(2), one, one), [2]int64{1, 1}},
		{encoded(tagArray, le32(2), one, encoded(tagNull)), []any{int64(1), nil}},
		{encoded(tagArray, le32(2), one, encoded(tagUInt, le64(2))), []any{int64(1), uint64(2)}},
	} {
		rd := &reader{b: tc.b}
		v := decodeColumn(rd)
		dst := reflect.New(reflect.TypeOf(tc.want))
		if err := scanColumn(&v, dst.Interface()); rd.bad || len(rd.b) != 0 || err != nil || !reflect.DeepEqual(dst.Elem().Interface(), tc.want) {
			t.Fatalf("got %#v, %v, want %#v", dst.Elem().Interface(), err, tc.want)
		}
	}
	for _, bad := range [][]byte{
		encoded(tagArray, le32(1), encoded(tagFloat32, []byte{1, 2, 3})),
		encoded(tagArray, le32(2), one, encoded(99, le64(1))),
		encoded(tagArray, le32(math.MaxUint32), one),
	} {
		rd := &reader{b: bad}
		decodeColumn(rd)
		if !rd.bad {
			t.Fatalf("accepted malformed array %x", bad)
		}
	}
}

func BenchmarkScanVector(b *testing.B) {
	e := newEncoder()
	if err := e.value(make([]float32, 1536)); err != nil {
		b.Fatal(err)
	}
	r := &Rows{cols: []string{"v"}, types: []string{"Array(Float32)"}}
	var dst []float32
	b.ReportAllocs()
	for b.Loop() {
		r.batch, r.left = e.b, 1
		if !r.Next() {
			b.Fatal(r.Err())
		}
		if err := r.Scan(&dst); err != nil {
			b.Fatal(err)
		}
	}
}

func TestNumericArrayAcrossRows(t *testing.T) {
	e := newEncoder()
	for _, v := range [][]int64{{-2, 3}, {4}} {
		if err := e.value(v); err != nil {
			t.Fatal(err)
		}
	}
	r := &Rows{h: new(sdkcore.ClickHouseRows), batch: e.b, left: 2, done: true, cols: []string{"v"}, types: []string{"Array(Int64)"}}
	var a, b []int64
	for _, dst := range []*[]int64{&a, &b} {
		if !r.Next() {
			t.Fatal(r.Err())
		}
		if err := r.Scan(dst); err != nil {
			t.Fatal(err)
		}
	}
	if !reflect.DeepEqual(a, []int64{-2, 3}) || !reflect.DeepEqual(b, []int64{4}) {
		t.Fatalf("got %v and %v", a, b)
	}
}
