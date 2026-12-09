package gateway

import (
	"context"
	"encoding/json/v2"
	"testing"
	"time"
)

func mustJSON(t *testing.T, v any) string {
	t.Helper()
	b, err := json.Marshal(v)
	if err != nil {
		t.Fatal(err)
	}
	return string(b)
}

func TestMatchersEncodeAsTheCoresInterest(t *testing.T) {
	for _, c := range []struct {
		m    Matcher
		want string
	}{
		{Matcher{}, `{"all":[]}`},
		{All(), `{"all":[]}`},
		{AnyOf(), `{"anyOf":[]}`},
		{Not(Matcher{}), `{"not":{"all":[]}}`},
		{Service("users", "billing"), `{"service":["users","billing"]}`},
		{Route("GET", "/users/{id}"), `{"route":{"method":"GET","template":"/users/{id}"}}`},
		{Route("", "/users/{id}"), `{"route":{"template":"/users/{id}"}}`},
		{Method("POST", "PUT"), `{"method":["POST","PUT"]}`},
		{Path("/healthz"), `{"path":{"exact":"/healthz"}}`},
		{PathPrefix("/admin"), `{"path":{"prefix":"/admin"}}`},
		{PathGlob("/users/*/posts/**"), `{"path":{"glob":"/users/*/posts/**"}}`},
		{Header("Authorization", Prefix("Bearer ")), `{"header":{"cond":{"prefix":"Bearer "},"name":"Authorization"}}`},
		{Query("debug", Absent()), `{"query":{"cond":{"absent":true},"name":"debug"}}`},
		{Cookie("session", Present()), `{"cookie":{"cond":{"present":true},"name":"session"}}`},
		{Header("x-plan", OneOf("pro", "team")), `{"header":{"cond":{"oneOf":["pro","team"]},"name":"x-plan"}}`},
		{Header("x-v", Regexp("v[0-9]+")), `{"header":{"cond":{"regex":"v[0-9]+"},"name":"x-v"}}`},
		{Header("x-v", Equals("1")), `{"header":{"cond":{"equals":"1"},"name":"x-v"}}`},
		// The zero Cond is Present.
		{Header("x-tenant", Cond{}), `{"header":{"cond":{"present":true},"name":"x-tenant"}}`},
		{
			All(Service("billing"), Not(PathPrefix("/billing/webhooks")), AnyOf(Method("GET"), Header("x-admin", Present()))),
			`{"all":[{"service":["billing"]},{"not":{"path":{"prefix":"/billing/webhooks"}}},` +
				`{"anyOf":[{"method":["GET"]},{"header":{"cond":{"present":true},"name":"x-admin"}}]}]}`,
		},
	} {
		if got := mustJSON(t, c.m); got != c.want {
			t.Errorf("got  %s\nwant %s", got, c.want)
		}
	}
}

func TestAMiddlewaresSpecIsItsHooksMatchTimeoutAndPolicy(t *testing.T) {
	mw := &Middleware{
		Name:       "auth",
		Match:      Service("users"),
		Timeout:    1500 * time.Millisecond,
		OnError:    FailOpen,
		OnRequest:  func(context.Context, *Request) error { return nil },
		OnComplete: func(context.Context, *Completed) {},
	}
	spec, err := mw.spec()
	if err != nil {
		t.Fatal(err)
	}
	want := `{"interest":{"hooks":["request","complete"],"match":{"service":["users"]},` +
		`"reads":{"cookies":[],"headers":["*"],"query":["*"],"responseHeaders":["*"]}},` +
		`"name":"auth","onError":"failOpen","timeoutMs":1500}`
	if spec != want {
		t.Errorf("got  %s\nwant %s", spec, want)
	}

	// The defaults: every request, failing closed, the core's timeout.
	mw = &Middleware{Name: "meter", OnResponseBody: func(context.Context, *Request, []byte, bool) {}}
	spec, err = mw.spec()
	if err != nil {
		t.Fatal(err)
	}
	want = `{"interest":{"hooks":["responseBody"],"reads":{"cookies":[],"headers":["*"],"query":["*"],"responseHeaders":["*"]}},` +
		`"name":"meter","onError":"failClosed","timeoutMs":5000}`
	if spec != want {
		t.Errorf("got  %s\nwant %s", spec, want)
	}

	mw.OnError = ErrorPolicy(7)
	if _, err := mw.spec(); err == nil {
		t.Error("an unknown OnError encoded")
	}
}

func TestServeChecksWhatGoCan(t *testing.T) {
	hook := func(context.Context, *Request) error { return nil }
	for _, mws := range [][]*Middleware{
		{nil},
		{{Name: "idle"}},
		{{Name: "a", OnRequest: hook}, {Name: "a", OnRequest: hook}},
		{{Name: "a", OnRequest: hook, Timeout: -time.Second}},
	} {
		if err := check(mws); err == nil {
			t.Errorf("%v passed", mws)
		}
	}
	if err := check([]*Middleware{{Name: "a", OnRequest: hook}, {Name: "b", OnRequest: hook}}); err != nil {
		t.Error(err)
	}
}
