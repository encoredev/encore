package api_test

import (
	"context"
	"fmt"
	"log"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"time"

	"framework.encore.dev/v2/api"
	"framework.encore.dev/v2/errs"
	encore "sdk.encore.dev/v2"
)

// Users is the users service.
type Users struct {
	users map[int64]*User
}

// API declares the HTTP endpoints of Users.
var API = api.Service[*Users]{
	Routes: api.Routes[*Users]{
		"GET /users/{id}":           {Expose: []string{"api"}, Handle: api.Handler((*Users).Get)},
		"POST /users":               {Expose: []string{"api"}, Handle: api.Handler((*Users).Create)},
		"POST /webhooks/{provider}": {Expose: []string{"api"}, Handle: api.Raw((*Users).Webhook)},
	},
}

// User is a user of the app.
type User struct {
	ID   int64  `json:"id"`
	Name string `json:"name"`
}

// GetParams are where Get's parameters travel: the path, a header and,
// untagged, the query string of a GET.
type GetParams struct {
	ID     int64  `path:"id"`
	Locale string `header:"Accept-Language"`
	// Fields is the query parameter "fields".
	Fields []string
}

// UserResponse is a user, with a header beside it.
type UserResponse struct {
	User
	// Greeting is the X-Greeting header, not in the body.
	Greeting string `header:"X-Greeting"`
}

// Get returns a user.
func (s *Users) Get(ctx context.Context, p *GetParams) (*UserResponse, error) {
	u, ok := s.users[p.ID]
	if !ok {
		return nil, &errs.Error{Code: errs.NotFound, Message: "no such user"}
	}
	greeting := "hello"
	if p.Locale == "sv" {
		greeting = "hej"
	}
	return &UserResponse{User: *u, Greeting: greeting}, nil
}

// CreateParams are the JSON body of a POST.
type CreateParams struct {
	Name string `json:"name"`
}

// Create adds a user.
func (s *Users) Create(ctx context.Context, p *CreateParams) (*User, error) {
	u := &User{ID: int64(len(s.users) + 1), Name: p.Name}
	s.users[u.ID] = u
	return u, nil
}

// Webhook takes the request itself.
func (s *Users) Webhook(w http.ResponseWriter, r *http.Request) {
	slog.InfoContext(r.Context(), "webhook", "provider", r.PathValue("provider"))
	w.WriteHeader(http.StatusAccepted)
}

// Serve a service's endpoints from its main.
func Example() {
	svc := &Users{users: map[int64]*User{}}
	if err := encore.Run(API.Bind(svc)); err != nil {
		log.Fatal(err)
	}
}

// Log every request, with its route and how long it took.
func ExampleServer_Use() {
	srv := API.Bind(&Users{users: map[int64]*User{}})
	srv.Use(func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			start := time.Now()
			next.ServeHTTP(w, r)
			slog.InfoContext(r.Context(), "request", "route", r.Pattern, "took", time.Since(start))
		})
	})
	if err := encore.Run(srv); err != nil {
		log.Fatal(err)
	}
}

// Mount the endpoints in a mux that serves other handlers too.
func ExampleServer_mount() {
	srv := API.Bind(&Users{users: map[int64]*User{}})

	mux := http.NewServeMux()
	mux.HandleFunc("GET /healthz", func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	})
	mux.Handle("/", srv)
	if err := encore.Run(mux); err != nil {
		log.Fatal(err)
	}
}

// Set a default locale for Get and add a header to every exposed unary endpoint.
func ExampleInterceptor() {
	localize := func(req api.Request[*GetParams], next api.Next[*GetParams, *UserResponse]) api.Response[*UserResponse] {
		if req.Payload.Locale == "" {
			req.Payload.Locale = "sv"
		}
		return next(req)
	}
	srv := api.Service[*Users]{
		Routes: api.Routes[*Users]{
			"GET /users/{id}": {
				Expose: []string{"api"},
				Handle: api.Handler((*Users).Get, localize),
			},
		},
	}.Bind(&Users{users: map[int64]*User{1: {ID: 1, Name: "Anna"}}})

	srv.InterceptFor(api.Exposed(), func(req api.AnyRequest, next api.AnyNext) api.AnyResponse {
		resp := next(req)
		resp.Header().Set("X-Served-By", req.Endpoint().Name)
		return resp
	})

	w := httptest.NewRecorder()
	srv.ServeHTTP(w, httptest.NewRequest("GET", "/users/1", nil))
	fmt.Println(w.Result().Header.Get("X-Served-By"), w.Result().Header.Get("X-Greeting"))
	// Output: Get hej
}
