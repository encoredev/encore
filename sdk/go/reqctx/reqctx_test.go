package reqctx_test

import (
	"context"
	"encoding/base64"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"

	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

type user struct {
	ID    string `json:"id"`
	Email string `json:"email"`
}

var (
	currentUser = reqctx.NewField[user]("user", reqctx.FieldConfig{})
	sameUser    = reqctx.Named[user]("user")
	tenant      = reqctx.NewField[string]("tenant", reqctx.FieldConfig{Trace: true})
	tenantRef   = reqctx.Named[string]("tenant")
	plan        = reqctx.NewField[string]("plan", reqctx.FieldConfig{})
	blob        = reqctx.NewField[string]("blob", reqctx.FieldConfig{})
	other       = reqctx.NewField[string]("other", reqctx.FieldConfig{})
	anything    = reqctx.Named[any]("anything")
	carried     = reqctx.NewField[string]("carried", reqctx.FieldConfig{PubSub: true})
	carriedRef  = reqctx.Named[string]("carried")
	undeclared  = reqctx.Named[string]("undeclared")
)

func TestWithGetWithout(t *testing.T) {
	base := context.Background()
	if _, ok := currentUser.Get(base); ok {
		t.Fatal("a field is set in an empty context")
	}

	ctx := currentUser.With(base, user{ID: "u1", Email: "ü@example.com"})
	got, ok := currentUser.Get(ctx)
	if !ok || got != (user{ID: "u1", Email: "ü@example.com"}) {
		t.Fatalf("Get = %+v, %v", got, ok)
	}
	if got, ok := sameUser.Get(ctx); !ok || got.ID != "u1" {
		t.Errorf("a reference by name reads %+v, %v", got, ok)
	}
	if _, ok := currentUser.Get(base); ok {
		t.Error("With changed its parent context")
	}

	replaced := currentUser.With(ctx, user{ID: "u2"})
	if got, _ := currentUser.Get(replaced); got.ID != "u2" {
		t.Errorf("a field set again reads %+v", got)
	}

	without := currentUser.Without(ctx)
	if _, ok := currentUser.Get(without); ok {
		t.Error("a field is set after Without")
	}
	if _, ok := currentUser.Get(ctx); !ok {
		t.Error("Without changed its parent context")
	}
	if plan.Without(ctx) != ctx {
		t.Error("Without of a field not set made a new context")
	}
}

func TestGetDecodesACopy(t *testing.T) {
	type roles struct{ Roles []string }
	f := reqctx.Named[roles]("roles")
	ctx := f.With(context.Background(), roles{Roles: []string{"admin"}})
	got, _ := f.Get(ctx)
	got.Roles[0] = "changed"
	if again, _ := f.Get(ctx); again.Roles[0] != "admin" {
		t.Errorf("changing a value read changed the field: %v", again.Roles)
	}
}

func TestTheWireFormIsBase64URLOfTheJSON(t *testing.T) {
	ctx := currentUser.With(context.Background(), user{ID: "u1"})
	h := http.Header{}
	reqctx.Inject(ctx, h)
	want := base64.RawURLEncoding.EncodeToString([]byte(`{"id":"u1","email":""}`))
	if got := h.Get("x-encore-meta-ctx-user"); got != want {
		t.Errorf("header = %q, want %q", got, want)
	}

	// A value whose base64 pads, and uses the URL alphabet's characters.
	ctx = plan.With(context.Background(), "ÿ>")
	h = http.Header{}
	reqctx.Inject(ctx, h)
	if got := h.Get("x-encore-meta-ctx-plan"); strings.ContainsAny(got, "=+/") {
		t.Errorf("header %q is not unpadded base64url", got)
	}
	if got, _ := plan.Get(reqctx.Extract(context.Background(), h)); got != "ÿ>" {
		t.Errorf("round trip = %q", got)
	}

	// A string that is not UTF-8 has no JSON.
	mustPanic(t, "a value that is not UTF-8", func() { plan.With(context.Background(), "\xff") })
}

// encodedLen is the length of the encoding of a string of n ASCII letters.
func encodedLen(n int) int { return base64.RawURLEncoding.EncodedLen(n + 2) }

// letters is a string of ASCII letters whose encoding is n bytes, for n a
// multiple of 4.
func letters(n int) string { return strings.Repeat("a", n/4*3-2) }

func mustPanic(t *testing.T, what string, f func()) {
	t.Helper()
	defer func() {
		if recover() == nil {
			t.Errorf("%s did not panic", what)
		}
	}()
	f()
}

func TestLimits(t *testing.T) {
	ctx := context.Background()
	if n := encodedLen(len(letters(4096))); n != 4096 {
		t.Fatalf("letters(4096) encodes to %d bytes", n)
	}
	ctx = blob.With(ctx, letters(4096))
	mustPanic(t, "a field encoding to more than 4 KiB", func() { blob.With(ctx, letters(4096)+"a") })

	ctx = other.With(ctx, letters(4096))
	mustPanic(t, "fields encoding to more than 8 KiB", func() { plan.With(ctx, "x") })
	// Replacing a field counts its new value, not both.
	ctx = blob.With(ctx, letters(4092))
	plan.With(ctx, "")

	mustPanic(t, "a value with no JSON", func() { anything.With(context.Background(), func() {}) })
}

func TestAPubSubFieldEncodesToAtMost1KiB(t *testing.T) {
	ctx := carried.With(context.Background(), letters(1024))
	if got, _ := carried.Get(ctx); got != letters(1024) {
		t.Errorf("a field of 1 KiB reads %d bytes", len(got))
	}
	mustPanic(t, "a field on messages encoding to more than 1 KiB", func() {
		carried.With(context.Background(), letters(1024)+"a")
	})
	mustPanic(t, "a reference to a field on messages encoding to more than 1 KiB", func() {
		carriedRef.With(context.Background(), letters(1024)+"a")
	})
	// A field not on messages takes up to 4 KiB.
	plan.With(context.Background(), letters(1024)+"a")
}

func TestAValueOfAnotherTypeIsNotSet(t *testing.T) {
	h := http.Header{}
	h.Set("x-encore-meta-ctx-user", base64.RawURLEncoding.EncodeToString([]byte(`"just a string"`)))
	h.Set("x-encore-meta-ctx-plan", "not base64!")
	ctx := reqctx.Extract(context.Background(), h)
	if got, ok := currentUser.Get(ctx); ok {
		t.Errorf("a string reads as a user: %+v", got)
	}
	if got, ok := plan.Get(ctx); ok {
		t.Errorf("a value not in base64 reads as %q", got)
	}
}

func TestExtractAndInject(t *testing.T) {
	h := http.Header{}
	h.Set("X-Encore-Meta-Ctx-Tenant", base64.RawURLEncoding.EncodeToString([]byte(`"acme"`)))
	h.Set("Content-Type", "application/json")
	ctx := plan.With(context.Background(), "pro")
	ctx = tenant.With(ctx, "globex")
	ctx = reqctx.Extract(ctx, h)
	if got, ok := tenant.Get(ctx); !ok || got != "acme" {
		t.Errorf("tenant = %q, %v, want the header's over the context's", got, ok)
	}
	if got, ok := plan.Get(ctx); !ok || got != "pro" {
		t.Errorf("plan = %q, %v: Extract dropped a field the header does not carry", got, ok)
	}

	base := plan.With(context.Background(), "pro")
	if reqctx.Extract(base, http.Header{"Content-Type": {"text/plain"}}) != base {
		t.Error("Extract of a header with no fields made a new context")
	}

	out := http.Header{"X-Encore-Meta-Ctx-Stale": {"x"}, "Accept": {"*/*"}}
	reqctx.Inject(base, out)
	if _, ok := out["X-Encore-Meta-Ctx-Stale"]; ok {
		t.Error("Inject kept a field the context does not hold")
	}
	if out.Get("Accept") != "*/*" || out.Get("X-Encore-Meta-Ctx-Plan") == "" {
		t.Errorf("Inject set %v", out)
	}
}

func TestHandlerExtracts(t *testing.T) {
	var got string
	h := reqctx.Handler(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		got, _ = tenant.Get(r.Context())
	}))
	req := httptest.NewRequest("GET", "/", nil)
	reqctx.Inject(tenant.With(context.Background(), "acme"), req.Header)
	h.ServeHTTP(httptest.NewRecorder(), req)
	if got != "acme" {
		t.Errorf("the handler read %q", got)
	}
}

// TestThePropagatorExtractsButNeverInjects drives the global propagator as
// otelhttp does: a server extracts a request's header into its context, a
// client injects its context into the request's header.
func TestThePropagatorExtractsButNeverInjects(t *testing.T) {
	tracingtest.Install(t)
	prop := otel.GetTextMapPropagator()

	in := http.Header{}
	in.Set("traceparent", "00-0102030405060708090a0b0c0d0e0f10-1112131415161718-01")
	reqctx.Inject(currentUser.With(context.Background(), user{ID: "u1"}), in)
	ctx := prop.Extract(context.Background(), propagation.HeaderCarrier(in))
	if got, ok := currentUser.Get(ctx); !ok || got.ID != "u1" {
		t.Errorf("the server's context has user %+v, %v", got, ok)
	}
	if !trace.SpanContextFromContext(ctx).IsValid() {
		t.Error("the server's context has no trace context")
	}

	out := http.Header{}
	prop.Inject(ctx, propagation.HeaderCarrier(out))
	if out.Get("traceparent") == "" {
		t.Error("the client sent no trace context")
	}
	for key := range out {
		if strings.HasPrefix(strings.ToLower(key), "x-encore-meta-ctx-") {
			t.Errorf("the client sent %s", key)
		}
	}
	for _, f := range prop.Fields() {
		if strings.HasPrefix(f, "x-encore-meta-ctx-") {
			t.Errorf("the propagator claims %s", f)
		}
	}
}

func TestRecordedFieldsAreSpanAttributes(t *testing.T) {
	rec := tracingtest.Install(t)
	ctx := tenant.With(context.Background(), "acme")
	ctx = plan.With(ctx, "pro")
	ctx = undeclared.With(ctx, "x")
	_, span := otel.Tracer("test").Start(ctx, "op")
	span.End()

	s := rec.Find(t, "op")
	if v, ok := s.Attr("encore.ctx.tenant"); !ok || v.AsString() != `"acme"` {
		t.Errorf("encore.ctx.tenant = %v, %v", v, ok)
	}
	for _, key := range []string{"encore.ctx.plan", "encore.ctx.undeclared"} {
		if v, ok := s.Attr(attribute.Key(key)); ok {
			t.Errorf("%s = %v, a field not declared with Trace", key, v)
		}
	}

	// A reference sets the field the declaration records.
	_, span = otel.Tracer("test").Start(tenantRef.With(context.Background(), "initech"), "ref")
	span.End()
	if v, _ := rec.Find(t, "ref").Attr("encore.ctx.tenant"); v.AsString() != `"initech"` {
		t.Errorf("a reference's value is recorded as %v", v)
	}
}
