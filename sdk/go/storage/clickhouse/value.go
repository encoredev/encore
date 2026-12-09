package clickhouse

import (
	"encoding/json/jsontext"
	"fmt"
	"math"
	"math/big"
	"net/netip"
	"strconv"
	"sync"
	"time"
)

// value is one decoded ClickHouse value: the runtime's Value.
type value struct {
	tag uint8
	// i holds Int, Date (days), DateTime (seconds), DateTime64 and Time64
	// (ticks), and Time (seconds); u holds UInt, Bool (0 or 1).
	i int64
	u uint64
	f float64
	// big holds Int128, UInt128 and BigInt.
	big *big.Int
	// b holds the bytes of String, the text of BigInt, Decimal, Enum and
	// JSON, and the bytes of UUID and the IPs.
	b []byte
	// precision and tz are those of DateTime64, Time64 and DateTime.
	precision uint8
	tz        string
	// items holds Array and Tuple elements, and Map keys and values,
	// alternately.
	items []value
}

// decodeValue reads one value. Reading past the end, or an unknown tag,
// sets rd.bad.
func decodeValue(rd *reader, depth int) value {
	if depth > maxDepth {
		rd.bad = true
		return value{}
	}
	v := value{tag: rd.u8()}
	switch v.tag {
	case tagNull:
	case tagBool:
		v.u = uint64(rd.u8())
	case tagInt, tagTime:
		v.i = int64(rd.u64())
	case tagUInt:
		v.u = rd.u64()
	case tagInt128, tagUInt128:
		b := rd.take(16)
		if b == nil {
			return v
		}
		// Little-endian two's complement to big.Int.
		be := make([]byte, 16)
		for i := range 16 {
			be[i] = b[15-i]
		}
		n := new(big.Int).SetBytes(be)
		if v.tag == tagInt128 && be[0]&0x80 != 0 {
			n.Sub(n, new(big.Int).Lsh(big.NewInt(1), 128))
		}
		v.big = n
	case tagBigInt:
		v.b = rd.bytes()
		n, ok := new(big.Int).SetString(string(v.b), 10)
		if !ok {
			rd.bad = true
		}
		v.big = n
	case tagFloat32:
		v.f = float64(math.Float32frombits(rd.u32()))
	case tagFloat64:
		v.f = math.Float64frombits(rd.u64())
	case tagDecimal, tagString, tagEnum, tagJSON:
		v.b = rd.bytes()
	case tagUUID, tagIPv6:
		v.b = rd.take(16)
	case tagIPv4:
		v.b = rd.take(4)
	case tagDate:
		v.i = int64(int32(rd.u32()))
	case tagDateTime:
		v.i = int64(rd.u64())
		v.tz = rd.str()
	case tagDateTime64:
		v.i = int64(rd.u64())
		v.precision = rd.u8()
		v.tz = rd.str()
	case tagTime64:
		v.i = int64(rd.u64())
		v.precision = rd.u8()
	case tagArray, tagTuple, tagMap:
		n := int(rd.u32())
		if v.tag == tagMap {
			n *= 2
		}
		if n > len(rd.b) {
			rd.bad = true
			return v
		}
		v.items = make([]value, n)
		for i := range v.items {
			v.items[i] = decodeValue(rd, depth+1)
		}
	default:
		rd.bad = true
	}
	return v
}

func (v value) isNull() bool { return v.tag == tagNull }

// typeName names the value's kind in errors.
func (v value) typeName() string {
	switch v.tag {
	case tagNull:
		return "NULL"
	case tagBool:
		return "Bool"
	case tagInt:
		return "a signed integer"
	case tagUInt:
		return "an unsigned integer"
	case tagInt128:
		return "Int128"
	case tagUInt128:
		return "UInt128"
	case tagBigInt:
		return "a 256-bit integer"
	case tagFloat32:
		return "Float32"
	case tagFloat64:
		return "Float64"
	case tagDecimal:
		return "Decimal"
	case tagString:
		return "String"
	case tagUUID:
		return "UUID"
	case tagDate:
		return "Date"
	case tagDateTime:
		return "DateTime"
	case tagDateTime64:
		return "DateTime64"
	case tagTime:
		return "Time"
	case tagTime64:
		return "Time64"
	case tagEnum:
		return "Enum"
	case tagIPv4:
		return "IPv4"
	case tagIPv6:
		return "IPv6"
	case tagArray:
		return "Array"
	case tagTuple:
		return "Tuple"
	case tagMap:
		return "Map"
	case tagJSON:
		return "JSON"
	}
	return "an unknown value"
}

var (
	locationsMu sync.Mutex
	locations   = map[string]*time.Location{}
)

// location is the time zone named tz: UTC for none, or one Go doesn't know.
func location(tz string) *time.Location {
	if tz == "" || tz == "UTC" {
		return time.UTC
	}
	locationsMu.Lock()
	defer locationsMu.Unlock()
	if loc, ok := locations[tz]; ok {
		return loc
	}
	loc, err := time.LoadLocation(tz)
	if err != nil {
		loc = time.UTC
	}
	locations[tz] = loc
	return loc
}

// pow10 is 10^n for n up to 18.
func pow10(n uint8) int64 {
	p := int64(1)
	for range min(n, 18) {
		p *= 10
	}
	return p
}

// time is the value's instant: a Date's midnight in UTC, a DateTime's in
// its column's zone (UTC for none).
func (v value) time() (time.Time, bool) {
	switch v.tag {
	case tagDate:
		return time.Unix(v.i*86400, 0).UTC(), true
	case tagDateTime:
		return time.Unix(v.i, 0).In(location(v.tz)), true
	case tagDateTime64:
		scale := pow10(v.precision)
		secs := v.i / scale
		frac := v.i % scale
		if frac < 0 {
			secs--
			frac += scale
		}
		var nanos int64
		if v.precision <= 9 {
			nanos = frac * pow10(9-v.precision)
		} else {
			nanos = frac / pow10(v.precision-9)
		}
		return time.Unix(secs, nanos).In(location(v.tz)), true
	}
	return time.Time{}, false
}

// duration is a Time's or Time64's.
func (v value) duration() (time.Duration, bool) {
	switch v.tag {
	case tagTime:
		return time.Duration(v.i) * time.Second, true
	case tagTime64:
		if v.precision <= 9 {
			return time.Duration(v.i * pow10(9-v.precision)), true
		}
		return time.Duration(v.i / pow10(v.precision-9)), true
	}
	return 0, false
}

func (v value) addr() (netip.Addr, bool) {
	switch v.tag {
	case tagIPv4:
		return netip.AddrFrom4([4]byte(v.b)), true
	case tagIPv6:
		return netip.AddrFrom16([16]byte(v.b)), true
	}
	return netip.Addr{}, false
}

// uuidText is a UUID's hyphenated form.
func uuidText(b []byte) string {
	const hex = "0123456789abcdef"
	out := make([]byte, 0, 36)
	for i, c := range b {
		if i == 4 || i == 6 || i == 8 || i == 10 {
			out = append(out, '-')
		}
		out = append(out, hex[c>>4], hex[c&0xf])
	}
	return string(out)
}

// bigInt is an integer value as a big.Int.
func (v value) bigInt() (*big.Int, bool) {
	switch v.tag {
	case tagInt:
		return big.NewInt(v.i), true
	case tagUInt:
		return new(big.Int).SetUint64(v.u), true
	case tagInt128, tagUInt128, tagBigInt:
		return new(big.Int).Set(v.big), true
	}
	return nil, false
}

// text is a scalar's text: a string's bytes, a number's decimal form, a
// UUID's or IP's usual form, a timestamp in RFC 3339, a Date's
// 2006-01-02. Not for composites.
func (v value) text() ([]byte, bool) {
	switch v.tag {
	case tagString, tagDecimal, tagEnum, tagJSON, tagBigInt:
		return v.b, true
	case tagBool:
		return strconv.AppendBool(nil, v.u != 0), true
	case tagInt:
		return strconv.AppendInt(nil, v.i, 10), true
	case tagUInt:
		return strconv.AppendUint(nil, v.u, 10), true
	case tagInt128, tagUInt128:
		return []byte(v.big.String()), true
	case tagFloat32:
		return strconv.AppendFloat(nil, v.f, 'g', -1, 32), true
	case tagFloat64:
		return strconv.AppendFloat(nil, v.f, 'g', -1, 64), true
	case tagUUID:
		return []byte(uuidText(v.b)), true
	case tagIPv4, tagIPv6:
		a, _ := v.addr()
		return []byte(a.String()), true
	case tagDate:
		t, _ := v.time()
		return []byte(t.Format(time.DateOnly)), true
	case tagDateTime, tagDateTime64:
		t, _ := v.time()
		return []byte(t.Format(time.RFC3339Nano)), true
	case tagTime, tagTime64:
		d, _ := v.duration()
		return []byte(d.String()), true
	}
	return nil, false
}

// native is the value as Scan gives it to an *any: see [Rows.Scan].
func (v value) native() any {
	switch v.tag {
	case tagNull:
		return nil
	case tagBool:
		return v.u != 0
	case tagInt:
		return v.i
	case tagUInt:
		return v.u
	case tagInt128, tagUInt128, tagBigInt:
		return new(big.Int).Set(v.big)
	case tagFloat32:
		return float32(v.f)
	case tagFloat64:
		return v.f
	case tagDecimal, tagString, tagEnum:
		return string(v.b)
	case tagUUID:
		return uuidText(v.b)
	case tagDate, tagDateTime, tagDateTime64:
		t, _ := v.time()
		return t
	case tagTime, tagTime64:
		d, _ := v.duration()
		return d
	case tagIPv4, tagIPv6:
		a, _ := v.addr()
		return a
	case tagJSON:
		return jsontext.Value(append([]byte(nil), v.b...))
	case tagArray, tagTuple:
		out := make([]any, len(v.items))
		for i, item := range v.items {
			out[i] = item.native()
		}
		return out
	case tagMap:
		stringKeys := true
		for i := 0; i < len(v.items); i += 2 {
			if t := v.items[i].tag; t != tagString && t != tagEnum {
				stringKeys = false
				break
			}
		}
		if stringKeys {
			out := make(map[string]any, len(v.items)/2)
			for i := 0; i < len(v.items); i += 2 {
				out[string(v.items[i].b)] = v.items[i+1].native()
			}
			return out
		}
		out := make(map[any]any, len(v.items)/2)
		for i := 0; i < len(v.items); i += 2 {
			k := v.items[i].native()
			switch kk := k.(type) {
			case *big.Int:
				k = kk.String()
			case []any, map[string]any, map[any]any, jsontext.Value:
				k = fmt.Sprint(kk)
			}
			out[k] = v.items[i+1].native()
		}
		return out
	}
	return nil
}

// driverValue is the value as a sql.Scanner is given it: one of the
// database/sql/driver value types where there is one.
func (v value) driverValue() any {
	switch v.tag {
	case tagUInt:
		if v.u <= math.MaxInt64 {
			return int64(v.u)
		}
		return strconv.FormatUint(v.u, 10)
	case tagInt128, tagUInt128, tagBigInt:
		if v.big.IsInt64() {
			return v.big.Int64()
		}
		return v.big.String()
	case tagFloat32:
		return v.f
	case tagUUID, tagIPv4, tagIPv6:
		t, _ := v.text()
		return string(t)
	case tagTime, tagTime64:
		d, _ := v.duration()
		return int64(d)
	case tagJSON:
		return append([]byte(nil), v.b...)
	}
	return v.native()
}

// decodeColumns reads the columns' encoding: the query id, and each
// column's name and type.
func decodeColumns(b []byte) (queryID string, names, types []string, err error) {
	rd := &reader{b: b}
	queryID = rd.str()
	n := int(rd.u32())
	if n > len(rd.b) {
		return "", nil, nil, errMalformed
	}
	names = make([]string, n)
	types = make([]string, n)
	for i := range n {
		names[i] = rd.str()
		types[i] = rd.str()
	}
	if rd.bad || len(rd.b) != 0 {
		return "", nil, nil, errMalformed
	}
	return queryID, names, types, nil
}
