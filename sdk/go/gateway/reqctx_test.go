package gateway

import (
	"strings"
	"testing"

	"sdk.encore.dev/v2/internal/reqfields"
	"sdk.encore.dev/v2/reqctx"
)

type testUser struct {
	ID string `json:"id"`
}

var (
	testCurrentUser = reqctx.Named[testUser]("user")
	testTenant      = reqctx.Named[string]("tenant")
)

func TestFieldsSetInOnRequestAreSentAndRead(t *testing.T) {
	req := request(&Middleware{Name: "auth"}, testView())
	// What an earlier Middleware set.
	if u, ok := Get(req, testCurrentUser); !ok || u.ID != "42" {
		t.Errorf("%v %v", u, ok)
	}
	if _, ok := Get(req, testTenant); ok {
		t.Error("a field not set")
	}
	if msg := panics(func() { _ = Set(req, testTenant, "acme") }); !strings.Contains(msg, "only for OnRequest") {
		t.Errorf("panicked with %q", msg)
	}

	req.deciding.Store(true)
	if err := Set(req, testTenant, "acme"); err != nil {
		t.Fatal(err)
	}
	if v, ok := Get(req, testTenant); !ok || v != "acme" {
		t.Errorf("%q %v", v, ok)
	}
	if want := []fieldSet{{"tenant", reqfields.Encoding.EncodeToString([]byte(`"acme"`))}}; len(req.decision.fields) != 1 || req.decision.fields[0] != want[0] {
		t.Errorf("fields %v", req.decision.fields)
	}
	// The hook's own context holds the fields it was called with.
	if u, ok := testCurrentUser.Get(req.trace); !ok || u.ID != "42" {
		t.Error("the hook's ctx lacks the request's fields")
	}

	// Too big: set nothing.
	if err := Set(req, testTenant, strings.Repeat("x", 4096)); err == nil || !strings.Contains(err.Error(), "4096") {
		t.Errorf("err %v", err)
	}
	if len(req.decision.fields) != 1 {
		t.Error("a failed Set set something")
	}
	if v, _ := Get(req, testTenant); v != "acme" {
		t.Error("a failed Set changed the field")
	}
}

func TestAFieldThatIsNotItsTypesJSONIsNotSet(t *testing.T) {
	v := testView()
	v.fields = map[string]string{"user": reqfields.Encoding.EncodeToString([]byte(`[1]`)), "tenant": "!!"}
	req := request(&Middleware{Name: "auth"}, v)
	if _, ok := Get(req, testCurrentUser); ok {
		t.Error("JSON of another type read")
	}
	if _, ok := Get(req, testTenant); ok {
		t.Error("not base64 read")
	}
}

// A Middleware's calls carry what it set: the context its hook was given
// reads the fields as Set leaves them, and one it derives with With wins.
func TestTheHooksContextCarriesFieldsSetDuringIt(t *testing.T) {
	req := request(&Middleware{Name: "auth"}, testView())
	ctx := req.trace
	if _, ok := testTenant.Get(ctx); ok {
		t.Fatal("a field not set yet")
	}
	req.deciding.Store(true)
	if err := Set(req, testTenant, "acme"); err != nil {
		t.Fatal(err)
	}
	if v, ok := testTenant.Get(ctx); !ok || v != "acme" {
		t.Errorf("the hook's context reads tenant %q, %v; want acme", v, ok)
	}
	if u, ok := testCurrentUser.Get(ctx); !ok || u.ID != "42" {
		t.Errorf("the hook's context lost an earlier field: %v %v", u, ok)
	}
	derived := testTenant.With(ctx, "other")
	if err := Set(req, testTenant, "later"); err != nil {
		t.Fatal(err)
	}
	if v, _ := testTenant.Get(derived); v != "other" {
		t.Errorf("a derived context reads tenant %q; want its own, other", v)
	}
}
