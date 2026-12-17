package api

import (
	"context"
	"encoding/json/jsontext"
	"encoding/json/v2"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync"
	"testing"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"

	"framework.encore.dev/v2/errs"
	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/tracing"
	"sdk.encore.dev/v2/tracing/tracingtest"
)

// --- the endpoints under test ---

type testService struct {
	mu   sync.Mutex
	seen []string
}

type User struct {
	ID   int64  `json:"id"`
	Name string `json:"name"`
}

type Meta struct {
	Region string `query:"region"`
}

type GetParams struct {
	*Meta
	ID      int64    `path:"id"`
	Fields  string   `query:"fields"`
	Locale  string   `header:"Accept-Language"`
	Session string   `cookie:"session"`
	Tags    []string `query:"tag"`
	Codes   []int    `header:"X-Code"`
	Verbose bool
	Ignored string `query:"-"`
}

type UserResponse struct {
	User
	Greeting string   `header:"X-Greeting"`
	Count    int      `header:"X-Count"`
	Vary     []string `header:"X-Vary"`
	Note     string   `json:"note,omitempty"`
}

func (s *testService) Get(ctx context.Context, p *GetParams) (*UserResponse, error) {
	region := ""
	if p.Meta != nil {
		region = p.Meta.Region
	}
	return &UserResponse{
		User:     User{ID: p.ID, Name: strings.Join([]string{p.Fields, p.Locale, p.Session, strings.Join(p.Tags, "+"), region, p.Ignored}, "|")},
		Greeting: "hej",
		Count:    len(p.Codes),
		Note:     map[bool]string{true: "verbose"}[p.Verbose],
	}, nil
}

type CreateParams struct {
	Name     string `json:"name"`
	Token    string `header:"X-Token"`
	PageSize int
	UserID   string
	Secret   string `json:"-"`
}

func (s *testService) Create(ctx context.Context, p *CreateParams) (*CreateParams, error) {
	return p, nil
}

func (s *testService) Fail(ctx context.Context) error {
	return &errs.Error{Code: errs.NotFound, Message: "no such user"}
}

func (s *testService) Boom(ctx context.Context) error {
	return errors.New("pq: password authentication failed")
}

func (s *testService) Nothing(ctx context.Context) error { return nil }

func (s *testService) Nil(ctx context.Context) (*User, error) { return nil, nil }

func (s *testService) Panic(ctx context.Context) error { panic("kaboom") }

func (s *testService) Who(ctx context.Context) (*User, error) {
	u, _ := currentUser.Get(ctx)
	return &u, nil
}

func (s *testService) Hook(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Content-Type", "text/plain")
	_, _ = io.WriteString(w, "hooked "+r.Method+" "+r.PathValue("rest"))
}

var currentUser = reqctx.NewField[User]("api-test-user", reqctx.FieldConfig{})

// Greeter has a value receiver.
type Greeter struct{ Word string }

func (g Greeter) Hello(ctx context.Context) (*User, error) { return &User{Name: g.Word}, nil }

// BadField has a request field that cannot travel in a header.
type BadField struct{}

type BadFieldParams struct {
	Nested map[string]string `header:"X-Nested"`
}

func (BadField) Do(ctx context.Context, p *BadFieldParams) error { return nil }

// --- helpers ---

func serviceAPI() Service[*testService] {
	return Service[*testService]{
		Routes: Routes[*testService]{
			"GET /users/{id}": {Handle: Handler((*testService).Get)},
			"/users": {
				Methods: []string{"GET", "POST"},
				Handle:  Handler((*testService).Create),
			},
			"POST /fail": {Handle: Void((*testService).Fail)},
			"POST /boom": {Handle: Void((*testService).Boom)},
			"/nothing": {
				Methods: []string{"GET", "POST"},
				Handle:  Void((*testService).Nothing),
			},
			"GET /nil":      {Handle: NoReq((*testService).Nil)},
			"GET /panic":    {Handle: Void((*testService).Panic)},
			"GET /who":      {Handle: NoReq((*testService).Who)},
			"/hook/{*rest}": {Handle: Raw((*testService).Hook)},
		},
	}
}

func newServiceServer() *Server {
	return serviceAPI().Bind(&testService{})
}

func do(t *testing.T, h http.Handler, req *http.Request) *httptest.ResponseRecorder {
	t.Helper()
	w := httptest.NewRecorder()
	h.ServeHTTP(w, req)
	return w
}

func decodeJSON[T any](t *testing.T, w *httptest.ResponseRecorder) T {
	t.Helper()
	var v T
	if err := json.Unmarshal(w.Body.Bytes(), &v); err != nil {
		t.Fatalf("the body %q is not JSON: %v", w.Body.String(), err)
	}
	return v
}

// errBody is an errs error as a client reads it.
type errBody struct {
	Code    string `json:"code"`
	Message string `json:"message"`
}

func captureWarnings(t *testing.T) *[]string {
	t.Helper()
	var got []string
	prev := warn
	warn = func(msg string, fields map[string]any) {
		b, _ := json.Marshal(fields)
		got = append(got, msg+" "+string(b))
	}
	t.Cleanup(func() { warn = prev })
	return &got
}

// --- request decoding ---

func TestAGetRequestTakesEachFieldFromItsLocation(t *testing.T) {
	s := newServiceServer()
	req := httptest.NewRequest("GET", "/users/42?fields=name&tag=a&tag=b&region=eu&verbose=true&ignored=x", nil)
	req.Header.Set("Accept-Language", "sv")
	req.Header.Add("X-Code", "1")
	req.Header.Add("X-Code", "2")
	req.AddCookie(&http.Cookie{Name: "session", Value: "s1"})
	w := do(t, s, req)
	if w.Code != 200 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	// The response's header fields are headers, and not in the body.
	if got := w.Header().Get("X-Greeting"); got != "hej" {
		t.Errorf("X-Greeting = %q", got)
	}
	if got := w.Header().Get("X-Count"); got != "2" {
		t.Errorf("X-Count = %q", got)
	}
	if _, ok := w.Header()["X-Vary"]; ok {
		t.Errorf("an empty slice header was sent")
	}
	if got := w.Header().Get("Content-Type"); got != "application/json" {
		t.Errorf("Content-Type = %q", got)
	}
	want := `{"id":42,"name":"name|sv|s1|a+b|eu|","note":"verbose"}`
	if got := w.Body.String(); got != want {
		t.Errorf("body = %s, want %s", got, want)
	}
}

func TestUntaggedFieldsAreSnakeCasedInTheQueryOfAGet(t *testing.T) {
	s := newServiceServer()
	w := do(t, s, httptest.NewRequest("GET", "/users?page_size=10&user_id=u1&name=n", nil))
	got := decodeJSON[map[string]any](t, w)
	// Named after the Go name, whatever its JSON name.
	if got["PageSize"] != float64(10) || got["UserID"] != "u1" || got["name"] != "n" {
		t.Errorf("got %v", got)
	}
}

func TestQueryFiltering(t *testing.T) {
	type input struct {
		PageSize []string
		Tags     []string `query:"tag"`
		Label    []string `query:"a b"`
	}
	q, err := newRequest(reflect.TypeFor[input](), nil)
	if err != nil {
		t.Fatal(err)
	}
	extra := "unused=" + strings.Repeat("%20", 50)
	for _, raw := range []string{
		extra + "&page_size=42&tag=a&tag=b",
		"tag=first&" + extra + "&tag&tag=%26%3B&",
		"page_size=bad%&page_size=7&" + extra + "&page_size=8",
		"&" + extra + "&&%74ag=hello+there&a+b=%2B&tag=bad;pair&tag=%zz",
		"tag=one&tag=two&tag=three&tag=four&" + extra,
		"tag=one&" + extra,
		"tag=one&" + extra + "&" + extra + "&tag=two&tag=three&tag=four",
		"tag=one&" + extra + "&tag=" + strings.Repeat("x", 512),
		extra,
	} {
		r := httptest.NewRequest("GET", "/search?"+raw, nil)
		values := r.URL.Query()
		want := &input{values["page_size"], values["tag"], values["a b"]}
		got, err := q.decode(r)
		if err != nil {
			t.Fatal(err)
		}
		if !reflect.DeepEqual(got.Interface(), want) {
			t.Errorf("%q: got %#v, want %#v", raw, got.Interface(), want)
		}
	}
}

func TestIgnoredQueryParametersCountTowardLimit(t *testing.T) {
	type input struct{ Page int }
	q, err := newRequest(reflect.TypeFor[input](), nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Setenv("GODEBUG", "urlmaxqueryparams=5")
	raw := "page=7" + strings.Repeat("&unused="+strings.Repeat("x", 48), 5)
	r := httptest.NewRequest("GET", "/search?"+raw, nil)
	v, err := q.decode(r)
	if err != nil {
		t.Fatal(err)
	}
	if got := v.Interface().(*input).Page; got != 0 {
		t.Errorf("over-limit query set Page to %d", got)
	}
}

func TestFieldsAreFoundAsEncodingJSONV2FindsThem(t *testing.T) {
	type Inner struct {
		Shadowed string
		Deep     string
	}
	type Req struct {
		Inner
		Shadowed string
		Dropped  string `json:"-"`
		Header   string `json:"-" header:"X-Kept"`
		Gone     string `query:"-"`
		hidden   string
	}
	fs, err := fields(reflect.TypeFor[Req](), requestTags)
	if err != nil {
		t.Fatal(err)
	}
	var got []string
	for _, f := range fs {
		got = append(got, f.goName+"="+f.loc.String()+":"+f.name)
	}
	want := "Deep=body field:deep,Shadowed=body field:shadowed,Header=header:X-Kept"
	if strings.Join(got, ",") != want {
		t.Errorf("fields %s, want %s", strings.Join(got, ","), want)
	}
	_ = Req{}.hidden
}

func TestAPostTakesUntaggedFieldsFromTheBody(t *testing.T) {
	s := newServiceServer()
	req := httptest.NewRequest("POST", "/users?page_size=99", strings.NewReader(`{"name":"grace","PageSize":3,"Secret":"s"}`))
	req.Header.Set("X-Token", "real")
	got := decodeJSON[map[string]any](t, do(t, s, req))
	if got["name"] != "grace" || got["PageSize"] != float64(3) {
		t.Errorf("got %v", got)
	}
}

func TestABodyCannotSetAFieldThatTravelsElsewhere(t *testing.T) {
	s := newServiceServer()
	req := httptest.NewRequest("POST", "/users", strings.NewReader(`{"name":"a","Token":"spoofed"}`))
	req.Header.Set("X-Token", "real")
	if got := do(t, s, req).Header().Get("X-Token"); got != "real" {
		t.Errorf("Token = %q, want the header's", got)
	}
	req = httptest.NewRequest("POST", "/users", strings.NewReader(`{"name":"a","Token":"spoofed"}`))
	if got := do(t, s, req).Header().Get("X-Token"); got != "" {
		t.Errorf("Token = %q, want none without the header", got)
	}
}

func TestMixedRequestBody(t *testing.T) {
	type input struct {
		ID    int            `path:"id" json:"user_id"`
		Token string         `header:"X-Token"`
		Data  jsontext.Value `json:"data"`
	}
	q, err := newRequest(reflect.TypeFor[input](), map[string]bool{"id": true})
	if err != nil {
		t.Fatal(err)
	}
	decode := func(body string) (*input, error) {
		r := httptest.NewRequest("POST", "/users/42", strings.NewReader(body))
		r.SetPathValue("id", "42")
		r.Header.Set("X-Token", "real")
		v, err := q.decode(r)
		if err != nil {
			return nil, err
		}
		return v.Interface().(*input), nil
	}
	for _, tc := range []struct{ body, want string }{
		{`{"data":{"name":"Ada"}}`, `{"name":"Ada"}`},
		{`{"user_id":false,"Token":123,"data":{"Token":true}}`, `{"Token":true}`},
		{`{"To\u006ben":123,"data":true}`, `true`},
		{`{"data":"Token"}`, `"Token"`},
		{` { "data": [ 1, 2 ] } `, `[ 1, 2 ]`},
		{`{"Token":false,"data": { "name" : "Ad\u0061" }}`, `{ "name" : "Ad\u0061" }`},
	} {
		got, err := decode(tc.body)
		if err != nil || got.ID != 42 || got.Token != "real" || string(got.Data) != tc.want {
			t.Errorf("%s: got %+v, %v, want the path, header and %s", tc.body, got, err, tc.want)
		}
	}
	for _, body := range []string{
		`{"data":1,"data":2}`,
		`{"Token":1,"To\u006ben":2}`,
		`{"Token":[1,]}`,
		`{"Token":{"x":1,"x":2}}`,
		`{"Token":0,"data":{"x":1,"x":2}}`,
		`{"data":1}{}`,
		`{"Token":1} {}`,
		"{\"data\":\"\xff\"}",
	} {
		if _, err := decode(body); err == nil {
			t.Errorf("accepted invalid JSON %q", body)
		}
	}
}

func TestDiscardRequestMembers(t *testing.T) {
	type Params struct {
		ID    int    `path:"id" json:"user_id"`
		Token string `header:"X-Token"`
	}
	type input struct {
		Params
		Query   string         `query:"q"`
		Session string         `cookie:"sid"`
		Name    string         `json:"name"`
		Nested  map[string]int `json:"nested"`
		Rest    map[string]any `json:",embed"`
	}
	q, err := newRequest(reflect.TypeFor[input](), map[string]bool{"id": true})
	if err != nil {
		t.Fatal(err)
	}
	if q.bodyType == nil {
		t.Fatal("expected a single-pass decoder")
	}
	decode := func(body string) (*input, error) {
		r := httptest.NewRequest("POST", "/users/42?q=search", strings.NewReader(body))
		r.SetPathValue("id", "42")
		r.Header.Set("X-Token", "real")
		r.Header.Set("Cookie", "sid=abc")
		v, err := q.decode(r)
		if err != nil {
			return nil, err
		}
		return v.Interface().(*input), nil
	}
	got, err := decode(`{
		"user_id": false, "To\u006ben": [1], "Query": {}, "Session": 1,
		"name": "Ada Lovelace", "nested": {"Token": 1}, "other": true
	}`)
	want := &input{
		Params:  Params{ID: 42, Token: "real"},
		Query:   "search",
		Session: "abc",
		Name:    "Ada Lovelace",
		Nested:  map[string]int{"Token": 1},
		Rest:    map[string]any{"other": true},
	}
	if err != nil || !reflect.DeepEqual(got, want) {
		t.Fatalf("got %+v, %v, want %+v", got, err, want)
	}
	for _, body := range []string{
		`{"Token":1,"To\u006ben":2}`,
		`{"Token":{"k":1,"k":2}}`,
		`{"Token":[1,]}`,
		"{\"Token\":\"\xff\"}",
		`{"Token":1} {}`,
		`{"name":false}`,
		`[]`,
	} {
		if _, err := decode(body); err == nil || strings.Contains(err.Error(), "Discard0") {
			t.Errorf("%q: %v", body, err)
		}
	}
}

type customRequest struct {
	Token string `header:"X-Token"`
	JSON  string
}

func (r *customRequest) UnmarshalJSON(b []byte) error {
	r.JSON = string(b)
	return nil
}

func TestCustomRequestSeesFilteredJSON(t *testing.T) {
	q, err := newRequest(reflect.TypeFor[customRequest](), nil)
	if err != nil {
		t.Fatal(err)
	}
	r := httptest.NewRequest("POST", "/", strings.NewReader(`{ "Token": false, "other": [ 1 ] }`))
	r.Header.Set("X-Token", "real")
	v, err := q.decode(r)
	if err != nil {
		t.Fatal(err)
	}
	if got := v.Interface().(*customRequest); got.Token != "real" || got.JSON != `{"other":[1]}` {
		t.Fatalf("got %+v", got)
	}
}

func TestAnEmptyBodyIsAZeroRequest(t *testing.T) {
	s := newServiceServer()
	w := do(t, s, httptest.NewRequest("POST", "/users", nil))
	if w.Code != 200 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
}

func TestBadValuesAreInvalidArguments(t *testing.T) {
	s := newServiceServer()
	for _, tc := range []struct {
		req  *http.Request
		want string
	}{
		{httptest.NewRequest("GET", "/users/abc", nil), `the path parameter "id": "abc" is not an integer of 64 bits`},
		{httptest.NewRequest("GET", "/users/1?verbose=maybe", nil), `the query parameter "verbose": "maybe" is not a boolean`},
		{httptest.NewRequest("POST", "/users", strings.NewReader(`{"name":`)), "the request body is not the JSON of the request"},
		{httptest.NewRequest("POST", "/users", strings.NewReader(`{"name":1}`)), "the request body is not the JSON of the request"},
	} {
		w := do(t, s, tc.req)
		got := decodeJSON[errBody](t, w)
		if w.Code != 400 || got.Code != "invalid_argument" || !strings.Contains(got.Message, tc.want) {
			t.Errorf("%s %s: %d %+v, want 400 with %q", tc.req.Method, tc.req.URL, w.Code, got, tc.want)
		}
	}
}

// --- responses and errors ---

func TestErrorsAnswerAsErrsEncodesThem(t *testing.T) {
	s := newServiceServer()
	w := do(t, s, httptest.NewRequest("POST", "/fail", nil))
	if got := decodeJSON[errBody](t, w); w.Code != 404 || got.Code != "not_found" || got.Message != "no such user" {
		t.Errorf("%d %+v", w.Code, got)
	}

	w = do(t, s, httptest.NewRequest("POST", "/boom", nil))
	got := decodeJSON[errBody](t, w)
	if w.Code != 500 || got.Code != "internal" || strings.Contains(w.Body.String(), "password") {
		t.Errorf("%d %s", w.Code, w.Body)
	}
}

func TestAPanicIsAnInternalError(t *testing.T) {
	s := newServiceServer()
	w := do(t, s, httptest.NewRequest("GET", "/panic", nil))
	if got := decodeJSON[errBody](t, w); w.Code != 500 || got.Code != "internal" {
		t.Errorf("%d %s", w.Code, w.Body)
	}
}

func TestEndpointsWithoutAResponse(t *testing.T) {
	s := newServiceServer()
	w := do(t, s, httptest.NewRequest("GET", "/nothing", nil))
	if w.Code != 200 || w.Body.Len() != 0 {
		t.Errorf("no response: %d %q", w.Code, w.Body)
	}
	w = do(t, s, httptest.NewRequest("GET", "/nil", nil))
	if w.Code != 200 || w.Body.String() != "null" {
		t.Errorf("a nil response: %d %q", w.Code, w.Body)
	}
}

func TestRawEndpointsServeTheRequestThemselves(t *testing.T) {
	s := newServiceServer()
	for _, m := range []string{"GET", "PUT", "DELETE"} {
		w := do(t, s, httptest.NewRequest(m, "/hook/a/b", nil))
		if want := "hooked " + m + " a/b"; w.Body.String() != want {
			t.Errorf("%s: %q, want %q", m, w.Body, want)
		}
	}
}

func TestAMethodTheRouteDoesNotTakeIsRefused(t *testing.T) {
	s := newServiceServer()
	if w := do(t, s, httptest.NewRequest("DELETE", "/users/1", nil)); w.Code != 405 {
		t.Errorf("status %d", w.Code)
	}
	if w := do(t, s, httptest.NewRequest("GET", "/elsewhere", nil)); w.Code != 404 {
		t.Errorf("status %d", w.Code)
	}
}

func TestWithoutKeysKeepsTheRestAsEncoded(t *testing.T) {
	got, err := withoutKeys([]byte(`{"a":"<&>","drop":1,"b":{"drop":2},"c":[1,2]}`), map[string]bool{"drop": true})
	if err != nil {
		t.Fatal(err)
	}
	if want := `{"a":"<&>","b":{"drop":2},"c":[1,2]}`; string(got) != want {
		t.Errorf("got %s, want %s", got, want)
	}
}

func TestWithoutResponseKeys(t *testing.T) {
	// Compare every combination of leading, adjacent, separated, trailing
	// and absent fields with the full decoder/encoder used for requests.
	const body = `{"a":1,"b":{"a":true},"c":[{"d":"a,b"}],"d":"<&>","q\"":1.20e+3}`
	names := []string{"a", "b", "c", "d", `q"`, "absent"}
	for mask := 1; mask < 1<<len(names); mask++ {
		keys := make(map[string]bool)
		for i, name := range names {
			if mask&(1<<i) != 0 {
				keys[name] = true
			}
		}
		want, err := withoutKeys([]byte(body), keys)
		if err != nil {
			t.Fatal(err)
		}
		got, err := withoutResponseKeys([]byte(body), keys)
		if err != nil || string(got) != string(want) {
			t.Fatalf("dropping %v: got %s, %v, want %s", keys, got, err, want)
		}
	}
	// A custom marshaler need not produce an object.
	for _, body := range []string{`{}`, `null`, `[{"a":1}]`, `"a"`} {
		got, err := withoutResponseKeys([]byte(body), map[string]bool{"a": true})
		if err != nil || string(got) != body {
			t.Errorf("got %s, %v, want %s", got, err, body)
		}
	}
}

// --- binding ---

func TestAValueReceiverTypeMayBeBoundByValue(t *testing.T) {
	s := Service[Greeter]{
		Routes: Routes[Greeter]{
			"GET /hello": {Handle: NoReq(Greeter.Hello)},
		},
	}.Bind(Greeter{Word: "hi"})
	if got := decodeJSON[User](t, do(t, s, httptest.NewRequest("GET", "/hello", nil))); got.Name != "hi" {
		t.Errorf("got %+v", got)
	}
}

func TestBindPanicsOnProgrammerErrors(t *testing.T) {
	for _, tc := range []struct {
		name string
		bind func()
		want string
	}{
		{
			name: "nil pointer receiver",
			bind: func() { serviceAPI().Bind(nil) },
			want: "receiver *api.testService is nil",
		},
		{
			name: "missing handle",
			bind: func() {
				Service[*testService]{
					Routes: Routes[*testService]{"GET /x": {}},
				}.Bind(&testService{})
			},
			want: "has no Handle",
		},
		{
			name: "methods in both key and field",
			bind: func() {
				Service[*testService]{
					Routes: Routes[*testService]{
						"GET /x": {Methods: []string{"POST"}, Handle: Void((*testService).Nothing)},
					},
				}.Bind(&testService{})
			},
			want: "specifies HTTP methods in both",
		},
		{
			name: "bad header field type",
			bind: func() {
				Service[BadField]{
					Routes: Routes[BadField]{
						"POST /do": {Handle: NoResp(BadField.Do)},
					},
				}.Bind(BadField{})
			},
			want: "the field Nested, a header, is a map[string]string, which must be a string, a boolean, a number, a type with text methods (like time.Time), or a slice of one",
		},
		{
			name: "non-struct request type",
			bind: func() {
				Stateless{
					Routes: StatelessRoutes{
						"POST /x": {Handle: FuncNoResp(func(ctx context.Context, p *int) error { return nil })},
					},
				}.Bind()
			},
			want: "request type *int must be a pointer to a struct",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got := panicked(tc.bind)
			if !strings.Contains(got, tc.want) {
				t.Errorf("panic %q, want %q", got, tc.want)
			}
		})
	}
}

func TestUseAndUseForRefuseOnceServing(t *testing.T) {
	s := newServiceServer()
	do(t, s, httptest.NewRequest("GET", "/nothing", nil))
	if got := panicked(func() { s.Use(func(h http.Handler) http.Handler { return h }) }); !strings.Contains(got, "begun serving") {
		t.Errorf("Use: %q", got)
	}
	if got := panicked(func() { s.UseFor(Exposed(), func(h http.Handler) http.Handler { return h }) }); !strings.Contains(got, "begun serving") {
		t.Errorf("UseFor: %q", got)
	}
}

// --- middleware, Request Context and tracing ---

func TestMiddlewareWrapsTheEndpointsFirstOutermost(t *testing.T) {
	s := newServiceServer()
	var order []string
	mw := func(name string) func(http.Handler) http.Handler {
		return func(next http.Handler) http.Handler {
			return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				order = append(order, name+" "+r.Pattern)
				next.ServeHTTP(w, r)
			})
		}
	}
	s.Use(mw("a"), mw("b"))
	s.Use(mw("c"))
	do(t, s, httptest.NewRequest("GET", "/users/1", nil))
	if got, want := strings.Join(order, ","), "a GET /users/{id},b GET /users/{id},c GET /users/{id}"; got != want {
		t.Errorf("order %q, want %q", got, want)
	}
}

func TestRequestsCarryTheirRequestContext(t *testing.T) {
	s := newServiceServer()
	req := httptest.NewRequest("GET", "/who", nil)
	reqctx.Inject(currentUser.With(context.Background(), User{ID: 7, Name: "ada"}), req.Header)
	if got := decodeJSON[User](t, do(t, s, req)); got.Name != "ada" {
		t.Errorf("got %+v", got)
	}
}

func installTracing(t *testing.T) *tracingtest.Recorder {
	t.Helper()
	rec := tracingtest.Install(t)
	prev := tracerProvider
	tracerProvider = func() trace.TracerProvider { return tracing.TracerProvider() }
	t.Cleanup(func() { tracerProvider = prev })
	return rec
}

func TestEachRequestHasAServerSpanNamedAfterItsRoute(t *testing.T) {
	rec := installTracing(t)
	s := newServiceServer()
	req := httptest.NewRequest("GET", "/users/42", nil)
	req.Header.Set("traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01")
	req.Header.Set("User-Agent", "test")
	do(t, s, req)

	span := rec.Find(t, "GET /users/{id}")
	if agent, ok := span.Attr("user_agent.original"); !ok || agent.AsString() != "test" {
		t.Errorf("User-Agent = %v", agent)
	}
	if span.Kind != trace.SpanKindServer {
		t.Errorf("kind %v", span.Kind)
	}
	if span.TraceID.String() != "0af7651916cd43dd8448eb211c80319c" || span.ParentSpanID.String() != "b7ad6b7169203331" {
		t.Errorf("not the trace it came with: %s %s", span.TraceID, span.ParentSpanID)
	}
	for key, want := range map[attribute.Key]attribute.Value{
		"http.route":                attribute.StringValue("/users/{id}"),
		"http.request.method":       attribute.StringValue("GET"),
		"http.response.status_code": attribute.IntValue(200),
		"url.path":                  attribute.StringValue("/users/42"),
	} {
		if got, _ := span.Attr(key); got != want {
			t.Errorf("%s = %v, want %v", key, got.Emit(), want.Emit())
		}
	}
}

func TestAFailedRequestsSpanIsAnError(t *testing.T) {
	rec := installTracing(t)
	s := newServiceServer()
	do(t, s, httptest.NewRequest("POST", "/boom", nil))
	span := rec.Find(t, "POST /boom")
	if got, _ := span.Attr("error.type"); got.AsString() != "500" {
		t.Errorf("error.type = %v", got.Emit())
	}
	if span.StatusCode.String() != "Error" {
		t.Errorf("status %v", span.StatusCode)
	}

	do(t, s, httptest.NewRequest("GET", "/panic", nil))
	span = rec.Find(t, "GET /panic")
	if got, _ := span.Attr("http.response.status_code"); got.AsInt64() != 500 {
		t.Errorf("status code %v", got.Emit())
	}
	if len(span.Events) != 1 || span.Events[0].Name != "exception" {
		t.Errorf("events %+v", span.Events)
	}
}

func TestASensitiveEndpointsSpanHasOnlyItsMethodRouteAndStatus(t *testing.T) {
	rec := installTracing(t)
	def := serviceAPI()
	rt := def.Routes["GET /users/{id}"]
	rt.Sensitive = true
	def.Routes["GET /users/{id}"] = rt
	s := def.Bind(&testService{})
	do(t, s, httptest.NewRequest("GET", "/users/42?fields=secret", nil))
	span := rec.Find(t, "GET /users/{id}")
	var keys []string
	for _, a := range span.Attrs {
		keys = append(keys, string(a.Key))
	}
	if got, want := strings.Join(keys, ","), "http.request.method,http.route,http.response.status_code"; got != want {
		t.Errorf("attributes %s, want %s", got, want)
	}
}

func TestARequestNoRouteMatchesIsNamedAfterItsMethod(t *testing.T) {
	rec := installTracing(t)
	s := newServiceServer()
	do(t, s, httptest.NewRequest("GET", "/elsewhere", nil))
	span := rec.Find(t, "GET")
	if _, ok := span.Attr("http.route"); ok {
		t.Errorf("a route without one")
	}
}

// underServe serves s as encore.Run does: mounted in a mux, under a tracer of
// the whole server.
func underServe(s *Server) http.Handler {
	mux := http.NewServeMux()
	mux.Handle("/", s)
	return tracing.Middleware(mux)
}

func TestUnderServeTheRequestHasOneSpanNamedAfterItsRoute(t *testing.T) {
	rec := installTracing(t)
	s := newServiceServer()
	req := httptest.NewRequest("GET", "/users/42", nil)
	req.Header.Set("traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01")
	do(t, underServe(s), req)

	if spans := rec.Spans(); len(spans) != 1 {
		t.Fatalf("%d spans, want 1: %+v", len(spans), spans)
	}
	span := rec.Find(t, "GET /users/{id}")
	if span.TraceID.String() != "0af7651916cd43dd8448eb211c80319c" || span.ParentSpanID.String() != "b7ad6b7169203331" {
		t.Errorf("not the trace it came with: %s %s", span.TraceID, span.ParentSpanID)
	}
	for key, want := range map[attribute.Key]attribute.Value{
		"http.route":                attribute.StringValue("/users/{id}"),
		"http.response.status_code": attribute.IntValue(200),
		"url.path":                  attribute.StringValue("/users/42"),
		"url.scheme":                attribute.StringValue("http"),
	} {
		if got, _ := span.Attr(key); got != want {
			t.Errorf("%s = %v, want %v", key, got.Emit(), want.Emit())
		}
	}
}

func TestUnderServeASensitiveEndpointsSpanHasOnlyItsMethodRouteAndStatus(t *testing.T) {
	rec := installTracing(t)
	def := serviceAPI()
	rt := def.Routes["GET /users/{id}"]
	rt.Sensitive = true
	def.Routes["GET /users/{id}"] = rt
	s := def.Bind(&testService{})
	do(t, underServe(s), httptest.NewRequest("GET", "/users/42?fields=secret", nil))
	span := rec.Find(t, "GET /users/{id}")
	var keys []string
	for _, a := range span.Attrs {
		keys = append(keys, string(a.Key))
	}
	if got, want := strings.Join(keys, ","), "http.request.method,http.route,http.response.status_code"; got != want {
		t.Errorf("attributes %s, want %s", got, want)
	}
}

func TestUnderServeAFailedRequestsSpanHasTheEndpointsError(t *testing.T) {
	rec := installTracing(t)
	s := newServiceServer()
	do(t, underServe(s), httptest.NewRequest("POST", "/boom", nil))
	span := rec.Find(t, "POST /boom")
	if got, _ := span.Attr("error.type"); got.AsString() != "500" {
		t.Errorf("error.type = %v", got.Emit())
	}
	if span.StatusCode.String() != "Error" || span.StatusMessage == "500" {
		t.Errorf("status %v %q", span.StatusCode, span.StatusMessage)
	}
}

// --- naming ---

func TestSnakeCase(t *testing.T) {
	for in, want := range map[string]string{
		"PageSize":   "page_size",
		"UserID":     "user_id",
		"HTTPServer": "http_server",
		"ID":         "id",
		"Page2Size":  "page2_size",
		"lower":      "lower",
	} {
		if got := snakeCase(in); got != want {
			t.Errorf("snakeCase(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestMuxPath(t *testing.T) {
	for in, want := range map[string]string{
		"/users/{id}":       "/users/{id}",
		"/files/{*rest}":    "/files/{rest...}",
		"/users/:id/posts":  "/users/{id}/posts",
		"/files/*rest":      "/files/{rest...}",
		"/":                 "/{$}",
		"/users/":           "/users/{$}",
		"/users.Get":        "/users.Get",
		"/a/{b}/c/{*d}":     "/a/{b}/c/{d...}",
		"/plain/with:colon": "/plain/with:colon",
	} {
		if got := muxPath(in); got != want {
			t.Errorf("muxPath(%q) = %q, want %q", in, got, want)
		}
	}
}

func panicked(f func()) (msg string) {
	defer func() {
		if v := recover(); v != nil {
			msg = v.(string)
		}
	}()
	f()
	return ""
}

func TestUnsampledRequestPropagatesWithoutCollectingURLAttributes(t *testing.T) {
	for _, mode := range []string{"standalone", "underServe"} {
		t.Run(mode, func(t *testing.T) {
			rec := installTracing(t)
			s := newServiceServer()
			s.Use(func(next http.Handler) http.Handler {
				return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
					span := trace.SpanFromContext(r.Context())
					if span.IsRecording() || span.SpanContext().TraceID().String() != "0af7651916cd43dd8448eb211c80319c" {
						t.Errorf("unexpected span context: %v", span.SpanContext())
					}
					next.ServeHTTP(w, r)
				})
			})
			var h http.Handler = s
			if mode == "underServe" {
				h = underServe(s)
			}
			r := httptest.NewRequest("GET", "/users/42?fields=name", nil)
			r.Header.Set("traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00")
			r.Header.Set("User-Agent", "test")
			if w := do(t, h, r); w.Code != http.StatusOK {
				t.Fatalf("status %d: %s", w.Code, w.Body)
			}
			spans := rec.Spans()
			if len(spans) != 1 {
				t.Fatalf("got %d ended spans, want one", len(spans))
			}
			for _, key := range []attribute.Key{"url.path", "url.query", "user_agent.original"} {
				if _, ok := spans[0].Attr(key); ok {
					t.Errorf("collected %s on a non-recording span", key)
				}
			}
		})
	}
}
