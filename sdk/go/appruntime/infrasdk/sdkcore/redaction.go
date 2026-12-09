package sdkcore

/*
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
