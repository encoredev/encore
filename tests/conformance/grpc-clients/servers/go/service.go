package main

import (
	"context"
	"encoding/base64"
	"encoding/json/v2"
	"strconv"
	"time"

	v1 "encore.dev/tests/conformance/grpcclients/servers/gen/conformance/v1"
)

// The behaviour every stack shares; grpcgo.go and connectgo.go put it
// behind their APIs.

// newer is what Newer answers: a Values from a newer schema, field by
// field in number order, as an encoder writes it.
var newer = []byte{
	// 7 (i32), varint: 1.
	0x38, 0x01,
	// 11 (color), varint: 7, a value Color lacks.
	0x58, 0x07,
	// 55 (packed), 49 bytes: an Any of a type no client knows.
	0xba, 0x03, 0x31,
	// 1 (type_url), 42 bytes.
	0x0a, 0x2a,
	't', 'y', 'p', 'e', '.', 'g', 'o', 'o', 'g', 'l', 'e', 'a', 'p', 'i', 's', '.', 'c', 'o', 'm', '/',
	'c', 'o', 'n', 'f', 'o', 'r', 'm', 'a', 'n', 'c', 'e', '.', 'v', '1', '.', 'U', 'n', 'k', 'n', 'o', 'w', 'n',
	// 2 (value), 3 bytes: field 1, 1 byte, "x".
	0x12, 0x03, 0x0a, 0x01, 'x',
	// 99, a field Values lacks, 5 bytes: "added".
	0x9a, 0x06, 0x05, 'a', 'd', 'd', 'e', 'd',
}

// rawFrame is a message as its bytes: the codecs of both stacks pass it
// through undecoded, which is how Echo answers what arrived, and Newer
// answers bytes no message of this schema encodes to.
type rawFrame struct{ b []byte }

// headers are the request headers Inspect reads.
type headers interface {
	Get(name string) string
}

// inspect is what Inspect answers for a call with h.
func inspect(h headers) *v1.Seen {
	return &v1.Seen{
		Traceparent: h.Get("traceparent") != "",
		Plan:        requestContextString(h.Get("x-encore-meta-ctx-plan")),
		Header:      h.Get("x-conformance"),
	}
}

// requestContextString decodes the string a Request Context field carries:
// base64url without padding of its JSON. What isn't one is answered as
// what it is, so that a transcript shows what a client sent.
func requestContextString(v string) string {
	if v == "" {
		return ""
	}
	b, err := base64.RawURLEncoding.DecodeString(v)
	if err != nil {
		return "not base64url " + strconv.Quote(v)
	}
	var s string
	if err := json.Unmarshal(b, &s); err != nil {
		return "not a JSON string " + strconv.Quote(string(b))
	}
	return s
}

// stall waits ms milliseconds, or until ctx is done.
func stall(ctx context.Context, ms int64) error {
	if ms <= 0 {
		return nil
	}
	t := time.NewTimer(time.Duration(ms) * time.Millisecond)
	defer t.Stop()
	select {
	case <-t.C:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// count sends the items of req, each after waiting its stall_ms but the
// first; the caller then fails with its fail_code, if it is set.
func count(ctx context.Context, req *v1.CountRequest, send func(*v1.Item) error) error {
	for n := int64(1); n <= req.N; n++ {
		if n > 1 {
			if err := stall(ctx, req.StallMs); err != nil {
				return err
			}
		}
		if err := send(&v1.Item{N: n}); err != nil {
			return err
		}
	}
	return nil
}
