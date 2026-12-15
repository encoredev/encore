// Package reqctx provides Request Context: typed fields that propagate with a
// request across every service it calls, such as the authenticated user.
//
// Declare each field once in the app as a package-level variable with a string
// literal name so Encore's static analyzer can recognize it:
//
//	package auth
//
//	// User identifies the authenticated user for a request.
//	type User struct {
//		ID    string `json:"id"`
//		Email string `json:"email"`
//	}
//
//	// CurrentUser holds the authenticated user, set by gateway middleware.
//	var CurrentUser = reqctx.NewField[User]("user", reqctx.FieldConfig{})
//
// Gateway middleware sets fields on incoming requests with gateway.Set, and
// services read them from the request context:
//
//	func handleOrders(w http.ResponseWriter, r *http.Request) {
//		user, ok := auth.CurrentUser.Get(r.Context())
//		if !ok {
//			http.Error(w, "not signed in", http.StatusUnauthorized)
//			return
//		}
//		// ... fetch orders for user.ID ...
//	}
//
// Services can also set or clear fields for downstream calls using
// [Field.With] and [Field.Without].
//
// # Trust
//
// External clients cannot forge Request Context fields: Encore strips incoming
// Request Context headers at application entry points and cryptographically
// signs them between containers. Services can therefore trust field values as
// much as they trust other services in the app.
//
// # Receiving fields
//
// Fields travel alongside trace context. Encore's OpenTelemetry propagator
// ([sdk.encore.dev/v2/tracing.Propagator]) extracts them on an instrumented
// server (for example, with otelhttp). [sdk.encore.dev/v2.Run] and
// [sdk.encore.dev/v2.Start] register it as the global propagator when the app
// has registered none; an app with its own propagator adds Encore's to it:
//
//	otel.SetTextMapPropagator(propagation.NewCompositeTextMapPropagator(
//		mine, tracing.Propagator()))
//
// Uninstrumented HTTP servers can wrap their handler with [Handler] or call
// [Extract] directly.
//
// # Sending fields
//
// Fields are sent only to services within the same application—never to
// third-party endpoints—so the OpenTelemetry propagator does not inject them.
// Instead, wrap your HTTP transport with
// [sdk.encore.dev/v2/clients.Transport], which injects fields exclusively on
// internal service calls:
//
//	var client = &http.Client{
//		Transport: clients.Transport(http.DefaultTransport),
//	}
//
//	func invoices(ctx context.Context) (*http.Response, error) {
//		req, err := http.NewRequestWithContext(ctx, "GET", env.Service("billing").URL.JoinPath("invoices").String(), nil)
//		if err != nil {
//			return nil, err
//		}
//		return client.Do(req)
//	}
//
// Always build outgoing requests with the incoming request's context so both
// Request Context fields and trace context are preserved. Use [Inject] to
// attach headers manually.
//
// # Size limits
//
// Each field is serialized as unpadded base64url-encoded JSON in its own
// header and must remain small: at most 4 KiB per field (1 KiB for fields
// propagated over Pub/Sub) and 8 KiB across all fields on a request.
// [Field.With] panics immediately if a limit is exceeded rather than letting a
// downstream call fail later.
package reqctx

import (
	"context"
	"encoding/json/jsontext"
	"encoding/json/v2"
	"errors"
	"fmt"
	"net/http"
	"reflect"
	"sync"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/reqfields"
)

// FieldConfig configures how a Request Context field propagates. Encore reads
// it statically from the declaration, so all fields must be constants.
type FieldConfig struct {
	// PubSub propagates this field on Pub/Sub messages published with it set,
	// making it available in subscription handlers' contexts. Disabled by
	// default.
	//
	// Because Pub/Sub attributes have tighter size limits (1 KiB on GCP
	// Pub/Sub), fields with PubSub enabled are limited to 1 KiB encoded
	// instead of 4 KiB.
	PubSub bool

	// Trace attaches the field's JSON value to request spans as the attribute
	// "encore.ctx.<name>". Use for searchable identifiers such as tenant IDs;
	// never enable on sensitive values or secrets.
	Trace bool

	// Tags attaches key/value metadata for policy evaluation (for example,
	// {"data": "pci"}). Up to 32 tags may be specified. Keys and values may
	// contain lowercase letters, digits, "_", and "-" (up to 63 characters),
	// and keys must start with a letter; keys starting with "encore" are
	// reserved. Must be a map literal of string literals; tags are not visible
	// at runtime.
	Tags map[string]string
}

// Field is a typed Request Context field carrying values of type T.
type Field[T any] struct {
	name      string
	cacheable bool
}

// NewField declares a new Request Context field. Because Encore reads
// declarations statically, NewField must be called in a package-level variable
// declaration with a string literal name.
//
// Field names must be unique across the app and kebab-case (lowercase letters,
// digits, and hyphens, starting with a letter and ending with a letter or
// digit). The type T defines the schema that [Named] references are checked
// against.
func NewField[T any](name string, cfg FieldConfig) *Field[T] {
	f := newField[T](name)
	reqfields.Declare(name, reqfields.Config{PubSub: cfg.PubSub, Trace: cfg.Trace})
	return f
}

// Named references an existing Request Context field declared elsewhere
// (including in another service or language). To declare a new field, use
// [NewField].
//
// The name must be a string literal so Encore can resolve it statically, and
// the type T is checked against the original declaration's schema. The field
// inherits its declaration's PubSub and Trace propagation settings.
//
//	var currentUser = reqctx.Named[User]("user")
func Named[T any](name string) *Field[T] {
	return newField[T](name)
}

func newField[T any](name string) *Field[T] {
	return &Field[T]{name: name, cacheable: copyable(reflect.TypeFor[T]())}
}

// Name returns the field's name.
func (f *Field[T]) Name() string { return f.name }

// Get returns the field's value from ctx and reports whether it was present.
//
// Each call returns a copy of the value, so callers may mutate it
// safely. If a value cannot be decoded as T (for example, due to a type
// mismatch across services), Get logs a warning once and returns the zero
// value and false.
func (f *Field[T]) Get(ctx context.Context) (T, bool) {
	fields := reqfields.From(ctx)
	if f.cacheable {
		if v, ok := fields.Cached(f.name).(*T); ok {
			return *v, true
		}
	}
	enc, ok := fields.Get(f.name)
	if !ok {
		var zero T
		return zero, false
	}
	var dst *T
	var cached *reqfields.Decoded[T]
	if f.cacheable {
		cached = new(reqfields.Decoded[T])
		dst = &cached.Value
	} else {
		dst = new(T)
	}
	if err := decode(enc, dst); err != nil {
		logUndecodable(f.name, reflect.TypeFor[T](), err)
		var zero T
		return zero, false
	}
	if cached != nil {
		cached.Store(fields, f.name)
	}
	return *dst, true
}

// With returns a derived context with the field set to v for downstream calls.
//
// With panics if v cannot be marshaled to JSON, if its encoded size exceeds
// the per-field limit (4 KiB, or 1 KiB when PubSub is enabled), or if total
// Request Context size exceeds 8 KiB. For [Named] fields, the limit from the
// declaration applies when declared in the same binary.
func (f *Field[T]) With(ctx context.Context, v T) context.Context {
	b, err := json.Marshal(v)
	if err != nil {
		panic(fmt.Sprintf("reqctx: field %q: failed to marshal %T as JSON: %v", f.name, v, err))
	}
	ctx, err = reqfields.Set(ctx, f.name, reqfields.Encoding.EncodeToString(b))
	if err != nil {
		panic(fmt.Sprintf("reqctx: field %q: %v", f.name, err))
	}
	return ctx
}

// Without returns a derived context with this field removed for downstream
// calls.
func (f *Field[T]) Without(ctx context.Context) context.Context {
	return reqfields.Unset(ctx, f.name)
}

// Handler wraps h to extract incoming Request Context headers into each
// request's context. Use this for HTTP servers not instrumented with
// [sdk.encore.dev/v2/tracing.Propagator], which extracts Request Context
// automatically.
func Handler(h http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if reqfields.HasHeaders(r.Header) {
			r = r.WithContext(Extract(r.Context(), r.Header))
		}
		h.ServeHTTP(w, r)
	})
}

// Extract returns a copy of ctx with each Request Context field header carries
// set, replacing the value ctx had for that field. Fields ctx has and header
// does not carry are kept, so if header contains no Request Context headers,
// ctx is returned unchanged.
func Extract(ctx context.Context, header http.Header) context.Context {
	return reqfields.Extract(ctx, header)
}

// Inject writes the Request Context fields from ctx onto header, replacing any
// existing Request Context headers.
//
// Only call Inject for requests sent to services within your own application
// so user context is not leaked to third parties. Prefer
// [sdk.encore.dev/v2/clients.Transport], which injects fields automatically
// only for internal service calls.
func Inject(ctx context.Context, header http.Header) {
	reqfields.Inject(ctx, header)
}

// decode decodes a field's base64url-encoded JSON wire value into v.
func decode(enc string, v any) error {
	b, err := reqfields.Encoding.DecodeString(enc)
	if err != nil {
		return errors.New("value is not valid unpadded base64url")
	}
	if err := json.Unmarshal(b, v); err != nil {
		// Report structural location only, never the value itself, since
		// fields may contain sensitive user information.
		var syntax *jsontext.SyntacticError
		var mismatch *json.SemanticError
		switch {
		case errors.As(err, &syntax):
			return fmt.Errorf("invalid JSON syntax at byte %d", syntax.ByteOffset)
		case errors.As(err, &mismatch) && mismatch.JSONKind != 0 && mismatch.GoType != nil:
			where := string(mismatch.JSONPointer)
			if where == "" {
				where = "top level"
			}
			return fmt.Errorf("unexpected JSON %s at %s (expected %s)", kindName(mismatch.JSONKind), where, mismatch.GoType)
		default:
			return errors.New("value does not match expected JSON schema")
		}
	}
	return nil
}

// kindName returns a human-readable name for a JSON token kind.
func kindName(k jsontext.Kind) string {
	switch k {
	case '"':
		return "string"
	case '0':
		return "number"
	case 't', 'f':
		return "bool"
	case '{':
		return "object"
	case '[':
		return "array"
	}
	return "null"
}

// logged tracks (field, type) pairs whose decode failures have already been logged.
var logged sync.Map // undecodable -> struct{}

type undecodable struct {
	name string
	typ  reflect.Type
}

// logUndecodable logs a warning once per (field, type) pair when decoding fails.
func logUndecodable(name string, typ reflect.Type, err error) {
	if _, seen := logged.LoadOrStore(undecodable{name, typ}, struct{}{}); seen {
		return
	}
	sdkcore.Log(sdkcore.LogWarn, "sdk.encore.dev/v2/reqctx", "failed to decode Request Context field; treating as unset", map[string]any{
		"field":             name,
		"type":              typ.String(),
		"exception.message": err.Error(),
	})
}

// copyable allows small, self-contained values. Check nested types too:
// a copy must not share mutable storage or skip a custom JSON or text
// unmarshaler on later calls.
func copyable(t reflect.Type) bool {
	if t.Size() > reqfields.MaxValueSize || t.NumMethod() != 0 || reflect.PointerTo(t).NumMethod() != 0 {
		return false
	}
	switch t.Kind() {
	case reflect.Bool, reflect.String,
		reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64,
		reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64,
		reflect.Float32, reflect.Float64:
		return true
	case reflect.Array:
		return copyable(t.Elem())
	case reflect.Struct:
		for i := range t.NumField() {
			if !copyable(t.Field(i).Type) {
				return false
			}
		}
		return true
	}
	return false
}
