package sdkcore

/*
#cgo noescape encore_redact_http_span
#include "encore_sdk_core.h"
*/
import "C"

// Redact applies the runtime policy to telemetry copies.
func Redact(spec, payload []byte) ([]byte, error) {
	var out C.EncoreBuf
	var cErr *C.char
	s := C.EncoreBytesRef{data: bytesPtr(spec), len: C.size_t(len(spec))}
	p := C.EncoreBytesRef{data: bytesPtr(payload), len: C.size_t(len(payload))}
	if C.encore_redact(Get().h, s, p, &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	return bufBytes(out), nil
}

// HTTPSpanAttrs contains only the values the deployed policy allows on a
// server span. An empty field must not be replaced with its original value.
type HTTPSpanAttrs struct {
	Matched                       bool
	Route, Path, Query, UserAgent string
}

// RedactHTTPSpan resolves a request's URL and User-Agent together without
// serializing the general redaction API's JSON envelopes.
func RedactHTTPSpan(method, target, agent string) HTTPSpanAttrs {
	if !Available() {
		return HTTPSpanAttrs{}
	}
	var out C.EncoreHttpSpanAttrs
	if C.encore_redact_http_span(Get().h, bytesRef(method), bytesRef(target), bytesRef(agent), &out, nil) != C.ENCORE_OK {
		return HTTPSpanAttrs{}
	}
	field := func(b C.EncoreBuf) string {
		if b.data == nil {
			return ""
		}
		return string(bufBytes(b))
	}
	return HTTPSpanAttrs{
		Matched:   bool(out.matched),
		Route:     field(out.route),
		Path:      field(out.path),
		Query:     field(out.query),
		UserAgent: field(out.user_agent),
	}
}
