package etype

import (
	"strings"
	"testing"
	"time"

	jsoniter "github.com/json-iterator/go"

	"encore.dev/types/uuid"
)

// Decode errors end up in traces and logs, so they must not repeat the input,
// which can hold values of sensitive fields.
func TestUnmarshalErrorsOmitInput(t *testing.T) {
	const secret = "sk_live_123"

	type nested struct {
		ID   uuid.UUID `json:"id"`
		When time.Time `json:"when"`
		N    int       `json:"n"`
	}

	tests := []struct {
		name    string
		decode  func(u *Unmarshaller)
		wantErr string
	}{
		{
			name: "query_int",
			decode: func(u *Unmarshaller) {
				UnmarshalOne(u, UnmarshalInt, "pin", secret, true)
			},
			wantErr: "pin: invalid parameter: invalid syntax",
		},
		{
			name: "header_uuid",
			decode: func(u *Unmarshaller) {
				UnmarshalOne(u, UnmarshalUUID, "X-Api-Key", secret, true)
			},
			wantErr: "X-Api-Key: invalid parameter: invalid UUID",
		},
		{
			name: "query_time_list",
			decode: func(u *Unmarshaller) {
				UnmarshalList(u, UnmarshalTime, "at", []string{secret}, true)
			},
			wantErr: "at: invalid parameter: invalid time, expected RFC 3339 format",
		},
		{
			name: "json_other_field",
			decode: func(u *Unmarshaller) {
				var age int
				iter := jsoniter.ParseString(jsoniter.ConfigDefault, `"x", "password": "`+secret+`"}`)
				u.ParseJSON("Age", iter, &age)
			},
			wantErr: "Age: invalid json parameter: ",
		},
		{
			name: "json_nested_unmarshaler",
			decode: func(u *Unmarshaller) {
				var v nested
				iter := jsoniter.ParseString(jsoniter.ConfigDefault, `{"id": "`+secret+`"}`)
				u.ParseJSON("Nested", iter, &v)
			},
			wantErr: "Nested: invalid json parameter: ",
		},
		{
			name: "json_nested_time",
			decode: func(u *Unmarshaller) {
				var v nested
				iter := jsoniter.ParseString(jsoniter.ConfigDefault, `{"when": "`+secret+`"}`)
				u.ParseJSON("Nested", iter, &v)
			},
			wantErr: "Nested: invalid json parameter: ",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			u := &Unmarshaller{}
			tt.decode(u)
			if u.Error == nil {
				t.Fatal("expected an error")
			}
			got := u.Error.Error()
			if !strings.HasPrefix(got, tt.wantErr) {
				t.Errorf("error = %q, want prefix %q", got, tt.wantErr)
			}
			if strings.Contains(got, secret) || strings.Contains(got, "sk_live") {
				t.Errorf("error repeats the input: %q", got)
			}
		})
	}
}
