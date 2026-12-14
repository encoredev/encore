package api

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"testing"

	"framework.encore.dev/v2/errs"
)

// --- interface receiver, subpackages (Sub), stateless functions ---

type UsersHandler interface {
	Get(ctx context.Context, p *struct {
		ID string `path:"id"`
	}) (*User, error)
}

type fakeUsers struct{}

func (fakeUsers) Get(ctx context.Context, p *struct {
	ID string `path:"id"`
}) (*User, error) {
	info, ok := EndpointFromContext(ctx)
	if !ok {
		return nil, errors.New("missing EndpointInfo in context")
	}
	return &User{Name: p.ID + ":" + info.Name + ":" + info.Tags["team"]}, nil
}

func TestInterfaceReceiverStandalone(t *testing.T) {
	def := Service[UsersHandler]{
		Expose: []string{"api"},
		Tags:   Tags{"team": "identity"},
		Routes: Routes[UsersHandler]{
			"GET /users/{id}": {Handle: Handler(UsersHandler.Get)},
		},
	}

	// Nil interface receiver panics clearly.
	var nilHandler UsersHandler
	if got := panicked(func() { def.Bind(nilHandler) }); !strings.Contains(got, "is nil") {
		t.Fatalf("nil interface panic = %q", got)
	}

	srv := def.Bind(fakeUsers{})
	w := do(t, srv, httptest.NewRequest("GET", "/users/42", nil))
	if w.Code != 200 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	if got := decodeJSON[User](t, w); got.Name != "42:Get:identity" {
		t.Errorf("got %+v, want Name=42:Get:identity", got)
	}
}

type adminSub struct {
	prefix string
}

func (a *adminSub) Purge(ctx context.Context) (*User, error) {
	info, _ := EndpointFromContext(ctx)
	return &User{Name: a.prefix + ":" + info.Name + ":" + info.Tags["access"] + ":" + info.Tags["team"]}, nil
}

type parentSvc struct {
	admin *adminSub
}

func (p *parentSvc) Admin() *adminSub { return p.admin }

func (p *parentSvc) Public(ctx context.Context) (*User, error) {
	info, _ := EndpointFromContext(ctx)
	return &User{Name: info.Name + ":" + strings.Join(info.Gateways, ",")}, nil
}

func (p *parentSvc) Internal(ctx context.Context) (*User, error) {
	info, _ := EndpointFromContext(ctx)
	return &User{Name: info.Name + ":" + strings.Join(info.Gateways, ",")}, nil
}

func TestGroupsSubInheritanceAndOverrides(t *testing.T) {
	adminGroup := Group[*adminSub]{
		Tags: Tags{"access": "admin"},
		Routes: Routes[*adminSub]{
			"POST /purge": {
				Name:   "purge",
				Handle: NoReq((*adminSub).Purge),
			},
		},
	}

	def := Service[*parentSvc]{
		Expose: []string{"api"},
		Tags:   Tags{"team": "core", "access": "public"},
		Routes: Routes[*parentSvc]{
			"GET /public": {Handle: NoReq((*parentSvc).Public)},
			"GET /internal": {
				// Non-nil empty slice overrides parent Expose -> internal-only!
				Expose: []string{},
				Handle: NoReq((*parentSvc).Internal),
			},
		},
		Groups: Groups[*parentSvc]{
			"/admin": Sub((*parentSvc).Admin, adminGroup),
		},
	}

	srv := def.Bind(&parentSvc{admin: &adminSub{prefix: "ok"}})

	w := do(t, srv, httptest.NewRequest("POST", "/admin/purge", nil))
	if w.Code != 200 {
		t.Fatalf("purge status %d: %s", w.Code, w.Body)
	}
	if got := decodeJSON[User](t, w); got.Name != "ok:purge:admin:core" {
		t.Errorf("purge = %+v", got)
	}

	w = do(t, srv, httptest.NewRequest("GET", "/public", nil))
	if got := decodeJSON[User](t, w); got.Name != "Public:api" {
		t.Errorf("public = %+v", got)
	}

	w = do(t, srv, httptest.NewRequest("GET", "/internal", nil))
	if got := decodeJSON[User](t, w); got.Name != "Internal:" {
		t.Errorf("internal = %+v", got)
	}
}

func healthCheck(ctx context.Context) (*User, error) {
	info, _ := EndpointFromContext(ctx)
	return &User{Name: info.Name}, nil
}

func pingFn(ctx context.Context) error { return nil }

func echoFn(ctx context.Context, p *struct {
	Msg string `json:"msg"`
}) (*User, error) {
	return &User{Name: p.Msg}, nil
}

func TestStatelessAPI(t *testing.T) {
	def := Stateless{
		Expose: []string{"api"},
		Routes: StatelessRoutes{
			"GET /healthz": {Handle: FuncNoReq(healthCheck)},
			"POST /ping":   {Handle: FuncVoid(pingFn)},
			"POST /echo":   {Handle: Func(echoFn)},
		},
	}

	srv := def.Bind()

	w := do(t, srv, httptest.NewRequest("GET", "/healthz", nil))
	if got := decodeJSON[User](t, w); w.Code != 200 || got.Name != "healthCheck" {
		t.Errorf("healthz = %d %+v", w.Code, got)
	}
	w = do(t, srv, httptest.NewRequest("POST", "/ping", nil))
	if w.Code != 200 {
		t.Errorf("ping = %d", w.Code)
	}
	w = do(t, srv, httptest.NewRequest("POST", "/echo", strings.NewReader(`{"msg":"hi"}`)))
	if got := decodeJSON[User](t, w); w.Code != 200 || got.Name != "hi" {
		t.Errorf("echo = %d %+v", w.Code, got)
	}
}

func TestTargetedMiddlewarePredicatesAndOrder(t *testing.T) {
	var traceLog []string
	record := func(label string) Middleware {
		return func(next http.Handler) http.Handler {
			return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				traceLog = append(traceLog, label)
				next.ServeHTTP(w, r)
			})
		}
	}

	def := Service[*testService]{
		Use: []Middleware{record("svc")},
		Routes: Routes[*testService]{
			"GET /pub": {
				Expose: []string{"api"},
				Tags:   Tags{"access": "public"},
				Use:    []Middleware{record("route")},
				Handle: Void((*testService).Nothing),
			},
			"/raw": {
				Expose: []string{"admin"},
				Handle: Raw((*testService).Hook),
			},
		},
		Groups: Groups[*testService]{
			"/priv": {
				Tags: Tags{"access": "admin", "audit": "yes"},
				Use:  []Middleware{record("grp")},
				Routes: Routes[*testService]{
					"POST /op": {
						Use:    []Middleware{record("op")},
						Handle: Void((*testService).Nothing),
					},
				},
			},
		},
	}

	srv := def.Bind(&testService{})
	srv.Use(record("global"))
	srv.UseFor(Exposed(), record("exposed"))
	srv.UseFor(Gateway("admin"), record("gw-admin"))
	srv.UseFor(And(HasTag("audit"), Tag("access", "admin")), record("audit-admin"))
	srv.UseFor(IsRaw(), record("raw"))
	srv.UseFor(Not(Exposed()), record("internal"))

	// Exposed route: global -> exposed -> svc -> route
	traceLog = nil
	do(t, srv, httptest.NewRequest("GET", "/pub", nil))
	if want := []string{"global", "exposed", "svc", "route"}; !slices.Equal(traceLog, want) {
		t.Errorf("/pub order = %v, want %v", traceLog, want)
	}

	// Internal admin group route: global -> audit-admin -> internal -> svc -> grp -> op
	traceLog = nil
	do(t, srv, httptest.NewRequest("POST", "/priv/op", nil))
	if want := []string{"global", "audit-admin", "internal", "svc", "grp", "op"}; !slices.Equal(traceLog, want) {
		t.Errorf("/priv/op order = %v, want %v", traceLog, want)
	}

	// Raw admin-gateway route: global -> exposed -> gw-admin -> raw -> svc
	traceLog = nil
	do(t, srv, httptest.NewRequest("PUT", "/raw", nil))
	if want := []string{"global", "exposed", "gw-admin", "raw", "svc"}; !slices.Equal(traceLog, want) {
		t.Errorf("/raw order = %v, want %v", traceLog, want)
	}

	// Unmatched 404: global runs, EndpointFromContext is false.
	var matchedOn404 bool
	srv2 := def.Bind(&testService{})
	srv2.Use(func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, matchedOn404 = EndpointFromContext(r.Context())
			next.ServeHTTP(w, r)
		})
	})
	w := do(t, srv2, httptest.NewRequest("GET", "/nope", nil))
	if w.Code != 404 || matchedOn404 {
		t.Errorf("404: status=%d matched=%v", w.Code, matchedOn404)
	}
}

func TestMiddlewareFuncEncodesErrors(t *testing.T) {
	srv := Stateless{
		Routes: StatelessRoutes{
			"GET /ok": {Handle: FuncVoid(pingFn)},
		},
	}.Bind()
	srv.Use(MiddlewareFunc(func(w http.ResponseWriter, r *http.Request, next http.Handler) error {
		switch r.Header.Get("X-Mode") {
		case "auth":
			return &errs.Error{Code: errs.Unauthenticated, Message: "missing token"}
		case "secret":
			return errors.New("db password leaked")
		case "wrapped":
			return fmt.Errorf("db password leaked: %w", &errs.Error{Code: errs.Unauthenticated, Message: "missing token"})
		}
		next.ServeHTTP(w, r)
		return nil
	}))

	req := httptest.NewRequest("GET", "/ok", nil)
	req.Header.Set("X-Mode", "auth")
	w := do(t, srv, req)
	if e := decodeJSON[errBody](t, w); w.Code != 401 || e.Code != "unauthenticated" || e.Message != "missing token" {
		t.Errorf("auth = %d %+v", w.Code, e)
	}

	req = httptest.NewRequest("GET", "/ok", nil)
	req.Header.Set("X-Mode", "wrapped")
	w = do(t, srv, req)
	if e := decodeJSON[errBody](t, w); w.Code != 401 || e.Code != "unauthenticated" || e.Message != "missing token" {
		t.Errorf("wrapped = %d %+v", w.Code, e)
	}

	req = httptest.NewRequest("GET", "/ok", nil)
	req.Header.Set("X-Mode", "secret")
	w = do(t, srv, req)
	if e := decodeJSON[errBody](t, w); w.Code != 500 || e.Code != "internal" || strings.Contains(w.Body.String(), "password") {
		t.Errorf("secret = %d %s", w.Code, w.Body)
	}

	w = do(t, srv, httptest.NewRequest("GET", "/ok", nil))
	if w.Code != 200 {
		t.Errorf("ok = %d", w.Code)
	}
}

func TestRuntimeRoutesOverlayEffectiveTagsExposureAndUnboundWarnings(t *testing.T) {
	warnings := captureWarnings(t)

	var seen EndpointInfo
	srv := Service[*testService]{
		Routes: Routes[*testService]{
			// Declared private in Go; Encore runtime config exposes it via api.expose and adds domain/service tags.
			"GET /users/{id}": {
				Tags: Tags{"team": "identity"},
				Handle: Handler(func(s *testService, ctx context.Context, p *GetParams) (*UserResponse, error) {
					seen, _ = EndpointFromContext(ctx)
					return s.Get(ctx, p)
				}),
			},
		},
	}.Bind(&testService{})

	srv.routesLoader = func() ([]route, error) {
		return []route{
			{
				Service:   "users",
				Path:      "/users/{id}",
				Methods:   []string{"GET"},
				Endpoint:  "GetUser",
				Handler:   "example.com/app/users.Service.Get",
				Tags:      map[string]string{"env": "prod", "team": "identity"},
				ExposedOn: []string{"api"},
			},
			{
				Service:  "users",
				Path:     "/lost",
				Methods:  []string{"GET"},
				Endpoint: "Lost",
				Handler:  "example.com/app/users.Service.Lost",
			},
			// Non-framework route of same service: ignored for unbound warnings.
			{
				Service:  "users",
				Path:     "/legacy",
				Methods:  []string{"GET"},
				Endpoint: "legacy",
			},
			// Another service's route (as under encore test): ignored by this server.
			{
				Service:  "billing",
				Path:     "/charge",
				Methods:  []string{"POST"},
				Endpoint: "Charge",
				Handler:  "example.com/app/billing.Service.Charge",
			},
		}, nil
	}

	var matchedExposed, matchedEnvProd bool
	srv.UseFor(Exposed(), func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			matchedExposed = true
			next.ServeHTTP(w, r)
		})
	})
	srv.UseFor(Tag("env", "prod"), func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			matchedEnvProd = true
			next.ServeHTTP(w, r)
		})
	})

	srv.EncorePrepare()

	w := do(t, srv, httptest.NewRequest("GET", "/users/7", nil))
	if w.Code != 200 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	if !matchedExposed || !matchedEnvProd {
		t.Errorf("UseFor predicates did not see overlaid metadata: exposed=%v envProd=%v", matchedExposed, matchedEnvProd)
	}
	if seen.Service != "users" || seen.Name != "GetUser" || !seen.Exposed || !slices.Equal(seen.Gateways, []string{"api"}) {
		t.Errorf("seen EndpointInfo = %+v", seen)
	}
	if seen.Tags["env"] != "prod" || seen.Tags["team"] != "identity" {
		t.Errorf("seen Tags = %+v", seen.Tags)
	}

	// Unmounted endpoint of served service answers 501 and emitted a startup warning.
	w = do(t, srv, httptest.NewRequest("GET", "/lost", nil))
	if e := decodeJSON[errBody](t, w); w.Code != 501 || e.Code != "unimplemented" {
		t.Errorf("lost = %d %+v", w.Code, e)
	}
	if w := do(t, srv, httptest.NewRequest("GET", "/legacy", nil)); w.Code != 404 {
		t.Errorf("legacy = %d", w.Code)
	}
	if w := do(t, srv, httptest.NewRequest("POST", "/charge", nil)); w.Code != 404 {
		t.Errorf("billing = %d", w.Code)
	}
	if len(*warnings) != 1 || !strings.Contains((*warnings)[0], `"endpoints":["users.Lost"]`) {
		t.Errorf("warnings = %q", *warnings)
	}
}

type hookSvc struct{}

func (*hookSvc) Hook(w http.ResponseWriter, r *http.Request) {
	info, _ := EndpointFromContext(r.Context())
	w.Header().Set("X-Service", info.Service)
	w.Header().Set("X-Endpoint", info.Name)
	w.Header().Set("X-Tier", info.Tags["tier"])
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write([]byte("hook:" + r.Method))
}

func (*hookSvc) Wildcard(w http.ResponseWriter, r *http.Request) {
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write([]byte("wild:" + r.Method))
}

func TestDefaultRawAndWildcardRoutesUnderEncore(t *testing.T) {
	warnings := captureWarnings(t)

	srv := Service[*hookSvc]{
		Routes: Routes[*hookSvc]{
			"/hook":     {Handle: Raw((*hookSvc).Hook)},
			"* /events": {Handle: Raw((*hookSvc).Wildcard)},
		},
	}.Bind(&hookSvc{})

	all8 := []string{"DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE"}
	srv.routesLoader = func() ([]route, error) {
		return []route{
			{
				Service:   "webhooks",
				Path:      "/hook",
				Methods:   all8,
				Endpoint:  "Hook",
				Handler:   "framework.encore.dev/v2/api.hookSvc.Hook",
				Tags:      map[string]string{"tier": "edge"},
				ExposedOn: []string{"api"},
				Raw:       true,
			},
			{
				Service:   "webhooks",
				Path:      "/events",
				Methods:   all8,
				Endpoint:  "Wildcard",
				Handler:   "framework.encore.dev/v2/api.hookSvc.Wildcard",
				ExposedOn: []string{"api"},
				Raw:       true,
			},
		}, nil
	}

	var exposedHits int
	srv.UseFor(Exposed(), func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			exposedHits++
			next.ServeHTTP(w, r)
		})
	})

	srv.EncorePrepare()

	if len(*warnings) != 0 {
		t.Fatalf("unexpected unbound warnings for default raw routes: %q", *warnings)
	}

	for _, method := range []string{"GET", "POST", "PUT", "DELETE", "PATCH"} {
		w := do(t, srv, httptest.NewRequest(method, "/hook", nil))
		if w.Code != http.StatusOK || w.Body.String() != "hook:"+method {
			t.Errorf("%s /hook = %d %q, want 200 hook:%s", method, w.Code, w.Body.String(), method)
		}
		if w.Header().Get("X-Service") != "webhooks" || w.Header().Get("X-Endpoint") != "Hook" || w.Header().Get("X-Tier") != "edge" {
			t.Errorf("%s /hook headers = %+v", method, w.Header())
		}

		w = do(t, srv, httptest.NewRequest(method, "/events", nil))
		if w.Code != http.StatusOK || w.Body.String() != "wild:"+method {
			t.Errorf("%s /events = %d %q, want 200 wild:%s", method, w.Code, w.Body.String(), method)
		}
	}
	if exposedHits != 10 {
		t.Errorf("UseFor(Exposed()) ran %d times, want 10", exposedHits)
	}
}

type multiSvcA struct{}

func (*multiSvcA) Health(ctx context.Context) (*User, error) {
	info, _ := EndpointFromContext(ctx)
	return &User{Name: "A:" + info.Service + ":" + info.Tags["team"]}, nil
}

type multiSvcB struct{}

func (*multiSvcB) Health(ctx context.Context) (*User, error) {
	info, _ := EndpointFromContext(ctx)
	return &User{Name: "B:" + info.Service + ":" + info.Tags["team"]}, nil
}

func TestWholeAppExecDisambiguatesSamePathRoutesByHandler(t *testing.T) {
	warnings := captureWarnings(t)

	// Verify funcHandlerID normalizes pointer, interface, and stateless handlers.
	if got := funcHandlerID((*multiSvcB).Health); got != "framework.encore.dev/v2/api.multiSvcB.Health" {
		t.Fatalf("funcHandlerID((*multiSvcB).Health) = %q", got)
	}
	if got := funcHandlerID(UsersHandler.Get); got != "framework.encore.dev/v2/api.UsersHandler.Get" {
		t.Fatalf("funcHandlerID(UsersHandler.Get) = %q", got)
	}
	if got := funcHandlerID(pingFn); got != "framework.encore.dev/v2/api.pingFn" {
		t.Fatalf("funcHandlerID(pingFn) = %q", got)
	}

	srv := Service[*multiSvcB]{
		Routes: Routes[*multiSvcB]{
			"GET /health": {Handle: NoReq((*multiSvcB).Health)},
		},
	}.Bind(&multiSvcB{})

	// Whole-app runtime routes (as under `encore exec` or unscoped `encore test`):
	// svc-a appears BEFORE svc-b with the exact same method and path.
	srv.routesLoader = func() ([]route, error) {
		return []route{
			{
				Service:   "svc-a",
				Path:      "/health",
				Methods:   []string{"GET"},
				Endpoint:  "Health",
				Handler:   "framework.encore.dev/v2/api.multiSvcA.Health",
				Tags:      map[string]string{"team": "alpha"},
				ExposedOn: []string{"api"},
			},
			{
				Service:  "svc-a",
				Path:     "/only-a",
				Methods:  []string{"GET"},
				Endpoint: "OnlyA",
				Handler:  "framework.encore.dev/v2/api.multiSvcA.OnlyA",
			},
			{
				Service:  "svc-b",
				Path:     "/health",
				Methods:  []string{"GET"},
				Endpoint: "Health",
				Handler:  "framework.encore.dev/v2/api.multiSvcB.Health",
				Tags:     map[string]string{"team": "beta"},
			},
		}, nil
	}

	var exposedRan bool
	srv.UseFor(Exposed(), func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			exposedRan = true
			next.ServeHTTP(w, r)
		})
	})

	srv.EncorePrepare()

	w := do(t, srv, httptest.NewRequest("GET", "/health", nil))
	if w.Code != http.StatusOK {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	if got := decodeJSON[User](t, w); got.Name != "B:svc-b:beta" {
		t.Errorf("got %+v, want Name=B:svc-b:beta", got)
	}
	if exposedRan {
		t.Errorf("UseFor(Exposed()) ran on svc-b's internal /health; svc-a's exposure leaked")
	}
	if w := do(t, srv, httptest.NewRequest("GET", "/only-a", nil)); w.Code != http.StatusNotFound {
		t.Errorf("/only-a = %d, want 404 (svc-a should not be treated as served)", w.Code)
	}
	if len(*warnings) != 0 {
		t.Errorf("unexpected unbound warnings: %q", *warnings)
	}

	// Ambiguous same-path routes with an unmatched closure must not inherit
	// the first service's metadata or emit unbound warnings for it.
	var ambSeen EndpointInfo
	ambSrv := Stateless{
		Routes: StatelessRoutes{
			"GET /health": {
				Tags: Tags{"local": "yes"},
				Handle: FuncNoReq(func(ctx context.Context) (*User, error) {
					ambSeen, _ = EndpointFromContext(ctx)
					return &User{Name: "ok"}, nil
				}),
			},
		},
	}.Bind()
	ambSrv.routesLoader = srv.routesLoader
	ambSrv.EncorePrepare()
	if w := do(t, ambSrv, httptest.NewRequest("GET", "/health", nil)); w.Code != http.StatusOK {
		t.Fatalf("ambiguous /health status = %d", w.Code)
	}
	if ambSeen.Service != "" || ambSeen.Exposed || ambSeen.Tags["team"] != "" || ambSeen.Tags["local"] != "yes" {
		t.Errorf("ambiguous route inherited wrong service metadata: %+v", ambSeen)
	}
	if len(*warnings) != 0 {
		t.Errorf("ambiguous route emitted unexpected unbound warnings: %q", *warnings)
	}
}

func TestRuntimeRouteFallbackUsesCanonicalPathAndServedServices(t *testing.T) {
	// Both services use the same handler name. The other endpoints
	// identify service a by path and methods alone.
	routes := []route{
		{Service: "a", Handler: "main.Get", Path: "/users/{id}", Methods: []string{"GET"}},
		{Service: "b", Handler: "main.Get", Path: "/users/{id}", Methods: []string{"GET"}},
		{Service: "a", Handler: "main.Update", Path: "/users/{id}", Methods: []string{"PUT", "PATCH"}},
		{Service: "a", Handler: "main.List", Path: "/all", Methods: allStandardMethods},
		{Service: "b", Handler: "main.List", Path: "/other", Methods: []string{"GET"}},
	}
	s := &Server{endpoints: []*endpoint{
		{handlerID: "main.Get", info: EndpointInfo{Path: "/users/:id", Methods: []string{"GET"}}},
		{info: EndpointInfo{Path: "/users/:id", Methods: []string{"PATCH", "PUT"}}},
		{info: EndpointInfo{Path: "/all"}},
	}}
	unbound := s.applyRuntimeRoutes(routes)
	if len(unbound) != 0 {
		t.Errorf("unexpected unbound routes: %v", unbound)
	}
	for _, ep := range s.endpoints {
		if ep.info.Service != "a" {
			t.Errorf("expected service a for %+v", ep.info)
		}
	}
}
