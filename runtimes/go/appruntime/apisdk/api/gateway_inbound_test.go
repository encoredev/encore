package api

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"testing"

	"github.com/benbjohnson/clock"
	"github.com/frankban/quicktest"
	jsoniter "github.com/json-iterator/go"
	"github.com/rs/zerolog"

	encore "encore.dev"
	"encore.dev/appruntime/apisdk/api/transport"
	"encore.dev/appruntime/exported/config"
	"encore.dev/appruntime/exported/model"
	"encore.dev/appruntime/shared/health"
	"encore.dev/appruntime/shared/reqtrack"
	"encore.dev/appruntime/shared/testsupport"
	"encore.dev/appruntime/shared/traceprovider"
	"encore.dev/beta/errs"
	"encore.dev/metrics"
	"encore.dev/pubsub"
)

type inboundTestAuthData struct {
	Role string
}

type inboundTestReq struct{}

// inboundTestResp reports the auth info the endpoint was called with.
type inboundTestResp struct {
	UID  string
	Role string
}

const (
	inboundTestSvc      = "svc"
	inboundTestOtherSvc = "other"
)

// newInboundTestServer returns a server for the given runtime config that hosts
// the service "svc", with an auth handler and two endpoints: "/auth", which
// requires auth, and "/private", which is private.
//
// The auth handler accepts the Authorization header "token" as the user
// "token-user".
func newInboundTestServer(t *testing.T, runtime *config.Runtime) *Server {
	t.Helper()

	RegisteredAuthDataType = reflect.TypeOf((*inboundTestAuthData)(nil))
	t.Cleanup(func() { RegisteredAuthDataType = nil })

	static := &config.Static{}
	logger := zerolog.New(io.Discard)
	rt := reqtrack.New(logger, nil, &traceprovider.DefaultFactory{})
	json := jsoniter.ConfigCompatibleWithStandardLibrary
	tsMgr := testsupport.NewManager(static, rt, logger)
	srv := NewServer(
		static, runtime, rt, nil,
		encore.NewManager(static, runtime, rt),
		pubsub.NewManager(static, runtime, rt, tsMgr, logger, json),
		logger, metrics.NewRegistry(rt, 0), health.NewCheckRegistry(), tsMgr, json, clock.New(),
	)

	srv.setAuthHandler(&AuthHandlerDesc[string]{
		Service:     inboundTestSvc,
		Endpoint:    "AuthHandler",
		HasAuthData: true,
		DecodeAuth: func(req *http.Request) (string, error) {
			if token := req.Header.Get("Authorization"); token != "" {
				return token, nil
			}
			return "", errs.B().Code(errs.Unauthenticated).Msg("missing auth param").Err()
		},
		AuthHandler: func(ctx context.Context, token string) (model.AuthInfo, error) {
			if token != "token" {
				return model.AuthInfo{}, errs.B().Code(errs.Unauthenticated).Msg("invalid token").Err()
			}
			return model.AuthInfo{UID: "token-user", UserData: &inboundTestAuthData{Role: "token-role"}}, nil
		},
	})

	endpoint := func(name, path string, access Access) *Desc[*inboundTestReq, *inboundTestResp] {
		return &Desc[*inboundTestReq, *inboundTestResp]{
			Service:  inboundTestSvc,
			Endpoint: name,
			Path:     path,
			RawPath:  path,
			Access:   access,
			Methods:  []string{"GET"},
			DecodeReq: func(req *http.Request, ps UnnamedParams, json jsoniter.API) (*inboundTestReq, UnnamedParams, error) {
				return &inboundTestReq{}, ps, nil
			},
			CloneReq:       func(r *inboundTestReq) (*inboundTestReq, error) { return r, nil },
			ReqPath:        func(r *inboundTestReq) (string, UnnamedParams, error) { return path, nil, nil },
			ReqUserPayload: func(r *inboundTestReq) any { return r },
			AppHandler: func(ctx context.Context, r *inboundTestReq) (*inboundTestResp, error) {
				resp := &inboundTestResp{}
				if curr := srv.rt.Current(); curr.Req != nil && curr.Req.RPCData != nil {
					resp.UID = string(curr.Req.RPCData.UserID)
					if data, ok := curr.Req.RPCData.AuthData.(*inboundTestAuthData); ok && data != nil {
						resp.Role = data.Role
					}
				}
				return resp, nil
			},
			EncodeResp: func(w http.ResponseWriter, json jsoniter.API, resp *inboundTestResp, status int) error {
				data, err := json.Marshal(resp)
				_, _ = w.Write(data)
				return err
			},
			CloneResp: func(r *inboundTestResp) (*inboundTestResp, error) { return r, nil },
		}
	}
	srv.registerEndpoint(endpoint("Auth", "/auth", RequiresAuth), nil)
	srv.registerEndpoint(endpoint("Private", "/private", Private), nil)

	return srv
}

// inboundTestRuntime returns a runtime config for a process hosting the
// service "svc", which accepts service-to-service calls with the given method.
func inboundTestRuntime(method string, gateway bool) *config.Runtime {
	rtCfg := &config.Runtime{
		AppSlug:        "app",
		EnvName:        "env",
		EnvCloud:       "aws",
		HostedServices: []string{inboundTestSvc},
		AuthKeys:       []config.EncoreAuthKey{{KeyID: 1, Data: []byte("0123456789abcdef0123456789abcdef")}},
		ServiceAuth:    []config.ServiceAuth{{Method: method}},
		// A service hosted elsewhere, so the server can sign calls with the method.
		ServiceDiscovery: map[string]config.Service{
			inboundTestOtherSvc: {
				Name:        inboundTestOtherSvc,
				URL:         "http://localhost:0",
				Protocol:    config.Http,
				ServiceAuth: config.ServiceAuth{Method: method},
			},
		},
	}
	if gateway {
		rtCfg.Gateways = []config.Gateway{{Name: "api-gateway", Host: "example.com"}}
	}
	return rtCfg
}

// internalCallRequest returns a request to path that carries the call metadata
// of a service-to-service call to the given endpoint, made as the user
// "meta-user" and signed by srv.
func internalCallRequest(q *quicktest.C, srv *Server, path, endpoint string) *http.Request {
	req := httptest.NewRequest("GET", path, nil)
	t := transport.HTTPRequest(req)
	t.SetMeta(calleeMetaName, inboundTestSvc+"."+endpoint)

	traceID, _ := model.GenTraceID()
	meta := CallMeta{
		TraceID: traceID,
		Internal: &InternalCallMeta{
			Caller:   ApiCaller{ServiceName: inboundTestOtherSvc, Endpoint: "Caller"},
			AuthUID:  "meta-user",
			AuthData: &inboundTestAuthData{Role: "meta-role"},
		},
	}
	err := meta.AddToRequest(srv, srv.runtime.ServiceDiscovery[inboundTestOtherSvc], t)
	q.Assert(err, quicktest.IsNil)
	return req
}

// TestInboundCallMeta checks which requests a server handles as
// service-to-service calls.
//
// A server hosting a gateway does so for calls it verifies with encore-auth.
// Any other request carrying call metadata is handled as an external request,
// with the metadata removed. A server hosting only services accepts calls with
// the methods it is configured with.
func TestInboundCallMeta(t *testing.T) {
	const (
		// internalAuth is the response of the endpoints when called as the
		// user in the call metadata, and tokenAuth as the auth handler's.
		internalAuth = `{"UID":"meta-user","Role":"meta-role"}`
		tokenAuth    = `{"UID":"token-user","Role":"token-role"}`
	)

	hasMeta := func(req *http.Request) bool {
		for key := range req.Header {
			if len(key) >= len("X-Encore-Meta-") && key[:len("X-Encore-Meta-")] == "X-Encore-Meta-" {
				return true
			}
		}
		return false
	}

	tests := []struct {
		name    string
		method  string
		gateway bool
		// modify changes the signed request before it is sent.
		modify func(req *http.Request)

		wantAuthCode    int    // "/auth" without an Authorization header
		wantAuthBody    string // if non-empty, the body of that response
		wantTokenBody   string // "/auth" with the Authorization header "token"
		wantPrivateCode int    // "/private"
		wantMetaKept    bool   // whether the request keeps its call metadata
	}{
		{
			name:            "gateway/encore-auth",
			method:          "encore-auth",
			gateway:         true,
			wantAuthCode:    200,
			wantAuthBody:    internalAuth,
			wantTokenBody:   internalAuth,
			wantPrivateCode: 200,
			wantMetaKept:    true,
		},
		{
			name:    "gateway/encore-auth/modified",
			method:  "encore-auth",
			gateway: true,
			modify: func(req *http.Request) {
				transport.HTTPRequest(req).SetMeta("UserID", "other-user")
			},
			wantAuthCode:    401,
			wantTokenBody:   tokenAuth,
			wantPrivateCode: 404,
		},
		{
			name:    "gateway/encore-auth/unknown-method",
			method:  "encore-auth",
			gateway: true,
			modify: func(req *http.Request) {
				transport.HTTPRequest(req).SetMeta("Svc-Auth-Method", "noop")
			},
			wantAuthCode:    401,
			wantTokenBody:   tokenAuth,
			wantPrivateCode: 404,
		},
		{
			name:            "gateway/noop",
			method:          "noop",
			gateway:         true,
			wantAuthCode:    401,
			wantTokenBody:   tokenAuth,
			wantPrivateCode: 404,
		},
		{
			name:            "service/noop",
			method:          "noop",
			gateway:         false,
			wantAuthCode:    200,
			wantAuthBody:    internalAuth,
			wantTokenBody:   internalAuth,
			wantPrivateCode: 200,
			wantMetaKept:    true,
		},
		{
			name:            "service/encore-auth",
			method:          "encore-auth",
			gateway:         false,
			wantAuthCode:    200,
			wantAuthBody:    internalAuth,
			wantTokenBody:   internalAuth,
			wantPrivateCode: 200,
			wantMetaKept:    true,
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			q := quicktest.New(t)
			srv := newInboundTestServer(t, inboundTestRuntime(test.method, test.gateway))

			do := func(path, endpoint, token string) (*httptest.ResponseRecorder, *http.Request) {
				req := internalCallRequest(q, srv, path, endpoint)
				if test.modify != nil {
					test.modify(req)
				}
				if token != "" {
					req.Header.Set("Authorization", token)
				}
				w := httptest.NewRecorder()
				srv.handler(w, req)
				return w, req
			}

			w, req := do("/auth", "Auth", "")
			q.Assert(w.Code, quicktest.Equals, test.wantAuthCode)
			if test.wantAuthBody != "" {
				q.Assert(w.Body.String(), quicktest.Equals, test.wantAuthBody)
			}
			q.Assert(hasMeta(req), quicktest.Equals, test.wantMetaKept)

			w, _ = do("/auth", "Auth", "token")
			q.Assert(w.Code, quicktest.Equals, 200)
			q.Assert(w.Body.String(), quicktest.Equals, test.wantTokenBody)

			w, _ = do("/private", "Private", "")
			q.Assert(w.Code, quicktest.Equals, test.wantPrivateCode)
		})
	}
}
