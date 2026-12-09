package clickhouse

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"encoding/binary"
	"encoding/json/jsontext"
	"errors"
	"math"
	"math/big"
	"net"
	"net/netip"
	"reflect"
	"testing"
	"time"
)

// roundTrip encodes v as a parameter is, and decodes it as a row's value.
func roundTrip(t *testing.T, v any) value {
	t.Helper()
	e := newEncoder()
	if err := e.value(v); err != nil {
		t.Fatalf("encode %#v: %v", v, err)
	}
	rd := &reader{b: e.b}
	got := decodeValue(rd, 0)
	if rd.bad || len(rd.b) != 0 {
		t.Fatalf("decode %#v: malformed (%x)", v, e.b)
	}
	return got
}

type mood string

type valuer struct{ s string }

func (v valuer) Value() (driver.Value, error) { return "v:" + v.s, nil }

type uuidType [16]byte

func (u uuidType) MarshalText() ([]byte, error) { return []byte("text-form"), nil }

func TestParamsEncode(t *testing.T) {
	at := time.Date(2026, 11, 16, 12, 30, 0, 123456789, time.FixedZone("x", 3600))
	var nilPtr *int
	five := 5
	cases := []struct {
		in   any
		want any // the decoded value's native form
	}{
		{nil, nil},
		{nilPtr, nil},
		{&five, int64(5)},
		{true, true},
		{int8(-3), int64(-3)},
		{uint16(7), uint64(7)},
		{uint64(math.MaxUint64), uint64(math.MaxUint64)},
		{float32(1.5), float32(1.5)},
		{2.25, 2.25},
		{"hi", "hi"},
		{mood("happy"), "happy"},
		{[]byte{0, 1}, "\x00\x01"},
		{at, at.Truncate(time.Microsecond).UTC()},
		{[16]byte{0x6b, 0xa7, 0xb8, 0x10}, "6ba7b810-0000-0000-0000-000000000000"},
		{net.ParseIP("10.0.0.1"), netip.MustParseAddr("10.0.0.1")},
		{netip.MustParseAddr("::1"), netip.MustParseAddr("::1")},
		{valuer{"x"}, "v:x"},
		{jsontext.Value(`{"a":1}`), jsontext.Value(`{"a":1}`)},
		{[]int{1, 2}, []any{int64(1), int64(2)}},
		{map[string]int{"b": 2, "a": 1}, map[string]any{"a": int64(1), "b": int64(2)}},
	}
	for _, c := range cases {
		got := roundTrip(t, c.in).native()
		if !reflect.DeepEqual(got, c.want) {
			t.Errorf("%#v: got %#v, want %#v", c.in, got, c.want)
		}
	}

	big := new(big.Int).Lsh(big.NewInt(1), 100)
	if got := roundTrip(t, big); got.tag != tagBigInt || got.big.Cmp(big) != 0 {
		t.Errorf("big.Int: got %#v", got)
	}
	// [16]byte is a UUID's bytes, before a type's text form.
	if got := roundTrip(t, uuidType{1}); got.tag != tagUUID {
		t.Errorf("uuidType: got tag %d", got.tag)
	}

	e := newEncoder()
	if err := e.value(struct{ A int }{1}); err == nil {
		t.Error("a struct encoded")
	}
	deep := []any{}
	for range 100 {
		deep = []any{deep}
	}
	if err := newEncoder().value(deep); err == nil {
		t.Error("a value nested 100 deep encoded")
	}
}

// encoded is what the runtime sends for each kind of value, built by hand
// as the core's ffi/clickhouse.rs documents it.
func encoded(tag uint8, payload ...[]byte) []byte {
	b := []byte{tag}
	for _, p := range payload {
		b = append(b, p...)
	}
	return b
}

func le32(v uint32) []byte { return binary.LittleEndian.AppendUint32(nil, v) }
func le64(v uint64) []byte { return binary.LittleEndian.AppendUint64(nil, v) }
func str(s string) []byte  { return append(le32(uint32(len(s))), s...) }

func decode(t *testing.T, b []byte) value {
	t.Helper()
	rd := &reader{b: b}
	v := decodeValue(rd, 0)
	if rd.bad || len(rd.b) != 0 {
		t.Fatalf("malformed: %x", b)
	}
	return v
}

func TestRowValuesDecode(t *testing.T) {
	i128 := make([]byte, 16)
	for i := range i128 {
		i128[i] = 0xff // -1
	}
	u128 := make([]byte, 16)
	u128[15] = 0x80 // 2^127
	uuid := []byte{0x6b, 0xa7, 0xb8, 0x10, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8}
	stockholm, err := time.LoadLocation("Europe/Stockholm")
	if err != nil {
		t.Fatal(err)
	}
	cases := []struct {
		b    []byte
		want any
	}{
		{encoded(tagInt128, i128), big.NewInt(-1)},
		{encoded(tagUInt128, u128), new(big.Int).Lsh(big.NewInt(1), 127)},
		{encoded(tagBigInt, str("-57896044618658097711785492504343953926634992332820282019728792003956564819968")),
			func() *big.Int {
				n, _ := new(big.Int).SetString("-57896044618658097711785492504343953926634992332820282019728792003956564819968", 10)
				return n
			}()},
		{encoded(tagDecimal, str("12.30")), "12.30"},
		{encoded(tagUUID, uuid), "6ba7b810-9dad-11d1-80b4-00c04fd430c8"},
		{encoded(tagDate, le32(uint32(19675))), time.Date(2023, 11, 14, 0, 0, 0, 0, time.UTC)},
		{encoded(tagDate, le32(math.MaxUint32)), time.Date(1969, 12, 31, 0, 0, 0, 0, time.UTC)},
		{encoded(tagDateTime, le64(1_700_000_000), str("")), time.Unix(1_700_000_000, 0).UTC()},
		{encoded(tagDateTime64, le64(1_700_000_000_123), []byte{3}, str("Europe/Stockholm")),
			time.Unix(1_700_000_000, 123_000_000).In(stockholm)},
		{encoded(tagDateTime64, le64(uint64(-1500&0xffffffffffffffff)), []byte{3}, str("UTC")),
			time.Unix(-2, 500_000_000).UTC()},
		{encoded(tagTime, le64(90)), 90 * time.Second},
		{encoded(tagTime64, le64(1500), []byte{3}), 1500 * time.Millisecond},
		{encoded(tagEnum, str("happy")), "happy"},
		{encoded(tagIPv4, []byte{10, 0, 0, 1}), netip.MustParseAddr("10.0.0.1")},
		{encoded(tagTuple, le32(2), encoded(tagNull), encoded(tagBool, []byte{1})), []any{nil, true}},
		{encoded(tagMap, le32(1), encoded(tagUInt, le64(1)), encoded(tagString, str("x"))), map[any]any{uint64(1): "x"}},
		{encoded(tagJSON, str(`{"a":1}`)), jsontext.Value(`{"a":1}`)},
	}
	for _, c := range cases {
		got := decode(t, c.b).native()
		if !reflect.DeepEqual(got, c.want) {
			t.Errorf("%x: got %#v, want %#v", c.b, got, c.want)
		}
	}
	for _, bad := range [][]byte{{99}, encoded(tagString, le32(5)), encoded(tagArray, le32(math.MaxUint32))} {
		rd := &reader{b: bad}
		decodeValue(rd, 0)
		if !rd.bad {
			t.Errorf("%x decoded", bad)
		}
	}
}

func TestScanConverts(t *testing.T) {
	uuidBytes := []byte{0x6b, 0xa7, 0xb8, 0x10, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8}
	v := func(b []byte) value { return decode(t, b) }
	u8 := v(encoded(tagUInt, le64(200)))
	null := v(encoded(tagNull))

	var i8 int8
	if err := scan(u8, &i8); err == nil {
		t.Error("200 stored in an int8")
	}
	var i16 int16
	if err := scan(u8, &i16); err != nil || i16 != 200 {
		t.Errorf("int16: %v %v", i16, err)
	}
	var b bool
	if err := scan(v(encoded(tagUInt, le64(1))), &b); err != nil || !b {
		t.Errorf("bool from UInt8 1: %v %v", b, err)
	}
	var s string
	if err := scan(v(encoded(tagUUID, uuidBytes)), &s); err != nil || s != "6ba7b810-9dad-11d1-80b4-00c04fd430c8" {
		t.Errorf("uuid string: %q %v", s, err)
	}
	var arr [16]byte
	if err := scan(v(encoded(tagUUID, uuidBytes)), &arr); err != nil || arr[0] != 0x6b {
		t.Errorf("uuid array: %x %v", arr, err)
	}
	var ptr *string
	if err := scan(null, &ptr); err != nil || ptr != nil {
		t.Errorf("NULL into *string: %v %v", ptr, err)
	}
	if err := scan(v(encoded(tagString, str("x"))), &ptr); err != nil || ptr == nil || *ptr != "x" {
		t.Errorf("String into *string: %v %v", ptr, err)
	}
	if err := scan(null, &s); err == nil {
		t.Error("NULL stored in a string")
	}
	var ns sql.NullString
	if err := scan(null, &ns); err != nil || ns.Valid {
		t.Errorf("NULL into NullString: %v %v", ns, err)
	}
	var ni sql.NullInt64
	if err := scan(u8, &ni); err != nil || !ni.Valid || ni.Int64 != 200 {
		t.Errorf("UInt into NullInt64: %v %v", ni, err)
	}
	var f float64
	if err := scan(v(encoded(tagDecimal, str("12.5"))), &f); err != nil || f != 12.5 {
		t.Errorf("decimal float: %v %v", f, err)
	}
	var n big.Int
	if err := scan(v(encoded(tagInt, le64(uint64(1<<63-1)))), &n); err != nil || !n.IsInt64() {
		t.Errorf("big.Int: %v %v", n.String(), err)
	}
	var np *big.Int
	if err := scan(v(encoded(tagBigInt, str("123"))), &np); err != nil || np.Int64() != 123 {
		t.Errorf("*big.Int: %v %v", np, err)
	}
	var ip net.IP
	if err := scan(v(encoded(tagIPv4, []byte{1, 2, 3, 4})), &ip); err != nil || ip.String() != "1.2.3.4" {
		t.Errorf("net.IP: %v %v", ip, err)
	}
	var tm time.Time
	if err := scan(v(encoded(tagDate, le32(1))), &tm); err != nil || !tm.Equal(time.Date(1970, 1, 2, 0, 0, 0, 0, time.UTC)) {
		t.Errorf("time: %v %v", tm, err)
	}
	var d time.Duration
	if err := scan(v(encoded(tagTime, le64(2))), &d); err != nil || d != 2*time.Second {
		t.Errorf("duration: %v %v", d, err)
	}
	var ints []int32
	if err := scan(v(encoded(tagArray, le32(2), encoded(tagInt, le64(1)), encoded(tagInt, le64(2)))), &ints); err != nil || !reflect.DeepEqual(ints, []int32{1, 2}) {
		t.Errorf("[]int32: %v %v", ints, err)
	}
	var m map[string]*int
	if err := scan(v(encoded(tagMap, le32(1), encoded(tagString, str("k")), encoded(tagNull))), &m); err != nil || len(m) != 1 || m["k"] != nil {
		t.Errorf("map: %v %v", m, err)
	}
	var doc struct{ A int }
	if err := scan(v(encoded(tagJSON, str(`{"A":3}`))), &doc); err != nil || doc.A != 3 {
		t.Errorf("JSON struct: %v %v", doc, err)
	}
	var raw jsontext.Value
	if err := scan(v(encoded(tagJSON, str(`{"A":3}`))), &raw); err != nil || string(raw) != `{"A":3}` {
		t.Errorf("JSON raw: %s %v", raw, err)
	}
	var textual big.Float // implements encoding.TextUnmarshaler
	if err := scan(v(encoded(tagDecimal, str("1.25"))), &textual); err != nil || textual.String() != "1.25" {
		t.Errorf("TextUnmarshaler: %v %v", textual.String(), err)
	}
	if err := scan(u8, i16); err == nil {
		t.Error("scanned into a non-pointer")
	}
}

func TestArgs(t *testing.T) {
	a, err := parseArgs([]any{Param("id", 5), Settings{"max_threads": 2, "readonly": true}, QueryID("q1")})
	if err != nil {
		t.Fatal(err)
	}
	if a.queryID != "q1" {
		t.Errorf("query id %q", a.queryID)
	}
	rd := &reader{b: a.params}
	if n := rd.u32(); n != 1 || rd.str() != "id" || decodeValue(rd, 0).native() != int64(5) {
		t.Errorf("params %x", a.params)
	}
	rd = &reader{b: a.settings}
	if n := rd.u32(); n != 2 || rd.str() != "max_threads" || rd.str() != "2" || rd.str() != "readonly" || rd.str() != "1" {
		t.Errorf("settings %x", a.settings)
	}

	for _, bad := range [][]any{{5}, {Param("a", 1), Param("a", 2)}, {Param("", 1)}, {Settings{"x": struct{}{}}}} {
		_, err := parseArgs(bad)
		if !errors.Is(err, ErrInvalidArgument) {
			t.Errorf("%v: %v", bad, err)
		}
	}
	if a, err := parseArgs(nil); err != nil || a.params != nil || a.settings != nil {
		t.Errorf("no args: %v %v", a, err)
	}
}

type base struct {
	ID int `ch:"id"`
}

type event struct {
	base
	*Extra
	Name   string `json:"name,omitempty"`
	At     time.Time
	Hidden string `ch:"-"`
	secret string
}

type Extra struct {
	Note string `ch:"note"`
}

func TestInsertRows(t *testing.T) {
	_ = event{}.secret
	b, n, err := encodeRows([]event{{Name: "a"}, {Name: "b", Extra: &Extra{Note: "x"}}})
	if err != nil || n != 2 {
		t.Fatal(n, err)
	}
	rd := &reader{b: b}
	var cols []string
	for range rd.u32() {
		cols = append(cols, rd.str())
	}
	// The unexported embedded struct's fields can't be read, so aren't
	// columns.
	if want := []string{"note", "name", "At"}; !reflect.DeepEqual(cols, want) {
		t.Errorf("columns %v, want %v", cols, want)
	}
	if rows := rd.u32(); rows != 2 {
		t.Fatalf("rows %d", rows)
	}
	// Left out of the row, so it gets the column's default.
	if tag := rd.b[0]; tag != tagAbsent {
		t.Errorf("a nil embedded pointer's field: tag %d, want %d", tag, tagAbsent)
	}

	b, n, err = encodeRows([]map[string]any{{"b": 1}, {"a": "x", "b": 2}})
	if err != nil || n != 2 {
		t.Fatal(n, err)
	}
	rd = &reader{b: b}
	cols = nil
	for range rd.u32() {
		cols = append(cols, rd.str())
	}
	if want := []string{"b", "a"}; !reflect.DeepEqual(cols, want) {
		t.Errorf("columns %v, want %v", cols, want)
	}
	rd.u32()
	if v := decodeValue(rd, 0).native(); v != int64(1) {
		t.Errorf("row 1's b: %v", v)
	}
	// Row 1 has no "a": left out, so it gets the column's default.
	if tag := rd.b[0]; tag != tagAbsent {
		t.Errorf("row 1's a: tag %d, want %d", tag, tagAbsent)
	}

	// A zero field tagged omitempty is left out; a set one isn't.
	type tagged struct {
		Kind string `ch:"kind,omitempty"`
		N    int    `ch:"n"`
	}
	b, _, err = encodeRows([]tagged{{N: 1}, {Kind: "k", N: 2}})
	if err != nil {
		t.Fatal(err)
	}
	rd = &reader{b: b}
	for range rd.u32() {
		rd.str()
	}
	rd.u32()
	if tag := rd.b[0]; tag != tagAbsent {
		t.Errorf("an empty omitempty field: tag %d, want %d", tag, tagAbsent)
	}
	rd.b = rd.b[1:]
	decodeValue(rd, 0)
	if v := decodeValue(rd, 0).native(); v != "k" {
		t.Errorf("a set omitempty field: %v", v)
	}

	if _, n, err := encodeRows([]event{}); n != 0 || err != nil {
		t.Errorf("no rows: %d %v", n, err)
	}
	for _, bad := range []any{event{}, []int{1}, []map[int]any{{1: 1}}, []map[string]any{{}}} {
		if _, _, err := encodeRows(bad); !errors.Is(err, ErrInvalidArgument) {
			t.Errorf("%T: %v", bad, err)
		}
	}
}

func TestErrorsMatch(t *testing.T) {
	err := error(&Error{Kind: Server, Code: 60, Name: "UNKNOWN_TABLE", Message: "Code: 60."})
	if !errors.Is(err, ErrServer) || !errors.Is(err, &Error{Kind: Server, Name: "UNKNOWN_TABLE"}) {
		t.Error("server error doesn't match")
	}
	if errors.Is(err, &Error{Kind: Server, Code: 81}) || errors.Is(err, ErrUnavailable) {
		t.Error("server error matches another")
	}
	if !errors.Is(ErrNoRows, sql.ErrNoRows) || !errors.Is(&Error{Kind: Canceled}, context.Canceled) {
		t.Error("sentinels don't match the standard library's")
	}
}
