package clickhouse

import (
	"encoding/binary"
	"math"
)

const arrayHeader = 5 // array tag and uint32 element count

// decodeColumn keeps a homogeneous numeric array in the row batch until
// Scan knows the destination type. Verify every tag here so Next still
// detects malformed data even when the caller skips this column.
func decodeColumn(rd *reader) value {
	if len(rd.b) > arrayHeader && rd.b[0] == tagArray {
		if size := numericArraySize(rd.b); size != 0 {
			return value{tag: tagArray, b: rd.take(size)}
		}
	}
	return decodeValue(rd, 0)
}

// An array is a tag and a count followed by individually tagged values.
// Nullable arrays, for example, can change tags partway through.
func numericArraySize(b []byte) int {
	n := int(binary.LittleEndian.Uint32(b[1:]))
	tag := b[arrayHeader]
	var stride int
	switch tag {
	case tagFloat32:
		stride = 5
	case tagInt, tagUInt, tagFloat64:
		stride = 9
	default:
		return 0
	}
	if n <= 0 || n > (len(b)-arrayHeader)/stride {
		return 0
	}
	end := arrayHeader + n*stride
	for i := arrayHeader + stride; i < end; i += stride {
		if b[i] != tag {
			return 0
		}
	}
	return end
}

// scanNumericArray reads the verified elements directly into a fresh
// slice. Other conversions use the ordinary decoder and scan rules.
func scanNumericArray(b []byte, dest any) bool {
	tag := b[0]
	switch d := dest.(type) {
	case *[]float32:
		if d == nil || tag != tagFloat32 {
			return false
		}
		s := make([]float32, len(b)/5)
		for i := range s {
			s[i] = math.Float32frombits(binary.LittleEndian.Uint32(b[5*i+1:]))
		}
		*d = s
	case *[]float64:
		if d == nil || tag != tagFloat64 {
			return false
		}
		s := make([]float64, len(b)/9)
		for i := range s {
			s[i] = math.Float64frombits(binary.LittleEndian.Uint64(b[9*i+1:]))
		}
		*d = s
	case *[]int64:
		if d == nil || tag != tagInt {
			return false
		}
		s := make([]int64, len(b)/9)
		for i := range s {
			s[i] = int64(binary.LittleEndian.Uint64(b[9*i+1:]))
		}
		*d = s
	case *[]uint64:
		if d == nil || tag != tagUInt {
			return false
		}
		s := make([]uint64, len(b)/9)
		for i := range s {
			s[i] = binary.LittleEndian.Uint64(b[9*i+1:])
		}
		*d = s
	default:
		return false
	}
	return true
}

// Once a different destination needs the ordinary representation, keep
// it for subsequent scans of this column.
func scanColumn(v *value, dest any) error {
	if v.tag == tagArray && v.b != nil {
		if scanNumericArray(v.b[arrayHeader:], dest) {
			return nil
		}
		*v = decodeValue(&reader{b: v.b}, 0)
	}
	return scan(*v, dest)
}
