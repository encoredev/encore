package clients_test

import (
	"context"
	"encoding/json/jsontext"
	"encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync"
	"testing"
	"time"

	"connectrpc.com/connect"
	"go.opentelemetry.io/otel/trace"
	"google.golang.org/protobuf/encoding/protowire"

	"sdk.encore.dev/v2/appruntime/shared/encoreenv"
	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/reqctx"

	"encore.dev/tests/clients/encore_gen/clients/cataloggrpc"
	"encore.dev/tests/clients/encore_gen/clients/catalogopenapi"
	"encore.dev/tests/clients/encore_gen/clients/catalogstorefront"
	shopv1 "encore.dev/tests/clients/encore_gen/protos/shop/v1"
)

// The mock of the catalog service, at the base URL service discovery gives
// it, and what it received.
var (
	service  *httptest.Server
	mu       sync.Mutex
	received []*http.Request
	avatars  [][]byte
	vars     []map[string]any
)

// plan is a field of the Request Context the calls are made with.
var plan = reqctx.NewField[string]("plan", reqctx.FieldConfig{})

// TestMain points service discovery at the mock before the runtime reads
// its config, on the first lookup.
func TestMain(m *testing.M) {
	// HTTP/1.1, and h2c with prior knowledge, which gRPC calls are made
	// with.
	service = httptest.NewUnstartedServer(mock())
	service.Config.Protocols = new(http.Protocols)
	service.Config.Protocols.SetHTTP1(true)
	service.Config.Protocols.SetUnencryptedHTTP2(true)
	service.Start()
	grpcServer = startGRPC()
	config, _ := json.Marshal(map[string]any{
		"environment": map[string]any{
			"app_id": "test-app", "app_slug": "test-app", "env_id": "test-env",
			"env_name": "test", "env_type": "development", "cloud": "local",
		},
		"deployment": map[string]any{
			"deploy_id":       "test-deploy",
			"hosted_services": []any{map[string]any{"name": "orders"}},
			"service_discovery": map[string]any{"services": map[string]any{
				"catalog":     map[string]any{"base_url": service.URL + "/catalog"},
				"conformance": map[string]any{"base_url": grpcServer},
				"edge":        map[string]any{"base_url": grpcServer},
			}},
		},
	})
	// What reads the environment at init, as the SDK does, reads it too.
	os.Setenv("ENCORE_RUNTIME_CONFIG", string(config))
	encoreenv.Set("ENCORE_RUNTIME_CONFIG", string(config))
	code := m.Run()
	service.Close()
	os.Exit(code)
}

// callContext is a context with a trace and a Request Context, which the
// calls carry to the service.
func callContext() context.Context {
	sc := trace.NewSpanContext(trace.SpanContextConfig{
		TraceID:    trace.TraceID{1, 2, 3},
		SpanID:     trace.SpanID{4, 5, 6},
		TraceFlags: trace.FlagsSampled,
	})
	ctx := trace.ContextWithSpanContext(context.Background(), sc)
	return plan.With(ctx, "pro")
}

// carriedContext reports whether r carried callContext's trace and Request
// Context.
func carriedContext(r *http.Request) bool {
	return strings.HasPrefix(r.Header.Get("Traceparent"), "00-01020300") &&
		r.Header.Get("X-Encore-Meta-Ctx-Plan") != ""
}

// last is the last request the mock received for path.
func last(t *testing.T, path string) *http.Request {
	t.Helper()
	mu.Lock()
	defer mu.Unlock()
	for i := len(received) - 1; i >= 0; i-- {
		if received[i].URL.Path == path {
			return received[i]
		}
	}
	t.Fatalf("the service received no call for %s", path)
	return nil
}

func TestOpenAPI(t *testing.T) {
	ctx := callContext()

	user, err := catalogopenapi.GetUser(ctx, &catalogopenapi.GetUserInput{ID: 7})
	if err != nil {
		t.Fatal(err)
	}
	if user.ID != 7 || user.Name != "Ada" {
		t.Errorf("GetUser = %+v", user)
	}
	if !carriedContext(last(t, "/catalog/users/7")) {
		t.Error("GetUser carried no context")
	}

	limit, status := int64(10), catalogopenapi.StatusSuspended
	requestID := "r1"
	users, err := catalogopenapi.ListUsers(ctx, &catalogopenapi.ListUsersInput{
		Limit:      &limit,
		Status:     &status,
		Tags:       []string{"a b", "c"},
		XRequestID: &requestID,
	}, clients.WithHeader("x-tenant", "t1"))
	if err != nil {
		t.Fatal(err)
	}
	if users.Total != 1 {
		t.Errorf("ListUsers = %+v", users)
	}
	list := last(t, "/catalog/users")
	if got := list.URL.RawQuery; got != "limit=10&status=suspended&tags=a+b&tags=c" {
		t.Errorf("ListUsers sent query %q", got)
	}
	if list.Header.Get("X-Request-ID") != "r1" || list.Header.Get("X-Tenant") != "t1" {
		t.Errorf("ListUsers sent headers %v", list.Header)
	}
	// Nothing required: nil sets nothing.
	if _, err := catalogopenapi.ListUsers(ctx, nil); err != nil {
		t.Fatal(err)
	}

	created, err := catalogopenapi.CreateUser(ctx, &catalogopenapi.CreateUserInput{
		Body: catalogopenapi.CreateUserRequest{Name: "Grace"},
	})
	if err != nil {
		t.Fatal(err)
	}
	if created.ID != 2 || created.Name != "Grace" {
		t.Errorf("CreateUser = %+v", created)
	}

	if err := catalogopenapi.UploadAvatar(ctx, &catalogopenapi.UploadAvatarInput{ID: 2, Body: []byte("png")}); err != nil {
		t.Fatal(err)
	}
	if got := last(t, "/catalog/users/2/avatar").Header.Get("Content-Type"); got != "image/png" {
		t.Errorf("UploadAvatar sent content type %q", got)
	}
	avatar, err := catalogopenapi.GetAvatar(ctx, &catalogopenapi.GetAvatarInput{ID: 2})
	if err != nil {
		t.Fatal(err)
	}
	if string(avatar) != "\x89PNG" {
		t.Errorf("GetAvatar = %q", avatar)
	}

	// A required parameter left out fails before the call is sent.
	_, err = catalogopenapi.GetUser(ctx, nil)
	if clients.Code(err) != clients.InvalidArgument || !strings.Contains(err.Error(), "ID is required") {
		t.Errorf("GetUser(nil) = %v", err)
	}

	// Encore's error body, and an answer without one.
	_, err = catalogopenapi.GetUser(ctx, &catalogopenapi.GetUserInput{ID: 404})
	var callErr *clients.CallError
	if !errors.As(err, &callErr) {
		t.Fatalf("GetUser(404) = %v", err)
	}
	if callErr.Code != clients.NotFound || callErr.Status != 404 || callErr.Message != "no user 404" {
		t.Errorf("GetUser(404) = %+v", callErr)
	}
	if errors.Unwrap(callErr) != nil {
		t.Errorf("an error answer wraps %v", errors.Unwrap(callErr))
	}
	_, err = catalogopenapi.GetUser(ctx, &catalogopenapi.GetUserInput{ID: 502})
	if !errors.As(err, &callErr) || callErr.Code != clients.Unavailable || callErr.Status != 502 || callErr.Message != "upstream down" {
		t.Errorf("GetUser(502) = %v", err)
	}

	// No answer at all keeps the error it failed with.
	closed, _ := net.Listen("tcp", "127.0.0.1:0")
	nowhere := "http://" + closed.Addr().String()
	closed.Close()
	_, err = (&catalogopenapi.Client{BaseURL: nowhere}).GetUser(ctx, &catalogopenapi.GetUserInput{ID: 1})
	var opErr *net.OpError
	if clients.Code(err) != clients.Unavailable || !errors.As(err, &opErr) {
		t.Errorf("a call to nowhere = %v", err)
	}

	// ctx's deadline, a client's timeout, and a call's, while the answer,
	// its body, or an error's body is awaited.
	for _, id := range []int64{999, 998, 503} {
		short, cancel := context.WithTimeout(ctx, 200*time.Millisecond)
		_, err := catalogopenapi.GetUser(short, &catalogopenapi.GetUserInput{ID: id})
		cancel()
		if clients.Code(err) != clients.DeadlineExceeded || !errors.Is(err, context.DeadlineExceeded) {
			t.Errorf("GetUser(%d) past its deadline = %v", id, err)
		}
		slow := &catalogopenapi.Client{Timeout: 200 * time.Millisecond}
		_, err = slow.GetUser(ctx, &catalogopenapi.GetUserInput{ID: id})
		if clients.Code(err) != clients.DeadlineExceeded {
			t.Errorf("GetUser(%d) past its client's timeout = %v", id, err)
		}
		_, err = catalogopenapi.GetUser(ctx, &catalogopenapi.GetUserInput{ID: id}, clients.WithTimeout(200*time.Millisecond))
		if clients.Code(err) != clients.DeadlineExceeded {
			t.Errorf("GetUser(%d) past its own timeout = %v", id, err)
		}
	}

	// A client's headers, under a call's.
	client := &catalogopenapi.Client{Header: http.Header{"X-Tenant": {"client"}, "X-Client": {"yes"}}}
	if _, err := client.GetUser(ctx, &catalogopenapi.GetUserInput{ID: 8}, clients.WithHeader("x-tenant", "call")); err != nil {
		t.Fatal(err)
	}
	got := last(t, "/catalog/users/8")
	if got.Header.Get("X-Tenant") != "call" || got.Header.Get("X-Client") != "yes" {
		t.Errorf("headers %v", got.Header)
	}

	// A base URL of the caller's gets no context.
	other := httptest.NewServer(mock())
	defer other.Close()
	mock := &catalogopenapi.Client{BaseURL: other.URL + "/catalog/"}
	if _, err := mock.GetUser(ctx, &catalogopenapi.GetUserInput{ID: 9}); err != nil {
		t.Fatal(err)
	}
	if carriedContext(last(t, "/catalog/users/9")) {
		t.Error("a call to a base URL of the caller's carried the context")
	}
}

func TestGraphQL(t *testing.T) {
	ctx := callContext()

	me, err := catalogstorefront.Me(ctx, nil)
	if err != nil {
		t.Fatal(err)
	}
	if me.Me.ID != "u1" || me.Me.Role != catalogstorefront.RoleAdmin {
		t.Errorf("Me = %+v", me)
	}
	first := 5
	users, err := catalogstorefront.Users(ctx, &catalogstorefront.UsersInput{First: &first})
	if err != nil {
		t.Fatal(err)
	}
	if len(users.Users) != 1 {
		t.Errorf("Users = %+v", users)
	}
	// A nullable field in the result struct.
	user, err := catalogstorefront.User(ctx, &catalogstorefront.UserInput{ID: "u2"})
	if err != nil || user.User != nil {
		t.Errorf("User = %v, %v", user, err)
	}
	// Unset arguments are left out of the variables.
	mu.Lock()
	sent := fmt.Sprint(vars[1], vars[2])
	mu.Unlock()
	if sent != "map[first:5] map[id:u2]" {
		t.Errorf("variables %s", sent)
	}
	if !carriedContext(last(t, "/catalog/graphql")) {
		t.Error("a GraphQL call carried no context")
	}

	// Raw Execute escape hatch (default client + custom Client).
	type rawMe struct {
		Me struct {
			ID   string `json:"id"`
			Name string `json:"name"`
		} `json:"me"`
	}
	var info clients.ResponseInfo
	raw, err := catalogstorefront.Execute[rawMe](ctx, "query Me { me { id name } }", nil, clients.WithResponseInfo(&info))
	if err != nil {
		t.Fatal(err)
	}
	if raw.Me.ID != "u1" || raw.Me.Name != "Ada" || info.Status != 200 {
		t.Errorf("Execute = %+v, status=%d", raw, info.Status)
	}
	var raw2 rawMe
	var custom catalogstorefront.Client
	if err := custom.Execute(ctx, "query Me { me { id name } }", nil, &raw2); err != nil {
		t.Fatal(err)
	}
	if raw2.Me.ID != "u1" {
		t.Errorf("Client.Execute = %+v", raw2)
	}

	_, err = catalogstorefront.SetRole(ctx, &catalogstorefront.SetRoleInput{UserID: "u9", Role: catalogstorefront.RoleMember})
	var callErr *clients.CallError
	if !errors.As(err, &callErr) {
		t.Fatalf("SetRole = %v", err)
	}
	if callErr.Code != clients.NotFound || callErr.Status != 404 || callErr.Message != "no user u9" || len(callErr.GraphQLErrors) != 1 {
		t.Errorf("SetRole = %+v", callErr)
	}
}

func TestGRPC(t *testing.T) {
	ctx := callContext()

	product, err := cataloggrpc.ProductService.GetProduct(ctx, &shopv1.GetProductRequest{Id: "p1"},
		clients.WithHeader("x-tenant", "t1"))
	if err != nil {
		t.Fatal(err)
	}
	if product.Id != "p1" || product.DisplayName != "t1" {
		t.Errorf("GetProduct = %+v", product)
	}
	sent := last(t, "/catalog/shop.v1.ProductService/GetProduct")
	if !carriedContext(sent) {
		t.Error("a gRPC call carried no context")
	}
	// The gRPC protocol, over h2c.
	if sent.ProtoMajor != 2 || sent.Header.Get("Content-Type") != "application/grpc" {
		t.Errorf("a gRPC call went as %s, %s", sent.Proto, sent.Header.Get("Content-Type"))
	}

	_, err = cataloggrpc.ProductService.GetProduct(ctx, &shopv1.GetProductRequest{Id: "missing"})
	var callErr *clients.CallError
	var connectErr *connect.Error
	if !errors.As(err, &callErr) || !errors.As(err, &connectErr) {
		t.Fatalf("GetProduct(missing) = %v", err)
	}
	if callErr.Code != clients.NotFound || callErr.Status != 404 || callErr.Message != "no product missing" {
		t.Errorf("GetProduct(missing) = %+v", callErr)
	}

	// One connect-go made when no answer came, which has no status.
	closed, _ := net.Listen("tcp", "127.0.0.1:0")
	nowhere := "http://" + closed.Addr().String()
	closed.Close()
	_, err = (&cataloggrpc.Client{BaseURL: nowhere}).ProductService().GetProduct(ctx, &shopv1.GetProductRequest{Id: "p1"})
	if !errors.As(err, &callErr) || callErr.Code != clients.Unavailable || callErr.Status != 0 {
		t.Errorf("GetProduct from nowhere = %v", err)
	}

	slow := &cataloggrpc.Client{Timeout: 200 * time.Millisecond}
	_, err = slow.ProductService().GetProduct(ctx, &shopv1.GetProductRequest{Id: "slow"})
	if clients.Code(err) != clients.DeadlineExceeded {
		t.Errorf("GetProduct(slow) = %v", err)
	}
	_, err = cataloggrpc.ProductService.GetProduct(ctx, &shopv1.GetProductRequest{Id: "slow"},
		clients.WithTimeout(200*time.Millisecond))
	if clients.Code(err) != clients.DeadlineExceeded {
		t.Errorf("GetProduct(slow) past its own timeout = %v", err)
	}

	// A call whose ctx has ended fails before it is sent, with ctx's error.
	ended, cancel := context.WithCancel(ctx)
	cancel()
	_, err = cataloggrpc.ProductService.GetProduct(ended, &shopv1.GetProductRequest{Id: "p1"})
	if clients.Code(err) != clients.Canceled || errors.Unwrap(err) != context.Canceled {
		t.Errorf("GetProduct in an ended ctx = %v", err)
	}

	// A stream of answers, ending with the call's error.
	watch, err := cataloggrpc.ProductService.WatchProducts(ctx, &shopv1.WatchProductsRequest{Ids: []string{"a", "b"}})
	if err != nil {
		t.Fatal(err)
	}
	var ids []string
	for watch.Receive() {
		ids = append(ids, watch.Msg().Id)
	}
	if fmt.Sprint(ids) != "[a b]" {
		t.Errorf("WatchProducts received %v", ids)
	}
	if err := watch.Err(); clients.Code(err) != clients.Aborted || !strings.Contains(err.Error(), "watch ended") {
		t.Errorf("WatchProducts ended with %v", err)
	}
	// With a timeout, the error is still the one the stream ended with.
	watch, err = cataloggrpc.ProductService.WatchProducts(ctx, &shopv1.WatchProductsRequest{Ids: []string{"a"}},
		clients.WithTimeout(10*time.Second))
	if err != nil {
		t.Fatal(err)
	}
	for watch.Receive() {
	}
	if err := watch.Err(); clients.Code(err) != clients.Aborted {
		t.Errorf("WatchProducts with a timeout ended with %v", err)
	}

	upload, err := cataloggrpc.ProductService.UploadProducts(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for i := range 3 {
		if err := upload.Send(&shopv1.Product{Id: fmt.Sprint(i)}); err != nil {
			t.Fatal(err)
		}
	}
	uploaded, err := upload.CloseAndReceive()
	if err != nil {
		t.Fatal(err)
	}
	if uploaded.Count != 3 {
		t.Errorf("UploadProducts = %+v", uploaded)
	}
	if !carriedContext(last(t, "/catalog/shop.v1.ProductService/UploadProducts")) {
		t.Error("a client stream carried no context")
	}

	// A bidirectional stream over a transport of the caller's, which
	// speaks HTTP/2 over TLS, as a mock's.
	h2 := httptest.NewUnstartedServer(mock())
	h2.EnableHTTP2 = true
	h2.StartTLS()
	defer h2.Close()
	chat := &cataloggrpc.Client{BaseURL: h2.URL + "/catalog", Transport: h2.Client().Transport}
	stream, err := chat.ProductService().Chat(ctx)
	if err != nil {
		t.Fatal(err)
	}
	var replies []string
	for _, text := range []string{"hi", "there"} {
		if err := stream.Send(&shopv1.ChatMessage{Text: text}); err != nil {
			t.Fatal(err)
		}
		reply, err := stream.Receive()
		if err != nil {
			t.Fatal(err)
		}
		replies = append(replies, reply.Text)
	}
	if err := stream.CloseRequest(); err != nil {
		t.Fatal(err)
	}
	if _, err := stream.Receive(); !errors.Is(err, io.EOF) {
		t.Errorf("Chat ended with %v", err)
	}
	if fmt.Sprint(replies) != "[hi! there!]" {
		t.Errorf("Chat replied %v", replies)
	}
}

// mock is the catalog service: its OpenAPI, GraphQL and gRPC APIs, under
// /catalog.
func mock() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /catalog/users/{id}", func(w http.ResponseWriter, r *http.Request) {
		switch id := r.PathValue("id"); id {
		case "404":
			writeJSON(w, 404, map[string]any{"code": "not_found", "message": "no user 404", "details": nil})
		case "502":
			w.WriteHeader(502)
			io.WriteString(w, "upstream down")
		case "503":
			stall(w, r, 503)
		case "998":
			stall(w, r, 200)
		case "999":
			<-r.Context().Done()
		default:
			writeJSON(w, 200, map[string]any{"id": jsontext.Value(id), "name": "Ada", "createdAt": "2024-01-01T00:00:00Z", "status": "active"})
		}
	})
	mux.HandleFunc("GET /catalog/users", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, 200, map[string]any{"total": 1, "users": []any{}})
	})
	mux.HandleFunc("POST /catalog/users", func(w http.ResponseWriter, r *http.Request) {
		var body map[string]any
		json.UnmarshalRead(r.Body, &body)
		writeJSON(w, 201, map[string]any{"id": 2, "name": body["name"], "createdAt": "2024-01-01T00:00:00Z", "status": "active"})
	})
	mux.HandleFunc("PUT /catalog/users/{id}/avatar", func(w http.ResponseWriter, r *http.Request) {
		data, _ := io.ReadAll(r.Body)
		mu.Lock()
		avatars = append(avatars, data)
		mu.Unlock()
		w.WriteHeader(204)
	})
	mux.HandleFunc("GET /catalog/users/{id}/avatar", func(w http.ResponseWriter, r *http.Request) {
		io.WriteString(w, "\x89PNG")
	})
	mux.HandleFunc("POST /catalog/graphql", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Query     string         `json:"query"`
			Variables map[string]any `json:"variables"`
		}
		json.UnmarshalRead(r.Body, &req)
		mu.Lock()
		vars = append(vars, req.Variables)
		mu.Unlock()
		user := map[string]any{"id": "u1", "name": "Ada", "role": "ADMIN", "posts": []any{}}
		switch {
		case strings.HasPrefix(req.Query, "query Me"):
			writeJSON(w, 200, map[string]any{"data": map[string]any{"me": user}})
		case strings.HasPrefix(req.Query, "query Users"):
			writeJSON(w, 200, map[string]any{"data": map[string]any{"users": []any{user}}})
		case strings.HasPrefix(req.Query, "query User"):
			writeJSON(w, 200, map[string]any{"data": map[string]any{"user": nil}})
		case strings.HasPrefix(req.Query, "mutation SetRole"):
			writeJSON(w, 200, map[string]any{"data": nil, "errors": []any{map[string]any{
				"message": "no user u9", "path": []any{"setRole"}, "extensions": map[string]any{"code": "NOT_FOUND"},
			}}})
		default:
			writeJSON(w, 400, map[string]any{"errors": []any{map[string]any{"message": "unknown operation"}}})
		}
	})

	opts := connect.WithCodec(rawCodec{})
	const products = "/shop.v1.ProductService/"
	mux.Handle("/catalog"+products+"GetProduct", connect.NewUnaryHandler("/catalog"+products+"GetProduct",
		func(ctx context.Context, req *connect.Request[raw]) (*connect.Response[raw], error) {
			id := stringField(req.Msg.data, 1)
			switch id {
			case "missing":
				return nil, connect.NewError(connect.CodeNotFound, errors.New("no product missing"))
			case "slow":
				<-ctx.Done()
				return nil, ctx.Err()
			}
			// The display name is the tenant the call was made for.
			return connect.NewResponse(product(id, req.Header().Get("X-Tenant"))), nil
		}, opts))
	mux.Handle("/catalog"+products+"WatchProducts", connect.NewServerStreamHandler("/catalog"+products+"WatchProducts",
		func(ctx context.Context, req *connect.Request[raw], stream *connect.ServerStream[raw]) error {
			for _, id := range stringFields(req.Msg.data, 1) {
				if err := stream.Send(product(id, "")); err != nil {
					return err
				}
			}
			return connect.NewError(connect.CodeAborted, errors.New("watch ended"))
		}, opts))
	mux.Handle("/catalog"+products+"UploadProducts", connect.NewClientStreamHandler("/catalog"+products+"UploadProducts",
		func(ctx context.Context, stream *connect.ClientStream[raw]) (*connect.Response[raw], error) {
			count := 0
			for stream.Receive() {
				count++
			}
			if err := stream.Err(); err != nil {
				return nil, err
			}
			return connect.NewResponse(&raw{protowire.AppendVarint(protowire.AppendTag(nil, 1, protowire.VarintType), uint64(count))}), nil
		}, opts))
	mux.Handle("/catalog"+products+"Chat", connect.NewBidiStreamHandler("/catalog"+products+"Chat",
		func(ctx context.Context, stream *connect.BidiStream[raw, raw]) error {
			for {
				msg, err := stream.Receive()
				if errors.Is(err, io.EOF) {
					return nil
				} else if err != nil {
					return err
				}
				if err := stream.Send(&raw{text(1, stringField(msg.data, 1)+"!")}); err != nil {
					return err
				}
			}
		}, opts))

	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		received = append(received, r)
		mu.Unlock()
		mux.ServeHTTP(w, r)
	})
}

// stall answers with status, and a body that never ends.
func stall(w http.ResponseWriter, r *http.Request, status int) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	io.WriteString(w, `{"code":`)
	w.(http.Flusher).Flush()
	<-r.Context().Done()
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	json.MarshalWrite(w, v)
}

// raw is a protobuf message as its wire bytes: the mock reads and writes
// the few fields it needs with protowire.
type raw struct{ data []byte }

// rawCodec passes raw's bytes through, as the protobuf codec they are.
type rawCodec struct{}

func (rawCodec) Name() string { return "proto" }

func (rawCodec) Marshal(v any) ([]byte, error) { return v.(*raw).data, nil }

func (rawCodec) Unmarshal(data []byte, v any) error {
	v.(*raw).data = append([]byte(nil), data...)
	return nil
}

// product is a shop.v1.Product with id and display name.
func product(id, name string) *raw {
	return &raw{append(text(1, id), text(2, name)...)}
}

// text is string field num, on the wire.
func text(num protowire.Number, s string) []byte {
	return protowire.AppendString(protowire.AppendTag(nil, num, protowire.BytesType), s)
}

// stringField is the last value of string field num of a message.
func stringField(data []byte, num protowire.Number) string {
	values := stringFields(data, num)
	if len(values) == 0 {
		return ""
	}
	return values[len(values)-1]
}

// stringFields are the values of string field num of a message.
func stringFields(data []byte, num protowire.Number) []string {
	var out []string
	for len(data) > 0 {
		n, typ, size := protowire.ConsumeTag(data)
		if size < 0 {
			return out
		}
		data = data[size:]
		if n == num && typ == protowire.BytesType {
			v, size := protowire.ConsumeString(data)
			if size < 0 {
				return out
			}
			out = append(out, v)
			data = data[size:]
			continue
		}
		size = protowire.ConsumeFieldValue(n, typ, data)
		if size < 0 {
			return out
		}
		data = data[size:]
	}
	return out
}
