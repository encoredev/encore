package gateway

import (
	"errors"
	"fmt"
	"net/http"
	"net/netip"
	"reflect"
	"strings"
	"testing"
)

// request is a request as mw's hooks are shown v.
func request(mw *Middleware, v *view) *Request {
	reg := &registered{mw: mw}
	return newRequest(reg, &lane{}, 9, v)
}

// panics reports what fn panicked with, or "" when it did not.
func panics(fn func()) (msg string) {
	defer func() {
		if r := recover(); r != nil {
			msg = fmt.Sprint(r)
		}
	}()
	fn()
	return ""
}

func TestARequestShowsItsHeadersQueryAndCookies(t *testing.T) {
	v := testView()
	v.clientIP = netip.MustParseAddr("10.0.0.1")
	v.headers = append(v.headers, pair{"cookie", "session=s"})
	req := request(&Middleware{Name: "auth"}, v)

	if req.ID != 9 || req.Method != "GET" || req.Host != "api.example.com" || req.Path != "/users/42" ||
		req.Service != "users" || req.Route != "/users/{id}" {
		t.Errorf("%+v", req)
	}
	if req.PathParam("id") != "42" || req.PathParam("other") != "" {
		t.Error("path parameters")
	}
	if req.ClientIP() != netip.MustParseAddr("10.0.0.1") {
		t.Error("client ip")
	}
	// Header names are case-insensitive.
	if req.Header("authorization") != "Bearer t" || req.Header("AUTHORIZATION") != "Bearer t" {
		t.Error("header")
	}
	if got := req.HeaderValues("x-many"); !reflect.DeepEqual(got, []string{"a", "b"}) {
		t.Errorf("values %v", got)
	}
	if req.Header("x-absent") != "" || req.HeaderValues("x-absent") != nil {
		t.Error("a header not sent")
	}
	if req.Query("page") != "2" || !reflect.DeepEqual(req.QueryValues("page"), []string{"2"}) {
		t.Error("query")
	}
	if req.Query("debug") != "" || req.QueryValues("debug") != nil {
		t.Error("a query parameter not sent")
	}
	if c, ok := req.Cookie("session"); !ok || c != "s" {
		t.Error("cookie")
	}
	if _, ok := req.Cookie("theme"); ok {
		t.Error("a cookie not sent")
	}
	if sc := req.SpanContext(); !sc.IsValid() || !sc.IsRemote() || sc.TraceID().String() != "0af7651916cd43dd8448eb211c80319c" ||
		sc.TraceState().Get("encore") != "rc" {
		t.Errorf("span context %v", sc)
	}
}

func TestCookiesAreParsedAsTheGatewayParsesThem(t *testing.T) {
	v := testView()
	v.headers = []pair{
		{"cookie", ` session = s1 ; theme="dark"; flag; =anon; empty=; quote="; eq=a=b`},
		{"cookie", "session=s2; later=yes"},
	}
	req := request(&Middleware{Name: "m"}, v)
	for name, want := range map[string]string{
		// Names and values are trimmed; the first of a name is its value.
		"session": "s1",
		// The quotes around a value are removed, a lone one is kept.
		"theme": "dark",
		"quote": `"`,
		"empty": "",
		// A value is all after the first "=".
		"eq": "a=b",
		// Each Cookie header is read, in order.
		"later": "yes",
	} {
		if got, ok := req.Cookie(name); !ok || got != want {
			t.Errorf("%s: %q, %v; want %q", name, got, ok, want)
		}
	}
	// A pair without "=", or without a name, is no cookie.
	for _, name := range []string{"flag", "", "Session"} {
		if got, ok := req.Cookie(name); ok {
			t.Errorf("%q: %q", name, got)
		}
	}

	// The cookies are read from the headers as this Middleware edits them.
	req.deciding.Store(true)
	req.SetHeader("Cookie", "session=edited")
	if got, _ := req.Cookie("session"); got != "edited" {
		t.Errorf("after SetHeader: %q", got)
	}
	req.DelHeader("cookie")
	if _, ok := req.Cookie("session"); ok {
		t.Error("after DelHeader")
	}
}

func TestOnlyOnRequestEditsTheRequest(t *testing.T) {
	req := request(&Middleware{Name: "auth"}, testView())
	for _, fn := range []func(){
		func() { req.SetHeader("x-user", "42") },
		func() { req.AddHeader("x-user", "42") },
		func() { req.DelHeader("x-user") },
		func() { req.SetAttributes() },
		func() { req.Skip(ResponseHook) },
	} {
		if msg := panics(fn); !strings.Contains(msg, "only for OnRequest") {
			t.Errorf("panicked with %q", msg)
		}
	}

	req.deciding.Store(true)
	req.SetHeader("X-User", "42")
	req.AddHeader("x-user", "43")
	req.DelHeader("Authorization")
	req.Skip(ResponseHook | requestHook)
	// The edits show in what it reads after.
	if got := req.HeaderValues("x-user"); !reflect.DeepEqual(got, []string{"42", "43"}) {
		t.Errorf("x-user %v", got)
	}
	if req.Header("authorization") != "" {
		t.Error("deleted")
	}
	want := []headerEdit{{editSet, "X-User", "42"}, {editAdd, "x-user", "43"}, {editDel, "Authorization", ""}}
	if !reflect.DeepEqual(req.decision.edits, want) {
		t.Errorf("edits %v", req.decision.edits)
	}
	// OnRequest itself is never skipped.
	if req.decision.skip != ResponseHook {
		t.Errorf("skip %v", req.decision.skip)
	}
	for _, name := range []string{"x-encore-meta-user", "Traceparent", "content-length", "Access-Control-Allow-Origin", "connection"} {
		if msg := panics(func() { req.SetHeader(name, "v") }); !strings.Contains(msg, "Encore's to set") {
			t.Errorf("%s: panicked with %q", name, msg)
		}
	}
}

func TestOnlyOnResponseEditsTheResponse(t *testing.T) {
	resp := &Response{Status: 200, middleware: "limit", headers: []pair{{"content-type", "text/plain"}}}
	if resp.Header("Content-Type") != "text/plain" || resp.Header("server") != "" {
		t.Error("header")
	}
	if msg := panics(func() { resp.SetHeader("x-limit", "1") }); !strings.Contains(msg, "only for OnResponse") {
		t.Errorf("panicked with %q", msg)
	}
	resp.editing.Store(true)
	resp.SetHeader("Content-Type", "application/json")
	resp.AddHeader("x-limit", "1")
	if resp.Header("content-type") != "application/json" {
		t.Error("edit not shown")
	}
	if msg := panics(func() { resp.SetHeader("access-control-allow-origin", "*") }); !strings.Contains(msg, "Encore's to set") {
		t.Errorf("panicked with %q", msg)
	}
	if len(resp.edits) != 2 {
		t.Errorf("edits %v", resp.edits)
	}
}

func TestStateIsSharedByTheRequestsOfALane(t *testing.T) {
	reg := &registered{mw: &Middleware{Name: "m"}}
	l := &lane{}
	first := newRequest(reg, l, 1, testView())
	if first.State() != nil {
		t.Error("state before any is set")
	}
	first.SetState("user-42")
	if later := newRequest(reg, l, 1, testView()); later.State() != "user-42" {
		t.Error("a later hook's request does not see the state")
	}
}

func TestErrorsAnswerOrFailARequest(t *testing.T) {
	rej := Reject(Unauthenticated, "no token")
	if rejection(fmt.Errorf("wrapped: %w", rej)) != rej {
		t.Error("a wrapped Rejection answers")
	}
	if got := Reject(PermissionDenied, "not yours"); got.status != http.StatusForbidden || got.code != PermissionDenied || got.message != "not yours" {
		t.Errorf("a rejection with a code: %+v", got)
	}
	if got := ErrCode("no_such_code").HTTPStatus(); got != http.StatusInternalServerError {
		t.Errorf("an unknown code's status: %d", got)
	}
	if rejection(errors.New("db down")) != nil {
		t.Error("another error fails the hook")
	}
	if !strings.Contains(rej.Error(), "401") {
		t.Error(rej.Error())
	}
	r := Respond(http.StatusFound, http.Header{"Location": {"/login"}}, nil).WithHeader("Cache-Control", "no-store")
	if r.status != 302 || r.hasCode || r.header.Get("Location") != "/login" || r.header.Get("Cache-Control") != "no-store" {
		t.Errorf("%+v", r)
	}
}
