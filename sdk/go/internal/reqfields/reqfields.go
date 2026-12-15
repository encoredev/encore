// Package reqfields holds the Request Context of a context in its wire form,
// and the configs of the fields declared in this process: what package
// reqctx keeps typed, and what tracing, pubsub and services move.
//
// A field's value is kept as it travels, base64url (without padding) of its
// JSON, so moving it costs nothing, and decoded only where it is read.
package reqfields

import (
	"context"
	"encoding/base64"
	"encoding/json/v2"
	"fmt"
	"maps"
	"net/http"
	"slices"
	"strings"
	"sync"
	"sync/atomic"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/propagation"
)

const (
	// HeaderPrefix is the header a field travels in on a request, before
	// its name.
	HeaderPrefix = "x-encore-meta-ctx-"
	// AttributePrefix is the attribute a field travels in on a Pub/Sub
	// message, before its name.
	AttributePrefix = "encore_ctx_"
	// SpanAttributePrefix is the span attribute a recorded field is, before
	// its name.
	SpanAttributePrefix = "encore.ctx."

	// TestField is Encore's own field under test: the id of the test a
	// request is made for, which the calls and messages of a system test
	// carry, and what they cause in turn. Names starting with "encore-" are
	// Encore's, so no app declares it; the runtime config of a process in a
	// test session does.
	TestField = "encore-test"
	// TestIDSpanAttribute is the span attribute TestField is recorded as:
	// the test's id as it is, not its JSON.
	TestIDSpanAttribute = "encore.test.id"

	// MaxValueSize is the most one field encodes to, in bytes.
	MaxValueSize = 4096
	// MaxMessageValueSize is the most a field declared with PubSub encodes
	// to, in bytes: GCP Pub/Sub's limit on an attribute's value.
	MaxMessageValueSize = 1024
	// MaxSize is the most all of a request's fields encode to, in bytes.
	MaxSize = 8192
)

// Encoding is the encoding of a field's JSON on the wire.
var Encoding = base64.RawURLEncoding

// Config is how a field travels, as its declaration says.
type Config struct {
	// PubSub carries the field on Pub/Sub messages.
	PubSub bool
	// Trace puts the field on the request's spans.
	Trace bool
}

// configs are the configs of the fields declared in this process, by name.
var configs sync.Map // string -> Config

// Declare records the config of the field name, declared in this process.
func Declare(name string, cfg Config) { configs.Store(name, cfg) }

// declared looks up the fields the app declares, as the runtime config
// lists them; set by the SDK runtime when it starts (SetDeclared).
var declared atomic.Pointer[func(name string) (Config, bool)]

// SetDeclared has ConfigOf look fields up with lookup first: the runtime
// config lists every field the app declares, so a field this program only
// binds by name travels as declared.
func SetDeclared(lookup func(name string) (Config, bool)) { declared.Store(&lookup) }

// ConfigOf is the config of the field name, as the app declares it. A field
// the runtime config does not list, as without Encore's tooling, has the
// config this program declares it with, or none.
func ConfigOf(name string) Config {
	if lookup := declared.Load(); lookup != nil {
		if cfg, ok := (*lookup)(name); ok {
			return cfg
		}
	}
	cfg, _ := configs.Load(name)
	c, _ := cfg.(Config)
	return c
}

// ValidName reports whether name can be a field's: what the parser lets a
// declaration have, kebab-case, 1 to 63 lowercase letters, digits and
// hyphens, starting with a letter and ending with a letter or digit. The
// parser checks the declarations; this only keeps what a message carries to
// names a field could have.
func ValidName(name string) bool {
	if name == "" || len(name) > 63 || name[0] < 'a' || name[0] > 'z' || name[len(name)-1] == '-' {
		return false
	}
	for i := range len(name) {
		c := name[i]
		if !(c >= 'a' && c <= 'z' || c >= '0' && c <= '9' || c == '-') {
			return false
		}
	}
	return true
}

// Fields are the fields of a context, by name, in their wire form. They
// are never changed once in a context: setting a field copies them.
type Fields struct {
	values map[string]string
	// total is the size of the values.
	total   int
	decoded atomic.Pointer[decoded]
}

// Replacing or clearing a field creates a new Fields. Keep decoded values
// on that snapshot so they expire with it, including when a Live changes.
type decoded struct {
	name  string
	value any
	next  *decoded
}

// Decoded keeps the cache entry and the JSON destination in one allocation.
type Decoded[T any] struct {
	entry decoded
	Value T
}

// Cached returns a previously decoded value for name, or nil.
func (f *Fields) Cached(name string) any {
	if f != nil {
		for d := f.decoded.Load(); d != nil; d = d.next {
			if d.name == name {
				return d.value
			}
		}
	}
	return nil
}

// Store publishes the decoded value. Do not modify it afterwards.
// Keep at most four names to bound memory and the cost of a miss.
func (v *Decoded[T]) Store(f *Fields, name string) {
	head := f.decoded.Load()
	n := 0
	for d := head; d != nil; d = d.next {
		n++
		if d.name == name || n >= 4 {
			return
		}
	}
	// A competing reader may win. A later Get can fill the cache.
	v.entry = decoded{name: name, value: &v.Value, next: head}
	f.decoded.CompareAndSwap(head, &v.entry)
}

type ctxKey struct{}

// From is the fields of ctx; nil, which has none, without any.
func From(ctx context.Context) *Fields {
	switch v := ctx.Value(ctxKey{}).(type) {
	case *Fields:
		return v
	case *Live:
		return v.f.Load()
	}
	return nil
}

// Live is a request's fields as they change while a context made from them
// is in use: a gateway's Middleware sets fields after its hook's context is
// made, and the calls it makes with that context must carry them. Fields set
// on a context derived from it, as Set does, take precedence, as the
// nearest value in a context does.
type Live struct{ f atomic.Pointer[Fields] }

// WithLive is ctx reading its fields from l, as l holds them when they are
// read, starting with those ctx has.
func WithLive(ctx context.Context) (context.Context, *Live) {
	l := &Live{}
	l.f.Store(From(ctx))
	return context.WithValue(ctx, ctxKey{}, l), l
}

// Store makes the fields of ctx those its contexts read.
func (l *Live) Store(ctx context.Context) { l.f.Store(From(ctx)) }

// Get is the encoded value of the field name.
func (f *Fields) Get(name string) (string, bool) {
	if f == nil {
		return "", false
	}
	v, ok := f.values[name]
	return v, ok
}

// Len is the number of fields.
func (f *Fields) Len() int {
	if f == nil {
		return 0
	}
	return len(f.values)
}

// Names are the fields' names, sorted.
func (f *Fields) Names() []string {
	if f == nil {
		return nil
	}
	return slices.Sorted(maps.Keys(f.values))
}

// Set is ctx with the field name set to the encoded value, failing if it
// is bigger than the field may be, less for one declared with PubSub, or
// makes the fields bigger than a request's may be.
func Set(ctx context.Context, name, value string) (context.Context, error) {
	if ConfigOf(name).PubSub && len(value) > MaxMessageValueSize {
		return ctx, fmt.Errorf("encodes to %d bytes, more than the %d a field carried on messages may", len(value), MaxMessageValueSize)
	}
	if len(value) > MaxValueSize {
		return ctx, fmt.Errorf("encodes to %d bytes, more than the %d a field may", len(value), MaxValueSize)
	}
	f := From(ctx)
	old, _ := f.Get(name)
	size := f.size() - len(old) + len(value)
	if size > MaxSize {
		return ctx, fmt.Errorf("makes the request's fields encode to %d bytes, more than the %d they may", size, MaxSize)
	}
	values := make(map[string]string, f.Len()+1)
	if f != nil {
		maps.Copy(values, f.values)
	}
	values[name] = value
	if name == TestField {
		carriesTest.Store(true)
	}
	return context.WithValue(ctx, ctxKey{}, &Fields{values: values, total: size}), nil
}

// SetTest is ctx with TestField set to the encoded value, in a system test's
// process. The field is Encore's own, of a few bytes, and not held to the
// limits [Set] holds an app's fields to: a context the app has filled to
// them carries the test all the same, or its call would be made for no test.
func SetTest(ctx context.Context, value string) context.Context {
	f := From(ctx)
	values := make(map[string]string, f.Len()+1)
	if f != nil {
		maps.Copy(values, f.values)
	}
	values[TestField] = value
	return with(ctx, values)
}

// carriesTest says a context of this process has held TestField: until one
// has, nothing is done for a test, and finding that out costs a load.
var carriesTest atomic.Bool

// TestOf is the value of TestField in ctx, in its wire form: the test what
// is done with ctx is done for. "" without one.
func TestOf(ctx context.Context) string {
	if !carriesTest.Load() {
		return ""
	}
	v, _ := From(ctx).Get(TestField)
	return v
}

// Unset is ctx without the field name.
func Unset(ctx context.Context, name string) context.Context {
	f := From(ctx)
	old, ok := f.Get(name)
	if !ok {
		return ctx
	}
	values := maps.Clone(f.values)
	delete(values, name)
	return context.WithValue(ctx, ctxKey{}, &Fields{values: values, total: f.total - len(old)})
}

func (f *Fields) size() int {
	if f == nil {
		return 0
	}
	return f.total
}

// with is ctx with exactly the fields values, unless there are none.
func with(ctx context.Context, values map[string]string) context.Context {
	if len(values) == 0 {
		return ctx
	}
	if _, ok := values[TestField]; ok {
		carriesTest.Store(true)
	}
	size := 0
	for _, v := range values {
		size += len(v)
	}
	return context.WithValue(ctx, ctxKey{}, &Fields{values: values, total: size})
}

// over is ctx with each field of values set, over the value ctx had for it:
// a field ctx has and values does not is kept. ctx itself without values.
// The limits on size are Set's to check, not this: fields read off the wire
// are taken as they are.
func over(ctx context.Context, values map[string]string) context.Context {
	f := From(ctx)
	if len(values) == 0 || f.Len() == 0 {
		return with(ctx, values)
	}
	merged := make(map[string]string, f.Len()+len(values))
	maps.Copy(merged, f.values)
	maps.Copy(merged, values)
	return with(ctx, merged)
}

// Without is ctx without the fields it had.
func Without(ctx context.Context) context.Context {
	if From(ctx) == nil {
		return ctx
	}
	return context.WithValue(ctx, ctxKey{}, (*Fields)(nil))
}

// WithValues is ctx with the fields values, in their wire form, in place of
// those it had; ctx itself when values is empty. It keeps values, which the
// caller must not change after.
func WithValues(ctx context.Context, values map[string]string) context.Context {
	return with(ctx, values)
}

// Extract is ctx with each field header carries set, over the value ctx had
// for it. A field ctx has and header does not carry is kept, so without any
// it is ctx.
func Extract(ctx context.Context, header http.Header) context.Context {
	var values map[string]string
	for key, vs := range header {
		if name, ok := headerField(key); ok && len(vs) > 0 {
			if values == nil {
				values = map[string]string{}
			}
			values[name] = vs[0]
		}
	}
	return over(ctx, values)
}

// headerField is the field the header key carries.
func headerField(key string) (string, bool) {
	if len(key) <= len(HeaderPrefix) || !strings.EqualFold(key[:len(HeaderPrefix)], HeaderPrefix) {
		return "", false
	}
	return strings.ToLower(key[len(HeaderPrefix):]), true
}

// HasHeaders reports whether header carries fields.
func HasHeaders(header http.Header) bool {
	for key := range header {
		if _, ok := headerField(key); ok {
			return true
		}
	}
	return false
}

// Strip removes the fields header carries.
func Strip(header http.Header) {
	for key := range header {
		if _, ok := headerField(key); ok {
			delete(header, key)
		}
	}
}

// Inject sets the fields of ctx on header, in place of any it carried.
func Inject(ctx context.Context, header http.Header) {
	Strip(header)
	f := From(ctx)
	if f == nil {
		return
	}
	for name, v := range f.values {
		header.Set(HeaderPrefix+name, v)
	}
}

// Propagator extracts the fields a request carries into its context, and
// injects none: an instrumented client sends a request's fields to
// whatever it calls, the app's own services or not, so only Inject sends
// them.
type Propagator struct{}

var _ propagation.TextMapPropagator = Propagator{}

// Inject does nothing.
func (Propagator) Inject(context.Context, propagation.TextMapCarrier) {}

// Extract is ctx with each field carrier carries set, over the value ctx
// had for it. A field ctx has and carrier does not carry is kept, so without
// any it is ctx.
func (Propagator) Extract(ctx context.Context, carrier propagation.TextMapCarrier) context.Context {
	if h, ok := carrier.(propagation.HeaderCarrier); ok {
		return Extract(ctx, http.Header(h))
	}
	var values map[string]string
	for _, key := range carrier.Keys() {
		if name, ok := headerField(key); ok {
			if values == nil {
				values = map[string]string{}
			}
			values[name] = carrier.Get(key)
		}
	}
	return over(ctx, values)
}

// Fields is none: Inject sets nothing.
func (Propagator) Fields() []string { return nil }

// SpanAttributes are the span attributes of the fields of ctx declared with
// Trace: each value's JSON, as a string. TestField is TestIDSpanAttribute
// instead, the test's id as it is: one name and one form, whichever SDK's
// process records the span, is what a test's spans are found by.
func SpanAttributes(ctx context.Context) []attribute.KeyValue {
	f := From(ctx)
	if f == nil {
		return nil
	}
	var attrs []attribute.KeyValue
	for _, name := range f.Names() {
		if !ConfigOf(name).Trace {
			continue
		}
		b, err := Encoding.DecodeString(f.values[name])
		if err != nil {
			continue
		}
		if name == TestField {
			// A value that is no JSON string is no test's id.
			var id string
			if json.Unmarshal(b, &id) == nil {
				attrs = append(attrs, attribute.String(TestIDSpanAttribute, id))
			}
			continue
		}
		attrs = append(attrs, attribute.String(SpanAttributePrefix+name, string(b)))
	}
	return attrs
}

// ToMessage is attrs, a message's attributes, with every field of ctx in
// place of any fields attrs had: the SDK runtime publishes the message with
// those the app declares with PubSub, and leaves the rest off it. It changes
// attrs when given one, and makes one only when there is a field to add.
func ToMessage(ctx context.Context, attrs map[string]string) map[string]string {
	for key := range attrs {
		if strings.HasPrefix(key, AttributePrefix) {
			delete(attrs, key)
		}
	}
	f := From(ctx)
	if f == nil {
		return attrs
	}
	for name, v := range f.values {
		if attrs == nil {
			attrs = map[string]string{}
		}
		attrs[AttributePrefix+name] = v
	}
	return attrs
}

// FromMessage is ctx with the fields the message attributes attrs carry, in
// place of those it had, and attrs without any Request Context attribute, a
// copy if there were any.
//
// A message's attributes are whatever its publisher wrote, so only what
// could have come from an Encore publisher is taken: the SDK runtime hands
// a handler only the fields the app declares with PubSub, and of those this
// takes the ones under a valid name, in the field encoding, within the
// limits a publisher keeps to. Anything else is dropped, not trusted. Who may
// publish to the topic is the trust boundary; within it, a forged attribute
// can at most claim a field the app declared to travel on messages.
func FromMessage(ctx context.Context, attrs map[string]string) (context.Context, map[string]string) {
	var values map[string]string
	carried := false
	total := 0
	for key, v := range attrs {
		name, ok := strings.CutPrefix(key, AttributePrefix)
		if !ok {
			continue
		}
		carried = true
		if !ValidName(name) || len(v) > MaxMessageValueSize {
			continue
		}
		if _, err := Encoding.DecodeString(v); err != nil {
			continue
		}
		if total += len(v); total > MaxSize {
			continue
		}
		if values == nil {
			values = map[string]string{}
		}
		values[name] = v
	}
	if !carried {
		return ctx, attrs
	}
	rest := make(map[string]string, len(attrs))
	for key, v := range attrs {
		if !strings.HasPrefix(key, AttributePrefix) {
			rest[key] = v
		}
	}
	if values == nil {
		return ctx, rest
	}
	return with(ctx, values), rest
}
