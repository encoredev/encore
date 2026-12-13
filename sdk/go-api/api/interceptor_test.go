package api

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"testing"

	"framework.encore.dev/v2/errs"
)

func TestInterceptorOrder(t *testing.T) {
	var log []string
	record := func(name string) AnyInterceptor {
		return func(req AnyRequest, next AnyNext) AnyResponse {
			log = append(log, name)
			resp := next(req)
			log = append(log, "/"+name)
			return resp
		}
	}
	typed := func(req Request[*GetParams], next Next[*GetParams, *UserResponse]) Response[*UserResponse] {
		log = append(log, "typed")
		if req.Payload.ID != 42 || req.HTTP.PathValue("id") != "42" || req.Payload.Locale != "sv" {
			t.Errorf("decoded request: %+v", req.Payload)
		}
		if info := req.Endpoint(); info.Service != "users" || info.Name != "Get" {
			t.Errorf("endpoint: %+v", info)
		}
		req.Payload = &GetParams{ID: 7}
		resp := next(req)
		resp.Payload.Name = "changed"
		resp.Header().Add("X-From", "typed")
		log = append(log, "/typed")
		return resp
	}
	srv := Service[*testService]{
		Intercept: []AnyInterceptor{record("service")},
		Groups: Groups[*testService]{
			"/users": {
				Intercept: []AnyInterceptor{record("group")},
				Routes: Routes[*testService]{
					"GET /{id}": {
						Intercept: []AnyInterceptor{record("route")},
						Handle:    Handler((*testService).Get, typed),
					},
				},
			},
		},
	}.Bind(&testService{})
	srv.routesLoader = func() ([]route, error) {
		return []route{{
			Service: "users", Handler: "users.Service.Get", Endpoint: "Get",
			Path: "/users/{id}", Methods: []string{"GET"},
			Tags: map[string]string{"env": "prod"},
		}}, nil
	}
	predicates := 0
	srv.InterceptFor(func(ep EndpointInfo) bool {
		predicates++
		return Tag("env", "prod")(ep)
	}, record("target"))
	srv.InterceptFor(Exposed(), record("unmatched"))
	srv.Intercept(record("global"), func(req AnyRequest, next AnyNext) AnyResponse {
		resp := next(req)
		if u, ok := resp.Payload.(*UserResponse); !ok || u.ID != 7 || u.Name != "changed" {
			t.Fatalf("shared response: %+v", resp)
		}
		resp.Header().Add("X-From", "shared")
		return resp
	})
	srv.Use(func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			log = append(log, "http")
			r.Header.Set("Accept-Language", "sv")
			next.ServeHTTP(w, r)
			log = append(log, "/http")
		})
	})
	for range 2 {
		log = nil
		w := do(t, srv, httptest.NewRequest("GET", "/users/42", nil))
		if w.Code != 200 || decodeJSON[User](t, w) != (User{ID: 7, Name: "changed"}) || !slices.Equal(w.Result().Header.Values("X-From"), []string{"typed", "shared"}) {
			t.Fatalf("response: %d %v %s", w.Code, w.Header(), w.Body)
		}
		want := "http global target service group route typed /typed /route /group /service /target /global /http"
		if got := strings.Join(log, " "); got != want || predicates != 1 {
			t.Fatalf("order = %q, predicates = %d", got, predicates)
		}
	}
}

func TestInterceptorContextAndResponse(t *testing.T) {
	type key struct{}
	type result struct {
		Name   string `json:"name"`
		Status int    `encore:"httpstatus"`
		Header string `header:"X-Handler"`
	}
	calls := 0
	handler := func(ctx context.Context, req *CreateParams) (*result, error) {
		calls++
		if ctx.Value(key{}) != "from interceptor" || req.Name != "replacement" {
			t.Fatalf("handler got %v, %+v", ctx.Value(key{}), req)
		}
		return &result{Name: "original", Status: 201, Header: "yes"}, nil
	}
	typed := func(req Request[*CreateParams], next Next[*CreateParams, *result]) Response[*result] {
		if req.HTTP.Header.Get("X-Mode") == "cached" {
			return Response[*result]{Payload: &result{Name: "cached", Status: 203}}
		}
		resp := next(req.WithContext(context.WithValue(req.Context(), key{}, "from interceptor")))
		if req.Context().Value(key{}) != nil {
			t.Error("WithContext changed the original")
		}
		resp.HTTPStatus = 202
		return resp
	}
	srv := Stateless{
		Intercept: []AnyInterceptor{func(req AnyRequest, next AnyNext) AnyResponse {
			switch req.HTTP.Header.Get("X-Mode") {
			case "deny":
				resp := AnyResponse{Payload: &result{Name: "ignored"}, Err: &errs.Error{Code: errs.PermissionDenied, Message: "denied"}, HTTPStatus: 429}
				resp.Header().Set("Retry-After", "60")
				return resp
			case "replace":
				return AnyResponse{Payload: &result{Name: "replaced"}}
			}
			req.Payload = &CreateParams{Name: "replacement"}
			return next(req)
		}},
		Routes: StatelessRoutes{"/users": {Handle: Func(handler, typed)}},
	}.Bind()
	for _, tc := range []struct {
		mode   string
		status int
		body   string
	}{
		{"cached", 203, "cached"},
		{"replace", 200, "replaced"},
		{"deny", 429, "denied"},
		{"normal", 202, "original"},
	} {
		req := httptest.NewRequest("POST", "/users", nil)
		req.Header.Set("X-Mode", tc.mode)
		w := do(t, srv, req)
		if w.Code != tc.status || !strings.Contains(w.Body.String(), tc.body) {
			t.Fatalf("%s: %d %s", tc.mode, w.Code, w.Body)
		}
		if tc.mode == "deny" && (w.Result().Header.Get("Retry-After") != "60" || decodeJSON[errBody](t, w).Code != "permission_denied" || strings.Contains(w.Body.String(), "ignored")) {
			t.Errorf("error: %v %s", w.Header(), w.Body)
		}
		if tc.mode == "normal" && w.Result().Header.Get("X-Handler") != "yes" {
			t.Error("missing response struct header")
		}
	}
	if calls != 1 {
		t.Fatalf("handler ran %d times", calls)
	}
}

func TestInterceptorsSkipInvalidRawStreamAndUnmatchedRequests(t *testing.T) {
	var seen int
	srv := Stateless{Routes: StatelessRoutes{
		"POST /orders": {Handle: FuncNoResp(func(context.Context, *Order) error { return nil },
			func(req Request[*Order], next Next[*Order, NoPayload]) Response[NoPayload] {
				resp := next(req)
				resp.HTTPStatus = 204
				return resp
			})},
		"GET /raw":    {Handle: FuncRaw(func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(202) })},
		"GET /stream": {Handle: FuncStreamOut(func(context.Context, *StreamOut[User]) error { return nil })},
	}}.Bind()
	srv.Intercept(func(req AnyRequest, next AnyNext) AnyResponse {
		seen++
		resp := next(req)
		if resp.Payload != nil {
			t.Errorf("no response expected, got %T", resp.Payload)
		}
		return resp
	})
	for _, tc := range []struct {
		method, path, body string
		status             int
	}{
		{"GET", "/raw", "", 202},
		{"GET", "/stream", "", 400},
		{"GET", "/missing", "", 404},
		{"GET", "/orders", "", 405},
		{"POST", "/orders", "{", 400},
		{"POST", "/orders", "{}", 400},
		{"POST", "/orders", `{"quantity":1}`, 204},
	} {
		w := do(t, srv, httptest.NewRequest(tc.method, tc.path, strings.NewReader(tc.body)))
		if w.Code != tc.status {
			t.Errorf("%s %s: %d %s", tc.method, tc.path, w.Code, w.Body)
		}
	}
	if seen != 1 {
		t.Errorf("interceptor ran %d times", seen)
	}
}

func TestInterceptorErrorMappingAndSub(t *testing.T) {
	sentinel := errors.New("private")
	child := Group[NoService]{
		Intercept: []AnyInterceptor{func(req AnyRequest, next AnyNext) AnyResponse {
			if req.Payload != nil {
				t.Errorf("unexpected request %T", req.Payload)
			}
			resp := next(req)
			if !errors.Is(resp.Err, sentinel) {
				t.Fatalf("expected original error, got %v", resp.Err)
			}
			resp.Err = &errs.Error{Code: errs.NotFound, Message: "missing"}
			return resp
		}},
		Routes: StatelessRoutes{"/test": {
			Intercept: []AnyInterceptor{func(req AnyRequest, next AnyNext) AnyResponse {
				resp := next(req)
				resp.Header().Set("X-Route", "yes")
				return resp
			}},
			Handle: FuncVoid(func(context.Context) error { return sentinel }),
		}},
	}
	srv := Service[*testService]{Groups: Groups[*testService]{
		"/child": Sub(func(*testService) NoService { return NoService{} }, child),
	}}.Bind(&testService{})
	w := do(t, srv, httptest.NewRequest("GET", "/child/test", nil))
	if w.Code != 404 || decodeJSON[errBody](t, w).Message != "missing" || w.Result().Header.Get("X-Route") != "yes" {
		t.Errorf("response: %d %v %s", w.Code, w.Header(), w.Body)
	}
}

func TestInterceptorInvalidResults(t *testing.T) {
	for _, tc := range []struct {
		name  string
		mw    AnyInterceptor
		calls int
	}{
		{"request", func(r AnyRequest, next AnyNext) AnyResponse { r.Payload = &User{}; return next(r) }, 0},
		{"response", func(r AnyRequest, next AnyNext) AnyResponse { return AnyResponse{Payload: &CreateParams{}} }, 0},
		{"duplicate next", func(r AnyRequest, next AnyNext) AnyResponse { next(r); return next(r) }, 1},
		{"invalid status", func(r AnyRequest, next AnyNext) AnyResponse { return AnyResponse{HTTPStatus: 1000} }, 0},
		{"reserved header", func(r AnyRequest, next AnyNext) AnyResponse {
			var resp AnyResponse
			resp.Header().Set("X-Encore-Test", "invalid")
			return resp
		}, 0},
		{"panic", func(r AnyRequest, next AnyNext) AnyResponse { panic("private") }, 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			calls := 0
			handler := func(context.Context, *CreateParams) (*User, error) {
				calls++
				return &User{}, nil
			}
			srv := Stateless{Routes: StatelessRoutes{"/test": {Handle: Func(handler)}}}.Bind()
			srv.Intercept(tc.mw)
			w := do(t, srv, httptest.NewRequest("POST", "/test", nil))
			if w.Code != 500 || decodeJSON[errBody](t, w).Code != "internal" || calls != tc.calls || strings.Contains(w.Body.String(), "private") || w.Header().Get("X-Encore-Test") != "" {
				t.Errorf("response: %d %s, calls %d", w.Code, w.Body, calls)
			}
		})
	}
}

func TestInterceptRegistrationAndNilResponse(t *testing.T) {
	handler := func(context.Context) (*User, error) { return nil, nil }
	accepted := func(r Request[NoPayload], next Next[NoPayload, *User]) Response[*User] {
		resp := next(r)
		resp.HTTPStatus = 202
		return resp
	}
	srv := Stateless{Routes: StatelessRoutes{"/test": {Handle: FuncNoReq(handler, accepted)}}}.Bind()
	if got := panicked(func() { srv.InterceptFor(nil) }); !strings.Contains(got, "nil") {
		t.Errorf("nil predicate: %s", got)
	}
	srv.Intercept(func(req AnyRequest, next AnyNext) AnyResponse {
		resp := next(req)
		if resp.Payload != nil {
			t.Errorf("nil response wrapped as %T", resp.Payload)
		}
		return resp
	})
	w := do(t, srv, httptest.NewRequest("GET", "/test", nil))
	if w.Code != 202 || w.Body.String() != "null" {
		t.Errorf("nil response: %d %s", w.Code, w.Body)
	}
	for _, f := range []func(){func() { srv.Intercept() }, func() { srv.InterceptFor(Exposed()) }} {
		if got := panicked(f); !strings.Contains(got, "begun serving") {
			t.Errorf("late registration: %s", got)
		}
	}
}

func TestInterceptorHeadersWaitForSuccessfulEncoding(t *testing.T) {
	srv := Service[ReviewService]{
		Routes: Routes[ReviewService]{
			"GET /bad-status": {Handle: NoReq(ReviewService.BadStatus)},
		},
	}.Bind(ReviewService{})
	srv.Intercept(func(req AnyRequest, next AnyNext) AnyResponse {
		resp := next(req)
		resp.Header().Set("X-Success", "yes")
		return resp
	})
	w := do(t, srv, httptest.NewRequest("GET", "/bad-status", nil))
	if w.Code != 500 || w.Result().Header.Get("X-Success") != "" {
		t.Errorf("response: %d %v %s", w.Code, w.Header(), w.Body)
	}
}
