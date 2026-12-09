package reqfields

import (
	"context"
	"net/http"
	"reflect"
	"strings"
	"testing"

	"go.opentelemetry.io/otel/propagation"
)

func TestPropagatorExtractsFromAnyCarrier(t *testing.T) {
	carrier := propagation.MapCarrier{"x-encore-meta-ctx-user": "e30", "traceparent": "x"}
	ctx := Propagator{}.Extract(context.Background(), carrier)
	if v, ok := From(ctx).Get("user"); !ok || v != "e30" {
		t.Errorf("user = %q, %v", v, ok)
	}

	// Each field the carrier holds is set over the context's; the rest stay.
	had, err := Set(ctx, "plan", "InBybyI")
	if err != nil {
		t.Fatal(err)
	}
	got := Propagator{}.Extract(had, propagation.MapCarrier{"x-encore-meta-ctx-user": "bnVsbA"})
	if want := map[string]string{"user": "bnVsbA", "plan": "InBybyI"}; !reflect.DeepEqual(From(got).values, want) {
		t.Errorf("fields = %v, want %v", From(got).values, want)
	}
	if From(got).total != len("bnVsbA")+len("InBybyI") {
		t.Errorf("size = %d", From(got).total)
	}
	if same := (Propagator{}).Extract(had, propagation.MapCarrier{"traceparent": "x"}); same != had {
		t.Error("Extract of a carrier with no fields made a new context")
	}

	// Fields read are taken as they are: together they may be more than Set
	// would let them be.
	full := WithValues(context.Background(), map[string]string{"big": strings.Repeat("x", MaxSize)})
	got = Propagator{}.Extract(full, propagation.MapCarrier{"x-encore-meta-ctx-user": "bnVsbA"})
	if From(got).Len() != 2 || From(got).total != MaxSize+len("bnVsbA") {
		t.Errorf("%d fields of %d bytes, want both", From(got).Len(), From(got).total)
	}

	ctx, err = Set(context.Background(), "user", "e30")
	if err != nil {
		t.Fatal(err)
	}
	out := propagation.MapCarrier{}
	Propagator{}.Inject(ctx, out)
	if len(out) != 0 {
		t.Errorf("Inject set %v", out)
	}
}

func TestFromMessageLeavesAttributesWithoutFields(t *testing.T) {
	attrs := map[string]string{"a": "b"}
	ctx := context.Background()
	got, rest := FromMessage(ctx, attrs)
	if got != ctx || len(rest) != 1 || rest["a"] != "b" {
		t.Errorf("FromMessage = %v, %v", got, rest)
	}
}

func TestSizeTracksReplacedAndRemovedFields(t *testing.T) {
	ctx, _ := Set(context.Background(), "a", "1234")
	ctx, _ = Set(ctx, "b", "12")
	ctx, _ = Set(ctx, "a", "1")
	if n := From(ctx).size(); n != 3 {
		t.Errorf("size = %d, want 3", n)
	}
	if n := From(Unset(ctx, "b")).size(); n != 1 {
		t.Errorf("size after Unset = %d, want 1", n)
	}
}

// A message's attributes are its publisher's to write: the SDK runtime
// hands a handler only fields declared with PubSub, and of those only what
// an Encore publisher could have sent becomes Request Context.
func TestFromMessageTakesOnlyWellFormedFields(t *testing.T) {
	big := strings.Repeat("A", MaxMessageValueSize+1)
	attrs := map[string]string{
		"source":                     "web",
		AttributePrefix + "msg-user": "e30",
		AttributePrefix + "Bad_Name": "e30",
	}
	ctx, rest := FromMessage(context.Background(), attrs)
	f := From(ctx)
	if v, ok := f.Get("msg-user"); !ok || v != "e30" {
		t.Errorf("msg-user = %q, %v; want the field", v, ok)
	}
	for _, name := range []string{"Bad_Name"} {
		if _, ok := f.Get(name); ok {
			t.Errorf("%s was taken from a message attribute", name)
		}
	}
	if len(rest) != 1 || rest["source"] != "web" {
		t.Errorf("the handler's attributes are %v, want only source", rest)
	}

	for _, v := range []string{"not base64url!", big} {
		ctx, rest := FromMessage(context.Background(), map[string]string{AttributePrefix + "msg-user": v})
		if From(ctx) != nil {
			t.Errorf("took a malformed value of %d bytes", len(v))
		}
		if len(rest) != 0 {
			t.Errorf("left the attribute to the handler: %v", rest)
		}
	}
}

// A field travels as the app declares it, as the runtime config lists it,
// over what this program declares; one it does not list as declared here.
func TestConfigOfPrefersTheAppsDeclaration(t *testing.T) {
	Declare("listed", Config{})
	Declare("local-only", Config{Trace: true})
	SetDeclared(func(name string) (Config, bool) {
		if name == "listed" {
			return Config{PubSub: true, Trace: true}, true
		}
		return Config{}, false
	})
	t.Cleanup(func() { declared.Store(nil) })

	if got := ConfigOf("listed"); got != (Config{PubSub: true, Trace: true}) {
		t.Errorf("listed = %+v, want the runtime config's", got)
	}
	if got := ConfigOf("local-only"); got != (Config{Trace: true}) {
		t.Errorf("local-only = %+v, want this program's declaration", got)
	}
	if got := ConfigOf("unknown"); got != (Config{}) {
		t.Errorf("unknown = %+v, want none", got)
	}
}

// The parser checks names; a message carries only names a field could have.
func TestMessagesCarryOnlyNamesAFieldCouldHave(t *testing.T) {
	for _, name := range []string{"a1-b2", "a--b", strings.Repeat("a", 63)} {
		if !ValidName(name) {
			t.Errorf("%q is a name the parser allows", name)
		}
	}
	for _, name := range []string{"", "User", "user_id", "-user", "user-", "1user", strings.Repeat("a", 64)} {
		if ValidName(name) {
			t.Errorf("%q is a name the parser refuses", name)
		}
	}
}

func TestStripRemovesOnlyFields(t *testing.T) {
	h := http.Header{
		"X-Encore-Meta-Ctx-Plan": {"InBybyI"},
		"x-encore-meta-ctx-raw":  {"x"},
		"Traceparent":            {"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"},
	}
	Strip(h)
	want := http.Header{
		"Traceparent": {"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"},
	}
	if !reflect.DeepEqual(h, want) {
		t.Errorf("Strip left %v, want %v", h, want)
	}
}

// The field Encore carries a test's id in is recorded as the id itself,
// under one name, where an app's field is its JSON under its own.
func TestTheTestFieldIsRecordedAsTheTestsID(t *testing.T) {
	Declare(TestField, Config{PubSub: true, Trace: true})
	Declare("traced", Config{Trace: true})
	t.Cleanup(func() {
		configs.Delete(TestField)
		configs.Delete("traced")
	})

	ctx, err := Set(context.Background(), TestField, Encoding.EncodeToString([]byte(`"0123456789abcdef"`)))
	if err != nil {
		t.Fatal(err)
	}
	if ctx, err = Set(ctx, "traced", Encoding.EncodeToString([]byte(`"acme"`))); err != nil {
		t.Fatal(err)
	}
	got := map[string]string{}
	for _, kv := range SpanAttributes(ctx) {
		got[string(kv.Key)] = kv.Value.AsString()
	}
	want := map[string]string{"encore.test.id": "0123456789abcdef", "encore.ctx.traced": `"acme"`}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("the span attributes are %v, want %v", got, want)
	}

	// A value that is no JSON string is no test's id.
	ctx, _ = Set(context.Background(), TestField, Encoding.EncodeToString([]byte(`{"id":1}`)))
	if attrs := SpanAttributes(ctx); len(attrs) != 0 {
		t.Errorf("a value that is no string was recorded as %v", attrs)
	}
}
