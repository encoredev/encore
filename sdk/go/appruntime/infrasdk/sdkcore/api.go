package sdkcore

/*
#include "encore_sdk_core.h"
*/
import "C"

// APIRoutesJSON returns the routes of the services the process serves, as
// the JSON array the core encodes them in: each route's service, path
// (matchit syntax), methods, endpoint name, handler and whether the endpoint
// is sensitive. The API framework (framework.encore.dev/v2) binds its handlers by
// them; see
// crates/encore_sdk_core/src/ffi/api.rs.
func APIRoutesJSON() ([]byte, error) {
	rt := Get()
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_api_routes_json(rt.h, &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	return bufBytes(out), nil
}
