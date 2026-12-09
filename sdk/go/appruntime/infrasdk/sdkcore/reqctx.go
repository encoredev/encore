package sdkcore

import (
	"sync"

	"sdk.encore.dev/v2/internal/reqfields"
)

// reqctxFields caches how each field looked up travels: the runtime config
// does not change while the program runs.
var reqctxFields sync.Map // string -> declaredField

type declaredField struct {
	cfg reqfields.Config
	ok  bool
}

// Once the runtime has started, fields travel as the app declares them,
// whichever program declares them.
func init() {
	OnRuntimeReady(func() { reqfields.SetDeclared(declaredReqctxField) })
}

// declaredReqctxField is the config the runtime config lists for the field
// name, and false when it lists none.
func declaredReqctxField(name string) (reqfields.Config, bool) {
	if v, ok := reqctxFields.Load(name); ok {
		d := v.(declaredField)
		return d.cfg, d.ok
	}
	pubsub, trace, declared, err := ReqctxField(name)
	if err != nil {
		return reqfields.Config{}, false
	}
	d := declaredField{cfg: reqfields.Config{PubSub: pubsub, Trace: trace}, ok: declared}
	reqctxFields.Store(name, d)
	return d.cfg, d.ok
}
