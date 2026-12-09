package gateway

import (
	"encoding/json/v2"
	"fmt"

	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/reqctx"
)

// Set sets the Request Context field to v on req. Later middleware, the target
// service, any downstream services called with the request's context, and
// subsequent service calls made from this hook's context all observe the value:
//
//	if err := gateway.Set(req, auth.CurrentUser, user); err != nil {
//		return err
//	}
//
// Set may only be called inside OnRequest. It returns an error without
// modifying req if v cannot be marshaled to JSON, if the encoded value exceeds
// the per-field limit (4 KiB, or 1 KiB for fields declared with Messages), or
// if the total size of all fields on the request exceeds 8 KiB.
func Set[T any](req *Request, field *reqctx.Field[T], v T) error {
	req.mustDecide("Set")
	b, err := json.Marshal(v)
	if err != nil {
		return fmt.Errorf("gateway: field %q: cannot encode the %T as JSON: %w", field.Name(), v, err)
	}
	enc := reqfields.Encoding.EncodeToString(b)
	fields, err := reqfields.Set(req.fields, field.Name(), enc)
	if err != nil {
		return fmt.Errorf("gateway: field %q: the value %w", field.Name(), err)
	}
	req.fields = fields
	// Update the live context so service calls made later in this hook via
	// clients.Transport carry the field that was just set.
	if req.live != nil {
		req.live.Store(fields)
	}
	req.decision.fields = append(req.decision.fields, fieldSet{field.Name(), enc})
	return nil
}

// Get returns the value of the Request Context field on req (set by an earlier
// middleware or this one) and true, or the zero value and false if the field
// is unset or cannot be decoded into T.
func Get[T any](req *Request, field *reqctx.Field[T]) (T, bool) {
	var v T
	enc, ok := reqfields.From(req.fields).Get(field.Name())
	if !ok {
		return v, false
	}
	b, err := reqfields.Encoding.DecodeString(enc)
	if err != nil || json.Unmarshal(b, &v) != nil {
		var zero T
		return zero, false
	}
	return v, true
}
