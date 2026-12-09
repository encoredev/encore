package clientrt

import (
	"context"
	"encoding/json/jsontext"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
	"time"

	"sdk.encore.dev/v2/clients"
)

func TestErrorAnswersTakeEncoresErrorBody(t *testing.T) {
	err := errorBody(404, []byte(`{"code":"not_found","message":"no such product","details":null}`))
	if err.Code != clients.NotFound || err.Status != 404 || err.Message != "no such product" {
		t.Errorf("Encore's error body = %+v", err)
	}

	err = errorBody(502, []byte("upstream down"))
	if err.Code != clients.Unavailable || err.Status != 502 || err.Message != "upstream down" {
		t.Errorf("a text body = %+v", err)
	}

	err = errorBody(418, nil)
	if err.Code != clients.Unknown || err.Status != 418 || err.Message != "I'm a teapot" {
		t.Errorf("no body = %+v", err)
	}

	// A code that is not one of Encore's is the status's.
	err = errorBody(409, []byte(`{"code":"taken","message":"x"}`))
	if err.Code != clients.AlreadyExists || err.Message != "x" {
		t.Errorf("an unknown code = %+v", err)
	}
}

func TestGraphQLErrorsTakeTheFirstOnesCode(t *testing.T) {
	err := graphqlError(jsontext.Value(`[
		{"message": "no user", "extensions": {"code": "NOT_FOUND"}},
		{"message": "and more"}
	]`), 200)
	if err.Code != clients.NotFound || err.Status != 404 || err.Message != "no user; and more" || len(err.GraphQLErrors) != 2 {
		t.Errorf("graphqlError = %+v", err)
	}

	err = graphqlError(jsontext.Value(`"boom"`), 500)
	if err.Code != clients.Unknown || err.Status != 500 || len(err.GraphQLErrors) != 1 || err.GraphQLErrors[0].Message != `"boom"` {
		t.Errorf("graphqlError of a string = %+v", err)
	}
}

func TestAServiceUnknownToTheRuntimePanics(t *testing.T) {
	// No runtime config: a plain `go test`. Encore gives a service every
	// service it has clients of, so the lookup panics, as env.Service does.
	defer func() {
		if r := recover(); r == nil || !strings.Contains(fmt.Sprint(r), `unknown service "nowhere"`) {
			t.Fatalf("a call to an unknown service: recovered %v", r)
		}
	}()
	_, _ = CallBytes(context.Background(), Service("nowhere"), nil, nil, &Request{Method: "GET", Path: "/"})
}

func TestACallerBaseURLSkipsTheLookup(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Write([]byte(r.URL.Path + "?" + r.URL.RawQuery))
	}))
	defer srv.Close()

	settings := &clients.ClientSettings{BaseURL: srv.URL + "/", Timeout: time.Second}
	got, err := CallBytes(context.Background(), Service("nowhere"), settings, nil, &Request{
		Method: "GET",
		Path:   "/a%2Fb",
		Query:  map[string][]string{"q": {"x y"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if string(got) != "/a/b?q=x+y" {
		t.Errorf("the mock received %q", got)
	}
}

func TestACanceledContextFailsBeforeTheCall(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	err := CallEmpty(ctx, Service("nowhere"), &clients.ClientSettings{BaseURL: "http://127.0.0.1:1"}, nil, &Request{Method: "GET", Path: "/"})
	if clients.Code(err) != clients.Canceled || !errors.Is(err, context.Canceled) {
		t.Errorf("a canceled call = %v", err)
	}
}

func TestACallsTimeoutReplacesItsClients(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		select {
		case <-time.After(200 * time.Millisecond):
		case <-r.Context().Done():
		}
	}))
	defer srv.Close()
	call := func(settings *clients.ClientSettings, opts ...clients.CallOption) error {
		return CallEmpty(context.Background(), Service("nowhere"), settings, opts, &Request{Method: "GET", Path: "/"})
	}

	if err := call(&clients.ClientSettings{BaseURL: srv.URL}, clients.WithTimeout(20*time.Millisecond)); clients.Code(err) != clients.DeadlineExceeded {
		t.Errorf("a call past its own timeout = %v", err)
	}
	if err := call(&clients.ClientSettings{BaseURL: srv.URL, Timeout: 20 * time.Millisecond}, clients.WithTimeout(5*time.Second)); err != nil {
		t.Errorf("a call given longer than its client's timeout = %v", err)
	}
	if err := call(&clients.ClientSettings{BaseURL: srv.URL, Timeout: 20 * time.Millisecond}, clients.WithTimeout(0)); err != nil {
		t.Errorf("a call that lifts its client's timeout = %v", err)
	}
	if err := call(&clients.ClientSettings{BaseURL: srv.URL, Timeout: 20 * time.Millisecond}); clients.Code(err) != clients.DeadlineExceeded {
		t.Errorf("a call past its client's timeout = %v", err)
	}
}

func TestOnlyAnAnswerHasAStatus(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	for _, tt := range []struct {
		name string
		err  *clients.CallError
		want int
	}{
		{"Encore's error body", errorBody(404, []byte(`{"code":"not_found","message":"no such product"}`)), 404},
		{"another error body", errorBody(502, []byte("upstream down")), 502},
		{"a GraphQL error", graphqlError(jsontext.Value(`[{"message":"no user","extensions":{"code":"NOT_FOUND"}}]`), 200), 404},
		{"a mock's answer", clients.NewCallError(clients.PermissionDenied, "not yours"), 403},
		{"no answer", noAnswer(context.Background(), "GET", "http://x", errors.New("connection refused")), 0},
		{"no answer in time", noAnswer(ctx, "GET", "http://x", errors.New("canceled")), 0},
		{"a required field unset", Required("GetUser", "ID"), 0},
	} {
		if tt.err.Status != tt.want {
			t.Errorf("%s: Status = %d, want %d", tt.name, tt.err.Status, tt.want)
		}
	}
}

func TestNoAnswerLeavesTheQueryOutOfItsMessage(t *testing.T) {
	u := "http://user:pass@127.0.0.1:1/users/1?token=s3cret#frag"
	cause := &url.Error{Op: "Get", URL: u, Err: errors.New("dial tcp 127.0.0.1:1: connection refused")}
	err := noAnswer(context.Background(), "GET", u, cause)
	want := "GET http://127.0.0.1:1/users/1: dial tcp 127.0.0.1:1: connection refused"
	if err.Code != clients.Unavailable || err.Message != want {
		t.Errorf("noAnswer = %q (%s), want %q", err.Message, err.Code, want)
	}
	if !errors.Is(err, cause) {
		t.Errorf("noAnswer lost its cause: %v", err.Unwrap())
	}
}

func TestANilBodyOfAnyJSONIsSentAsNull(t *testing.T) {
	var gotType, gotBody string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		gotType, gotBody = r.Header.Get("Content-Type"), string(body)
	}))
	defer srv.Close()
	err := CallEmpty(context.Background(), Service("nowhere"), &clients.ClientSettings{BaseURL: srv.URL}, nil, &Request{
		Method: "POST",
		Path:   "/events",
		JSON:   NullJSON(nil),
	})
	if err != nil {
		t.Fatal(err)
	}
	if gotType != "application/json" || gotBody != "null" {
		t.Errorf("the service received %q, %q", gotType, gotBody)
	}
	if v := NullJSON(map[string]int{"a": 1}); v == nil {
		t.Error("NullJSON of a value is nil")
	}
}

func TestAHeaderNoRequestCanCarryIsTheCallersError(t *testing.T) {
	settings := &clients.ClientSettings{BaseURL: "http://127.0.0.1:1"}
	call := func(settings *clients.ClientSettings, req *Request, opts ...clients.CallOption) error {
		return CallEmpty(context.Background(), Service("nowhere"), settings, opts, req)
	}
	get := func() *Request { return &Request{Method: "GET", Path: "/"} }
	withSpecHeader := get()
	withSpecHeader.Header = http.Header{"X-Id": {"a\r\nb"}}
	for name, err := range map[string]error{
		"a call's":        call(settings, get(), clients.WithHeader("x-tenant", "a\nb")),
		"a client's":      call(&clients.ClientSettings{BaseURL: settings.BaseURL, Header: http.Header{"a b": {"x"}}}, get()),
		"a spec header's": call(settings, withSpecHeader),
	} {
		var callErr *clients.CallError
		if !errors.As(err, &callErr) || callErr.Code != clients.InvalidArgument || callErr.Status != 0 {
			t.Errorf("%s = %v", name, err)
		}
	}
}

func TestARequiredGraphQLFieldMissingOrNullIsInternal(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Write([]byte(`{"data":{"me":null}}`))
	}))
	defer srv.Close()
	settings := &clients.ClientSettings{BaseURL: srv.URL}
	for _, field := range []string{"me", "missing"} {
		_, err := GraphQL[*struct{}](context.Background(), Service("nowhere"), settings, nil, "/graphql", "query { me }", nil, field, true)
		if clients.Code(err) != clients.Internal {
			t.Errorf("a required %s = %v", field, err)
		}
	}
	// One that may be null is nil.
	got, err := GraphQL[*struct{}](context.Background(), Service("nowhere"), settings, nil, "/graphql", "query { me }", nil, "me", false)
	if got != nil || err != nil {
		t.Errorf("an optional null = %v, %v", got, err)
	}
}

func TestWithResponseInfoHTTPAndGraphQL(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/created":
			w.Header().Set("X-Request-Id", "req-123")
			w.Header().Add("Set-Cookie", "sid=abc; Path=/; HttpOnly")
			w.Header().Add("Set-Cookie", "theme=dark")
			w.Header().Set("Trailer", "X-Checksum")
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"ok":true}`))
			w.Header().Set("X-Checksum", "sha256:xyz")
		case "/err":
			w.Header().Set("Retry-After", "30")
			w.WriteHeader(http.StatusTooManyRequests)
			_, _ = w.Write([]byte(`{"code":"resource_exhausted","message":"slow down"}`))
		case "/graphql":
			w.Header().Set("X-Gql-Trace", "tr-9")
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"data":{"ping":"pong"}}`))
		case "/graphql-err":
			w.Header().Set("X-Gql-Err", "yes")
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"errors":[{"message":"boom","extensions":{"code":"NOT_FOUND"}}]}`))
		}
	}))
	defer srv.Close()
	settings := &clients.ClientSettings{BaseURL: srv.URL}

	// HTTP success: status, headers, cookies, trailers.
	var info clients.ResponseInfo
	out, err := CallJSON[map[string]bool](context.Background(), Service("nowhere"), settings, []clients.CallOption{
		clients.WithResponseInfo(&info),
	}, &Request{Method: "POST", Path: "/created"})
	if err != nil || !out["ok"] {
		t.Fatalf("created call = %v, %v", out, err)
	}
	if info.Status != http.StatusCreated {
		t.Errorf("Status = %d, want 201", info.Status)
	}
	if got := info.Header.Get("X-Request-Id"); got != "req-123" {
		t.Errorf("X-Request-Id = %q", got)
	}
	cookies := info.Cookies()
	if len(cookies) != 2 || cookies[0].Name != "sid" || cookies[0].Value != "abc" || cookies[1].Name != "theme" {
		t.Errorf("Cookies() = %+v", cookies)
	}
	if got := info.Trailer.Get("X-Checksum"); got != "sha256:xyz" {
		t.Errorf("Trailer X-Checksum = %q", got)
	}

	// Reusing the same ResponseInfo on an HTTP error resets prior trailers/headers.
	err = CallEmpty(context.Background(), Service("nowhere"), settings, []clients.CallOption{
		clients.WithResponseInfo(&info),
	}, &Request{Method: "GET", Path: "/err"})
	if clients.Code(err) != clients.ResourceExhausted {
		t.Fatalf("err call = %v", err)
	}
	if info.Status != http.StatusTooManyRequests || info.Header.Get("Retry-After") != "30" {
		t.Errorf("error info = %+v", info)
	}
	if info.Header.Get("X-Request-Id") != "" || info.Trailer.Get("X-Checksum") != "" {
		t.Errorf("stale fields leaked on reuse: %+v", info)
	}

	// Reusing on a transport failure resets Status to 0.
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	_ = CallEmpty(ctx, Service("nowhere"), settings, []clients.CallOption{
		clients.WithResponseInfo(&info),
	}, &Request{Method: "GET", Path: "/created"})
	if info.Status != 0 || len(info.Header) != 0 || len(info.Trailer) != 0 {
		t.Errorf("canceled call left stale info: %+v", info)
	}

	// GraphQL success & error.
	pong, err := GraphQL[string](context.Background(), Service("nowhere"), settings, []clients.CallOption{
		clients.WithResponseInfo(&info),
	}, "/graphql", "query { ping }", nil, "ping", true)
	if err != nil || pong != "pong" {
		t.Fatalf("graphql = %q, %v", pong, err)
	}
	if info.Status != http.StatusOK || info.Header.Get("X-Gql-Trace") != "tr-9" {
		t.Errorf("graphql info = %+v", info)
	}

	_, err = GraphQL[string](context.Background(), Service("nowhere"), settings, []clients.CallOption{
		clients.WithResponseInfo(&info),
	}, "/graphql-err", "query { ping }", nil, "ping", true)
	if clients.Code(err) != clients.NotFound {
		t.Fatalf("graphql err = %v", err)
	}
	if info.Status != http.StatusOK || info.Header.Get("X-Gql-Err") != "yes" {
		t.Errorf("graphql err info = %+v", info)
	}
}
