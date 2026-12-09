package api

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"reflect"
	"runtime"
	"strings"

	"framework.encore.dev/v2/errs"
	"framework.encore.dev/v2/internal/streamconn"
)

// MethodHandler binds a Go method or function to an endpoint route for receiver type S.
// Construct values with [Handler], [NoReq], [NoResp], [Void], [Raw],
// [HandleStreamIn], [HandleStreamOut], [HandleStreamInOut], and their
// request/response or stateless ([Func]…) variants.
type MethodHandler[S any] interface {
	bind(impl S, cfg routeConfig) (*endpoint, error)
	meta() handlerMeta
}

type handlerMeta struct {
	defaultName string
	handlerID   string
	hasReq      bool
	raw         bool
	stream      bool
}

type routeConfig struct {
	info      EndpointInfo
	handlerID string
	use       []Middleware
	streams   *streams
}

// endpoint is a route compiled and bound to its handler closure.
type endpoint struct {
	info      EndpointInfo
	handlerID string
	use       []Middleware
	serve     func(ep *endpoint, w http.ResponseWriter, r *http.Request)
	req       *request
	streams   *streams
	stream    *streamBinding
	// bodyLimit is the most bytes a request's body may hold; nil for no
	// limit.
	bodyLimit *uint64
}

type streamBinding struct {
	takes bool
	run   func(ctx context.Context, handshake any, conn streamconn.Conn) (resp any, hasResp bool, err error)
}

// ServeHTTP serves a request routed to the endpoint.
func (ep *endpoint) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if ep.stream != nil {
		ep.serveStream(w, r)
		return
	}
	// A body sent without a length fails the read that passes the limit:
	// Server.serve limits it.
	if ep.bodyLimit != nil && r.ContentLength > int64(*ep.bodyLimit) {
		ep.fail(w, r, tooLarge(int64(*ep.bodyLimit)))
		return
	}
	ep.serve(ep, w, r)
}

// fail answers r with err, encoded by the errs package, as answer has it.
func (ep *endpoint) fail(w http.ResponseWriter, r *http.Request, err error) {
	status := 0
	if errors.As(err, new(*tooLargeError)) {
		status = http.StatusRequestEntityTooLarge
	}
	errs.HTTPErrorWithCode(w, ep.answer(r, err), status)
}

func (ep *endpoint) answer(r *http.Request, err error) error {
	return answerError(r, ep.info.label(), err)
}

// answerError is the error the client is told of when r failed with err, which
// it records as the request's. Errors that are not *errs.Error use the code
// returned by errs.Code (such as database errors by SQLSTATE). Unmapped errors
// are logged and answered with code internal so internal details are not
// exposed to the client.
func answerError(r *http.Request, endpointLabel string, err error) error {
	var e *errs.Error
	switch {
	case errors.As(err, &e):
		// Convert keeps text wrapped around the *errs.Error in the trace and out
		// of the message the client is sent.
		err = errs.Convert(err)
	case errors.Is(err, context.Canceled) && r.Context().Err() != nil:
		err = &errs.Error{Code: errs.Canceled, Message: "the request was canceled"}
	case errs.Code(err) != errs.Unknown:
		// Expose only the mapped code; keep the underlying error message in the
		// trace.
		code := errs.Code(err)
		err = errs.WrapCode(err, code, strings.ReplaceAll(code.String(), "_", " "))
	default:
		diagnosticLogger().ErrorContext(r.Context(), "api: the endpoint failed", "endpoint", endpointLabel, "err", err)
		err = &errs.Error{Code: errs.Internal, Message: "an internal error occurred"}
	}
	if st, ok := r.Context().Value(stateKey{}).(*state); ok {
		st.err = err
	}
	return err
}

func funcName(fn any) string {
	rv := reflect.ValueOf(fn)
	if rv.Kind() != reflect.Func || rv.IsNil() {
		return ""
	}
	f := runtime.FuncForPC(rv.Pointer())
	if f == nil {
		return ""
	}
	name := f.Name()
	if i := strings.LastIndexByte(name, '/'); i >= 0 {
		name = name[i+1:]
	}
	if i := strings.LastIndexByte(name, '.'); i >= 0 {
		name = name[i+1:]
	}
	return strings.TrimSuffix(name, "-fm")
}

// funcHandlerID returns fn's canonical Go handler identifier matching Encore's
// parser format ("<pkg>.<Func>" or "<pkg>.<Receiver>.<Method>"), or "" if fn is
// nil or its symbol cannot be resolved.
func funcHandlerID(fn any) string {
	rv := reflect.ValueOf(fn)
	if rv.Kind() != reflect.Func || rv.IsNil() {
		return ""
	}
	f := runtime.FuncForPC(rv.Pointer())
	if f == nil {
		return ""
	}
	name := strings.TrimSuffix(f.Name(), "-fm")
	slash := strings.LastIndexByte(name, '/')
	prefix := ""
	rest := name
	if slash >= 0 {
		prefix = name[:slash+1]
		rest = name[slash+1:]
	}
	if dot := strings.IndexByte(rest, '.'); dot > 0 && strings.ContainsRune(rest[:dot], '%') {
		if unescaped, err := url.PathUnescape(rest[:dot]); err == nil {
			rest = unescaped + rest[dot:]
		}
	}
	// Normalize pointer method expressions: "pkg.(*Type).Method" -> "pkg.Type.Method".
	rest = strings.Replace(rest, ".(*", ".", 1)
	rest = strings.Replace(rest, ").", ".", 1)
	return prefix + rest
}

func checkStructType(t reflect.Type, kind string) error {
	if t.Kind() != reflect.Struct {
		return fmt.Errorf("%s type *%s must be a pointer to a struct", kind, t)
	}
	return nil
}

func compileRequest[Req any](cfg routeConfig) (*request, error) {
	t := reflect.TypeFor[Req]()
	if err := checkStructType(t, "request"); err != nil {
		return nil, err
	}
	req, err := newRequest(t, pathParams(cfg.info.Path))
	if err == nil {
		err = req.checkMethods(cfg.info.Methods)
	}
	if err != nil {
		return nil, fmt.Errorf("its request *%s: %w", t, err)
	}
	return req, nil
}

func compileResponse[Resp any]() (*response, error) {
	t := reflect.TypeFor[Resp]()
	if err := checkStructType(t, "response"); err != nil {
		return nil, err
	}
	resp, err := newResponse(t)
	if err != nil {
		return nil, fmt.Errorf("its response *%s: %w", t, err)
	}
	return resp, nil
}

type adapterFunc[S any] struct {
	m    handlerMeta
	make func(impl S, cfg routeConfig) (*endpoint, error)
}

func (a adapterFunc[S]) bind(impl S, cfg routeConfig) (*endpoint, error) {
	return a.make(impl, cfg)
}

func (a adapterFunc[S]) meta() handlerMeta { return a.m }

// --- Typed stateful adapters ---

// Handler adapts a method expression func(S, context.Context, *Req) (*Resp, error).
func Handler[S, Req, Resp any](fn func(S, context.Context, *Req) (*Resp, error)) MethodHandler[S] {
	if fn == nil {
		panic("api: Handler: nil function")
	}
	return makeHandler(funcName(fn), funcHandlerID(fn), fn)
}

func makeHandler[S, Req, Resp any](name, handlerID string, fn func(S, context.Context, *Req) (*Resp, error)) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, hasReq: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			reqCodec, err := compileRequest[Req](cfg)
			if err != nil {
				return nil, err
			}
			respCodec, err := compileResponse[Resp]()
			if err != nil {
				return nil, err
			}
			return &endpoint{
				info:      cfg.info,
				handlerID: cfg.handlerID,
				use:       cfg.use,
				req:       reqCodec,
				streams:   cfg.streams,
				serve: func(ep *endpoint, w http.ResponseWriter, r *http.Request) {
					v, err := reqCodec.decode(r)
					if err != nil {
						ep.fail(w, r, err)
						return
					}
					resp, err := fn(impl, r.Context(), v.Interface().(*Req))
					if err != nil {
						ep.fail(w, r, err)
						return
					}
					if err := respCodec.write(w, reflect.ValueOf(resp)); err != nil {
						ep.fail(w, r, err)
					}
				},
			}, nil
		},
	}
}

// NoReq adapts a method expression func(S, context.Context) (*Resp, error).
func NoReq[S, Resp any](fn func(S, context.Context) (*Resp, error)) MethodHandler[S] {
	if fn == nil {
		panic("api: NoReq: nil function")
	}
	return makeNoReq(funcName(fn), funcHandlerID(fn), fn)
}

func makeNoReq[S, Resp any](name, handlerID string, fn func(S, context.Context) (*Resp, error)) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			respCodec, err := compileResponse[Resp]()
			if err != nil {
				return nil, err
			}
			return &endpoint{
				info:      cfg.info,
				handlerID: cfg.handlerID,
				use:       cfg.use,
				streams:   cfg.streams,
				serve: func(ep *endpoint, w http.ResponseWriter, r *http.Request) {
					resp, err := fn(impl, r.Context())
					if err != nil {
						ep.fail(w, r, err)
						return
					}
					if err := respCodec.write(w, reflect.ValueOf(resp)); err != nil {
						ep.fail(w, r, err)
					}
				},
			}, nil
		},
	}
}

// NoResp adapts a method expression func(S, context.Context, *Req) error.
func NoResp[S, Req any](fn func(S, context.Context, *Req) error) MethodHandler[S] {
	if fn == nil {
		panic("api: NoResp: nil function")
	}
	return makeNoResp(funcName(fn), funcHandlerID(fn), fn)
}

func makeNoResp[S, Req any](name, handlerID string, fn func(S, context.Context, *Req) error) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, hasReq: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			reqCodec, err := compileRequest[Req](cfg)
			if err != nil {
				return nil, err
			}
			return &endpoint{
				info:      cfg.info,
				handlerID: cfg.handlerID,
				use:       cfg.use,
				req:       reqCodec,
				streams:   cfg.streams,
				serve: func(ep *endpoint, w http.ResponseWriter, r *http.Request) {
					v, err := reqCodec.decode(r)
					if err != nil {
						ep.fail(w, r, err)
						return
					}
					if err := fn(impl, r.Context(), v.Interface().(*Req)); err != nil {
						ep.fail(w, r, err)
						return
					}
					w.WriteHeader(http.StatusOK)
				},
			}, nil
		},
	}
}

// Void adapts a method expression func(S, context.Context) error.
func Void[S any](fn func(S, context.Context) error) MethodHandler[S] {
	if fn == nil {
		panic("api: Void: nil function")
	}
	return makeVoid(funcName(fn), funcHandlerID(fn), fn)
}

func makeVoid[S any](name, handlerID string, fn func(S, context.Context) error) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			return &endpoint{
				info:      cfg.info,
				handlerID: cfg.handlerID,
				use:       cfg.use,
				streams:   cfg.streams,
				serve: func(ep *endpoint, w http.ResponseWriter, r *http.Request) {
					if err := fn(impl, r.Context()); err != nil {
						ep.fail(w, r, err)
						return
					}
					w.WriteHeader(http.StatusOK)
				},
			}, nil
		},
	}
}

// Raw adapts a raw HTTP method expression func(S, http.ResponseWriter, *http.Request).
func Raw[S any](fn func(S, http.ResponseWriter, *http.Request)) MethodHandler[S] {
	if fn == nil {
		panic("api: Raw: nil function")
	}
	return makeRaw(funcName(fn), funcHandlerID(fn), fn)
}

func makeRaw[S any](name, handlerID string, fn func(S, http.ResponseWriter, *http.Request)) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, raw: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			return &endpoint{
				info:      cfg.info,
				handlerID: cfg.handlerID,
				use:       cfg.use,
				streams:   cfg.streams,
				serve: func(_ *endpoint, w http.ResponseWriter, r *http.Request) {
					fn(impl, w, r)
				},
			}, nil
		},
	}
}

// --- Stream stateful adapters ---

func bindStreamEndpoint[S any](
	cfg routeConfig,
	reqCodec *request,
	takes bool,
	msgTypes []reflect.Type,
	respType reflect.Type,
	run func(ctx context.Context, handshake any, conn streamconn.Conn) (any, bool, error),
) (*endpoint, error) {
	for _, t := range msgTypes {
		if err := checkMessage(t); err != nil {
			return nil, fmt.Errorf("its message %s: %w", t, err)
		}
	}
	if respType != nil {
		if err := checkStructType(respType, "response"); err != nil {
			return nil, err
		}
		if err := checkMessage(respType); err != nil {
			return nil, fmt.Errorf("its response *%s: %w", respType, err)
		}
	}
	return &endpoint{
		info:      cfg.info,
		handlerID: cfg.handlerID,
		use:       cfg.use,
		req:       reqCodec,
		streams:   cfg.streams,
		stream:    &streamBinding{takes: takes, run: run},
	}, nil
}

// HandleStreamIn adapts func(S, context.Context, *StreamIn[In]) error.
func HandleStreamIn[S, In any](fn func(S, context.Context, *StreamIn[In]) error) MethodHandler[S] {
	if fn == nil {
		panic("api: HandleStreamIn: nil function")
	}
	return makeStreamIn(funcName(fn), funcHandlerID(fn), fn)
}

func makeStreamIn[S, In any](name, handlerID string, fn func(S, context.Context, *StreamIn[In]) error) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, stream: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			return bindStreamEndpoint[S](cfg, nil, true, []reflect.Type{reflect.TypeFor[In]()}, nil,
				func(ctx context.Context, _ any, conn streamconn.Conn) (any, bool, error) {
					return nil, false, fn(impl, ctx, &StreamIn[In]{conn: conn})
				},
			)
		},
	}
}

// HandleStreamInReq adapts func(S, context.Context, *Req, *StreamIn[In]) error.
func HandleStreamInReq[S, Req, In any](fn func(S, context.Context, *Req, *StreamIn[In]) error) MethodHandler[S] {
	if fn == nil {
		panic("api: HandleStreamInReq: nil function")
	}
	return makeStreamInReq(funcName(fn), funcHandlerID(fn), fn)
}

func makeStreamInReq[S, Req, In any](name, handlerID string, fn func(S, context.Context, *Req, *StreamIn[In]) error) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, hasReq: true, stream: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			reqCodec, err := compileRequest[Req](cfg)
			if err != nil {
				return nil, err
			}
			return bindStreamEndpoint[S](cfg, reqCodec, true, []reflect.Type{reflect.TypeFor[In]()}, nil,
				func(ctx context.Context, handshake any, conn streamconn.Conn) (any, bool, error) {
					return nil, false, fn(impl, ctx, handshake.(*Req), &StreamIn[In]{conn: conn})
				},
			)
		},
	}
}

// HandleStreamInResp adapts func(S, context.Context, *StreamIn[In]) (*Resp, error).
func HandleStreamInResp[S, In, Resp any](fn func(S, context.Context, *StreamIn[In]) (*Resp, error)) MethodHandler[S] {
	if fn == nil {
		panic("api: HandleStreamInResp: nil function")
	}
	return makeStreamInResp(funcName(fn), funcHandlerID(fn), fn)
}

func makeStreamInResp[S, In, Resp any](name, handlerID string, fn func(S, context.Context, *StreamIn[In]) (*Resp, error)) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, stream: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			return bindStreamEndpoint[S](cfg, nil, true, []reflect.Type{reflect.TypeFor[In]()}, reflect.TypeFor[Resp](),
				func(ctx context.Context, _ any, conn streamconn.Conn) (any, bool, error) {
					resp, err := fn(impl, ctx, &StreamIn[In]{conn: conn})
					return resp, true, err
				},
			)
		},
	}
}

// HandleStreamInReqResp adapts func(S, context.Context, *Req, *StreamIn[In]) (*Resp, error).
func HandleStreamInReqResp[S, Req, In, Resp any](fn func(S, context.Context, *Req, *StreamIn[In]) (*Resp, error)) MethodHandler[S] {
	if fn == nil {
		panic("api: HandleStreamInReqResp: nil function")
	}
	return makeStreamInReqResp(funcName(fn), funcHandlerID(fn), fn)
}

func makeStreamInReqResp[S, Req, In, Resp any](name, handlerID string, fn func(S, context.Context, *Req, *StreamIn[In]) (*Resp, error)) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, hasReq: true, stream: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			reqCodec, err := compileRequest[Req](cfg)
			if err != nil {
				return nil, err
			}
			return bindStreamEndpoint[S](cfg, reqCodec, true, []reflect.Type{reflect.TypeFor[In]()}, reflect.TypeFor[Resp](),
				func(ctx context.Context, handshake any, conn streamconn.Conn) (any, bool, error) {
					resp, err := fn(impl, ctx, handshake.(*Req), &StreamIn[In]{conn: conn})
					return resp, true, err
				},
			)
		},
	}
}

// HandleStreamOut adapts func(S, context.Context, *StreamOut[Out]) error.
func HandleStreamOut[S, Out any](fn func(S, context.Context, *StreamOut[Out]) error) MethodHandler[S] {
	if fn == nil {
		panic("api: HandleStreamOut: nil function")
	}
	return makeStreamOut(funcName(fn), funcHandlerID(fn), fn)
}

func makeStreamOut[S, Out any](name, handlerID string, fn func(S, context.Context, *StreamOut[Out]) error) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, stream: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			return bindStreamEndpoint[S](cfg, nil, false, []reflect.Type{reflect.TypeFor[Out]()}, nil,
				func(ctx context.Context, _ any, conn streamconn.Conn) (any, bool, error) {
					return nil, false, fn(impl, ctx, &StreamOut[Out]{conn: conn})
				},
			)
		},
	}
}

// HandleStreamOutReq adapts func(S, context.Context, *Req, *StreamOut[Out]) error.
func HandleStreamOutReq[S, Req, Out any](fn func(S, context.Context, *Req, *StreamOut[Out]) error) MethodHandler[S] {
	if fn == nil {
		panic("api: HandleStreamOutReq: nil function")
	}
	return makeStreamOutReq(funcName(fn), funcHandlerID(fn), fn)
}

func makeStreamOutReq[S, Req, Out any](name, handlerID string, fn func(S, context.Context, *Req, *StreamOut[Out]) error) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, hasReq: true, stream: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			reqCodec, err := compileRequest[Req](cfg)
			if err != nil {
				return nil, err
			}
			return bindStreamEndpoint[S](cfg, reqCodec, false, []reflect.Type{reflect.TypeFor[Out]()}, nil,
				func(ctx context.Context, handshake any, conn streamconn.Conn) (any, bool, error) {
					return nil, false, fn(impl, ctx, handshake.(*Req), &StreamOut[Out]{conn: conn})
				},
			)
		},
	}
}

// HandleStreamInOut adapts func(S, context.Context, *StreamInOut[In, Out]) error.
func HandleStreamInOut[S, In, Out any](fn func(S, context.Context, *StreamInOut[In, Out]) error) MethodHandler[S] {
	if fn == nil {
		panic("api: HandleStreamInOut: nil function")
	}
	return makeStreamInOut(funcName(fn), funcHandlerID(fn), fn)
}

func makeStreamInOut[S, In, Out any](name, handlerID string, fn func(S, context.Context, *StreamInOut[In, Out]) error) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, stream: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			return bindStreamEndpoint[S](cfg, nil, true, []reflect.Type{reflect.TypeFor[In](), reflect.TypeFor[Out]()}, nil,
				func(ctx context.Context, _ any, conn streamconn.Conn) (any, bool, error) {
					return nil, false, fn(impl, ctx, &StreamInOut[In, Out]{conn: conn})
				},
			)
		},
	}
}

// HandleStreamInOutReq adapts func(S, context.Context, *Req, *StreamInOut[In, Out]) error.
func HandleStreamInOutReq[S, Req, In, Out any](fn func(S, context.Context, *Req, *StreamInOut[In, Out]) error) MethodHandler[S] {
	if fn == nil {
		panic("api: HandleStreamInOutReq: nil function")
	}
	return makeStreamInOutReq(funcName(fn), funcHandlerID(fn), fn)
}

func makeStreamInOutReq[S, Req, In, Out any](name, handlerID string, fn func(S, context.Context, *Req, *StreamInOut[In, Out]) error) MethodHandler[S] {
	return adapterFunc[S]{
		m: handlerMeta{defaultName: name, handlerID: handlerID, hasReq: true, stream: true},
		make: func(impl S, cfg routeConfig) (*endpoint, error) {
			reqCodec, err := compileRequest[Req](cfg)
			if err != nil {
				return nil, err
			}
			return bindStreamEndpoint[S](cfg, reqCodec, true, []reflect.Type{reflect.TypeFor[In](), reflect.TypeFor[Out]()}, nil,
				func(ctx context.Context, handshake any, conn streamconn.Conn) (any, bool, error) {
					return nil, false, fn(impl, ctx, handshake.(*Req), &StreamInOut[In, Out]{conn: conn})
				},
			)
		},
	}
}

// --- Stateless function adapters (for api.Stateless / api.StatelessGroup) ---

// Func adapts a stateless function func(context.Context, *Req) (*Resp, error).
func Func[Req, Resp any](fn func(context.Context, *Req) (*Resp, error)) MethodHandler[NoService] {
	if fn == nil {
		panic("api: Func: nil function")
	}
	return makeHandler(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context, req *Req) (*Resp, error) {
		return fn(ctx, req)
	})
}

// FuncNoReq adapts a stateless function func(context.Context) (*Resp, error).
func FuncNoReq[Resp any](fn func(context.Context) (*Resp, error)) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncNoReq: nil function")
	}
	return makeNoReq(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context) (*Resp, error) {
		return fn(ctx)
	})
}

// FuncNoResp adapts a stateless function func(context.Context, *Req) error.
func FuncNoResp[Req any](fn func(context.Context, *Req) error) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncNoResp: nil function")
	}
	return makeNoResp(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context, req *Req) error {
		return fn(ctx, req)
	})
}

// FuncVoid adapts a stateless function func(context.Context) error.
func FuncVoid(fn func(context.Context) error) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncVoid: nil function")
	}
	return makeVoid(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context) error {
		return fn(ctx)
	})
}

// FuncRaw adapts a stateless raw HTTP handler func(http.ResponseWriter, *http.Request).
func FuncRaw(fn func(http.ResponseWriter, *http.Request)) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncRaw: nil function")
	}
	return makeRaw(funcName(fn), funcHandlerID(fn), func(_ NoService, w http.ResponseWriter, r *http.Request) {
		fn(w, r)
	})
}

// FuncStreamIn adapts func(context.Context, *StreamIn[In]) error.
func FuncStreamIn[In any](fn func(context.Context, *StreamIn[In]) error) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncStreamIn: nil function")
	}
	return makeStreamIn(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context, s *StreamIn[In]) error {
		return fn(ctx, s)
	})
}

// FuncStreamInReq adapts func(context.Context, *Req, *StreamIn[In]) error.
func FuncStreamInReq[Req, In any](fn func(context.Context, *Req, *StreamIn[In]) error) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncStreamInReq: nil function")
	}
	return makeStreamInReq(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context, req *Req, s *StreamIn[In]) error {
		return fn(ctx, req, s)
	})
}

// FuncStreamInResp adapts func(context.Context, *StreamIn[In]) (*Resp, error).
func FuncStreamInResp[In, Resp any](fn func(context.Context, *StreamIn[In]) (*Resp, error)) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncStreamInResp: nil function")
	}
	return makeStreamInResp(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context, s *StreamIn[In]) (*Resp, error) {
		return fn(ctx, s)
	})
}

// FuncStreamInReqResp adapts func(context.Context, *Req, *StreamIn[In]) (*Resp, error).
func FuncStreamInReqResp[Req, In, Resp any](fn func(context.Context, *Req, *StreamIn[In]) (*Resp, error)) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncStreamInReqResp: nil function")
	}
	return makeStreamInReqResp(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context, req *Req, s *StreamIn[In]) (*Resp, error) {
		return fn(ctx, req, s)
	})
}

// FuncStreamOut adapts func(context.Context, *StreamOut[Out]) error.
func FuncStreamOut[Out any](fn func(context.Context, *StreamOut[Out]) error) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncStreamOut: nil function")
	}
	return makeStreamOut(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context, s *StreamOut[Out]) error {
		return fn(ctx, s)
	})
}

// FuncStreamOutReq adapts func(context.Context, *Req, *StreamOut[Out]) error.
func FuncStreamOutReq[Req, Out any](fn func(context.Context, *Req, *StreamOut[Out]) error) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncStreamOutReq: nil function")
	}
	return makeStreamOutReq(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context, req *Req, s *StreamOut[Out]) error {
		return fn(ctx, req, s)
	})
}

// FuncStreamInOut adapts func(context.Context, *StreamInOut[In, Out]) error.
func FuncStreamInOut[In, Out any](fn func(context.Context, *StreamInOut[In, Out]) error) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncStreamInOut: nil function")
	}
	return makeStreamInOut(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context, s *StreamInOut[In, Out]) error {
		return fn(ctx, s)
	})
}

// FuncStreamInOutReq adapts func(context.Context, *Req, *StreamInOut[In, Out]) error.
func FuncStreamInOutReq[Req, In, Out any](fn func(context.Context, *Req, *StreamInOut[In, Out]) error) MethodHandler[NoService] {
	if fn == nil {
		panic("api: FuncStreamInOutReq: nil function")
	}
	return makeStreamInOutReq(funcName(fn), funcHandlerID(fn), func(_ NoService, ctx context.Context, req *Req, s *StreamInOut[In, Out]) error {
		return fn(ctx, req, s)
	})
}
