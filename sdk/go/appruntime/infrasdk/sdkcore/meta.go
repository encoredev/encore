package sdkcore

/*
#include "encore_sdk_core.h"
*/
import "C"

// AppMetaJSON returns metadata about the running application, as the JSON
// encoding of the core's AppMeta.
//
// The metadata comes from the core because it is the only side that has the
// *effective* config: under `encore test` and `encore exec` the daemon supplies
// it over the orchestration stream, and no ENCORE_RUNTIME_CONFIG is set at all.
//
// JSON — rather than a mirrored tree of C structs — because the metadata is a
// small document read once per process; see crates/encore_sdk_core/src/ffi/meta.rs.
func AppMetaJSON() ([]byte, error) {
	return Get().appMetaJSON()
}

func (rt *Runtime) appMetaJSON() ([]byte, error) {
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_app_meta_json(rt.h, &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	return bufBytes(out), nil
}

// ComponentsJSON returns the gateways and frontends this service is given, as
// the JSON encoding of the core's Components: {"gateways": {name: {name, url,
// origins}}, "frontends": {...}}.
func ComponentsJSON() ([]byte, error) {
	return Get().componentsJSON()
}

func (rt *Runtime) componentsJSON() ([]byte, error) {
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_components_json(rt.h, &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	return bufBytes(out), nil
}

// ServiceURL returns the base URL the process reaches the named service at,
// and false when the runtime knows no address for it: the app has no service
// of that name, or the process was started without the app's service
// discovery.
func ServiceURL(name string) (string, bool, error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	var out *C.char
	var cErr *C.char
	if C.encore_service_url(rt.h, cName, &out, &cErr) != C.ENCORE_OK {
		return "", false, goErr(cErr)
	}
	if out == nil {
		return "", false, nil
	}
	return goStringFree(out), true, nil
}

// ReqctxField reports how the Request Context field name travels, as the app
// declares it, whichever program declares it, and false when the runtime
// config does not list the field.
func ReqctxField(name string) (pubsub, trace, declared bool, err error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	var cDeclared, cPubSub, cTrace C.bool
	var cErr *C.char
	if C.encore_reqctx_field(rt.h, cName, &cDeclared, &cPubSub, &cTrace, &cErr) != C.ENCORE_OK {
		return false, false, false, goErr(cErr)
	}
	return bool(cPubSub), bool(cTrace), bool(cDeclared), nil
}
