package postgres

import (
	"bytes"
	"encoding/binary"
	"testing"

	"github.com/jackc/pgx/v5/pgtype"

	"sdk.encore.dev/v2/storage/postgres/sqlerr"
)

func TestEncodeParams(t *testing.T) {
	type param struct {
		flag  byte // 0 for NULL, 1 binary, 2 text
		value []byte
	}
	var nilString *string
	tests := []struct {
		name string
		oid  uint32
		arg  any
		want param
	}{
		{"empty string", pgtype.TextOID, "", param{2, []byte{}}},
		{"empty bytes", pgtype.ByteaOID, []byte{}, param{1, []byte{}}},
		{"string", pgtype.TextOID, "widget", param{2, []byte("widget")}},
		{"bytes", pgtype.ByteaOID, []byte{0, 1, 2}, param{1, []byte{0, 1, 2}}},
		{"int", pgtype.Int4OID, int32(7), param{1, []byte{0, 0, 0, 7}}},
		{"nil", pgtype.TextOID, nil, param{0, nil}},
		{"nil bytes", pgtype.ByteaOID, []byte(nil), param{0, nil}},
		{"nil pointer", pgtype.TextOID, nilString, param{0, nil}},
		{"invalid text", pgtype.TextOID, pgtype.Text{}, param{0, nil}},
		{"nil map", pgtype.JSONBOID, map[string]any(nil), param{0, nil}},
	}

	// All in one call too, so the values must not share a buffer.
	var oids []uint32
	var args []any
	for _, tt := range tests {
		oids = append(oids, tt.oid)
		args = append(args, tt.arg)
	}
	check := func(t *testing.T, oids []uint32, args []any, want []param) {
		t.Helper()
		b, err := encodeParams(pgtype.NewMap(), oids, args)
		if err != nil {
			t.Fatal(err)
		}
		r := &reader{b: b}
		if n := r.u32(); n != uint32(len(want)) {
			t.Fatalf("encoded %d parameters, want %d", n, len(want))
		}
		for i, w := range want {
			got := param{flag: r.bytes(1)[0]}
			if got.flag != 0 {
				got.value = r.bytes(int(r.u32()))
			}
			if r.bad || got.flag != w.flag || (got.value == nil) != (w.value == nil) || !bytes.Equal(got.value, w.value) {
				t.Errorf("args[%d] (%#v) encoded as %v, want %v", i, args[i], got, w)
			}
		}
		if r.bad || len(r.b) > 0 {
			t.Errorf("malformed encoding %v", b)
		}
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			check(t, []uint32{tt.oid}, []any{tt.arg}, []param{tt.want})
		})
	}
	t.Run("all", func(t *testing.T) {
		var want []param
		for _, tt := range tests {
			want = append(want, tt.want)
		}
		check(t, oids, args, want)
	})
}

// The server's error is decoded field by field, in the order the runtime
// encodes them (crates/encore_sdk_core/src/ffi/postgres.rs, server_err).
func TestDecodeServerError(t *testing.T) {
	var b []byte
	for _, f := range []string{
		"ERROR", "23505", "duplicate key value violates unique constraint \"users_email\"",
		"Key (email)=(a@example.com) already exists.", "Use another email.",
		"public", "users", "email", "citext", "users_email",
	} {
		b = binary.LittleEndian.AppendUint32(b, uint32(len(f)))
		b = append(b, f...)
	}
	got, ok := decodeServerError(b)
	want := Error{
		Code:           sqlerr.UniqueViolation,
		Severity:       sqlerr.SeverityError,
		DatabaseCode:   "23505",
		Message:        "duplicate key value violates unique constraint \"users_email\"",
		Detail:         "Key (email)=(a@example.com) already exists.",
		Hint:           "Use another email.",
		SchemaName:     "public",
		TableName:      "users",
		ColumnName:     "email",
		DataTypeName:   "citext",
		ConstraintName: "users_email",
	}
	if !ok || *got != want {
		t.Errorf("decodeServerError = %#v, %v; want %#v", got, ok, want)
	}
	// The message is the server's alone: detail and hint are fields to read.
	if s, w := got.Error(), "ERROR: "+want.Message+" (Code unique_violation: SQLSTATE 23505)"; s != w {
		t.Errorf("Error() = %q, want %q", s, w)
	}

	if _, ok := decodeServerError(b[:len(b)-1]); ok {
		t.Error("decodeServerError of a truncated encoding succeeded")
	}
}
