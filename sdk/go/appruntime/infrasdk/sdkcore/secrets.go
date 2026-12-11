package sdkcore

/*
#include "encore_sdk_core.h"
*/
import "C"

// SecretGet resolves the secret name given to the service this process hosts,
// whatever its scope: a name has one scope across the app. The Rust core
// handles the full resolution chain (embedded value, env var, base64/gzip
// decoding, JSON sub-key extraction). ok is false, with no error, when the
// service is given no value of the secret and the app runs locally; the error
// is for one with no value anywhere else, or one that cannot be resolved.
func SecretGet(name string) (value []byte, ok bool, err error) {
	return secretGet(name, false)
}

// SecretGetOptional resolves the optional secret name given to the service this
// process hosts. ok is false, with no error, whenever the secret has no value
// (both locally and in deployed environments). An error is returned only if a
// configured secret could not be resolved.
func SecretGetOptional(name string) (value []byte, ok bool, err error) {
	return secretGet(name, true)
}

func secretGet(name string, optional bool) (value []byte, ok bool, err error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	var out C.EncoreBuf
	var cErr *C.char
	switch C.encore_secret_get(rt.h, cName, &out, &cErr) {
	case C.ENCORE_OK:
		return bufBytes(out), true, nil
	case C.ENCORE_SECRET_NOT_SET:
		return nil, false, nil
	case C.ENCORE_SECRET_MISSING:
		err := goErr(cErr)
		if optional {
			return nil, false, nil
		}
		return nil, false, err
	default:
		return nil, false, goErr(cErr)
	}
}
