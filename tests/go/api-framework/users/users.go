package main

import (
	"context"
	"maps"
	"net/http"
	"slices"
	"sync"
	"time"

	"framework.encore.dev/v2/api"
	"framework.encore.dev/v2/errs"

	"apiframework/users/admin"
)

// Service keeps users in memory.
type Service struct {
	mu    sync.Mutex
	users map[int64]*User
	next  int64
	admin *admin.Admin
}

func newService() *Service {
	svc := &Service{users: map[int64]*User{}, next: 1}
	svc.admin = &admin.Admin{Reset: func() {
		svc.mu.Lock()
		defer svc.mu.Unlock()
		svc.users = map[int64]*User{}
	}}
	return svc
}

func (s *Service) Admin() *admin.Admin { return s.admin }

// API declares the users service's HTTP and streaming endpoints.
var API = api.Service[*Service]{
	Routes: api.Routes[*Service]{
		"GET /users/{id}":  {Expose: []string{"api"}, Handle: api.Handler((*Service).Get)},
		"POST /users":      {Expose: []string{"api"}, BodyLimit: api.KiB, Handle: api.Handler((*Service).Create)},
		"POST /login":      {Expose: []string{"api"}, Sensitive: true, Handle: api.NoReq((*Service).Login)},
		"GET /files/*path": {Expose: []string{"api"}, Handle: api.Handler((*Service).File)},
		"GET /users":       {Expose: []string{"api"}, Handle: api.Handler((*Service).List)},
		"/users.Count":     {Handle: api.NoReq((*Service).Count)},
		"/users.Ping":      {Handle: api.Void((*Service).Ping)},
		"POST /hook":       {Expose: []string{"api"}, Handle: api.Raw((*Service).Hook)},
		"POST /tags":       {Expose: []string{"api"}, Handle: api.Handler((*Service).Tag)},
		"POST /remember":   {Expose: []string{"api"}, Handle: api.NoReq((*Service).Remember)},
		"GET /recall":      {Expose: []string{"api"}, Handle: api.Handler((*Service).Recall)},
		"/chat/{room}":     {Expose: []string{"api"}, Handle: api.HandleStreamInOutReq((*Service).Chat)},
		"/sum":             {Expose: []string{"api"}, Handle: api.HandleStreamInResp((*Service).Sum)},
		"/countdown":       {Expose: []string{"api"}, Handle: api.HandleStreamOutReq((*Service).Countdown)},
	},
	Groups: api.Groups[*Service]{
		"/admin": api.Sub((*Service).Admin, admin.Routes),
	},
}

// User is a user of the app.
type User struct {
	ID    int64  `json:"id"`
	Name  string `json:"name"`
	Email string `json:"email,omitempty"`
}

type GetParams struct {
	ID     int64  `path:"id"`
	Locale string `header:"Accept-Language"`
}

type UserResponse struct {
	User
	// Greeting says hello in the caller's language.
	Greeting string `header:"X-Greeting"`
}

// Get returns a user by ID.
func (s *Service) Get(ctx context.Context, p *GetParams) (*UserResponse, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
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

type CreateParams struct {
	Name  string `json:"name"`
	Email string `json:"email"`
}

type CreateResponse struct {
	User
	// Status is 201 Created.
	Status int `encore:"httpstatus"`
}

// Create adds a user. Its request body holds at most 1 KiB.
func (s *Service) Create(ctx context.Context, p *CreateParams) (*CreateResponse, error) {
	if p.Name == "" {
		return nil, &errs.Error{Code: errs.InvalidArgument, Message: "a user needs a name"}
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	u := &User{ID: s.next, Name: p.Name, Email: p.Email}
	s.users[u.ID] = u
	s.next++
	return &CreateResponse{User: *u, Status: http.StatusCreated}, nil
}

type LoginResponse struct {
	// Session is set with its options.
	Session *http.Cookie `cookie:"session"`
	Name    string       `json:"name"`
}

// Login sets a session cookie.
func (s *Service) Login(ctx context.Context) (*LoginResponse, error) {
	return &LoginResponse{
		Session: &http.Cookie{Value: "s3cr3t", HttpOnly: true, Path: "/", MaxAge: 3600},
		Name:    "grace",
	}, nil
}

type FileParams struct {
	Path string `path:"path"`
}

type FileResponse struct {
	Path string `json:"path"`
}

// File echoes the rest of its path.
func (s *Service) File(ctx context.Context, p *FileParams) (*FileResponse, error) {
	return &FileResponse{Path: p.Path}, nil
}

type ListParams struct {
	Limit int
	Name  string `query:"q"`
}

type ListResponse struct {
	Users []*User `json:"users"`
}

// List lists users, those whose name is q if given.
func (s *Service) List(ctx context.Context, p *ListParams) (*ListResponse, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := &ListResponse{Users: []*User{}}
	for id := int64(1); id < s.next; id++ {
		u, ok := s.users[id]
		if !ok || (p.Name != "" && u.Name != p.Name) {
			continue
		}
		out.Users = append(out.Users, u)
		if p.Limit > 0 && len(out.Users) == p.Limit {
			break
		}
	}
	return out, nil
}

type CountResponse struct {
	Users int `json:"users"`
}

// Count counts the users. It is private, for the app's other services, at
// /users.Count (GET and POST).
func (s *Service) Count(ctx context.Context) (*CountResponse, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return &CountResponse{Users: len(s.users)}, nil
}

// Ping is private: no gateway exposes it.
func (s *Service) Ping(ctx context.Context) error { return nil }

// Hook takes the request itself.
func (s *Service) Hook(w http.ResponseWriter, req *http.Request) {
	w.Header().Set("Content-Type", "text/plain")
	_, _ = w.Write([]byte("hooked " + req.Method))
}

type TagParams struct {
	Meta map[string]any `json:"meta"`
}

type TagResponse struct {
	Admin bool     `json:"admin"`
	Keys  []string `json:"keys"`
}

// Tag says what a body's object holds: its keys, and whether one is admin.
// A member named __proto__ is a member like any other.
func (s *Service) Tag(ctx context.Context, p *TagParams) (*TagResponse, error) {
	_, admin := p.Meta["admin"]
	return &TagResponse{Admin: admin, Keys: slices.Sorted(maps.Keys(p.Meta))}, nil
}

// seen is the date Remember sets in a cookie.
var seen = time.Date(2026, 1, 2, 15, 4, 5, 0, time.UTC)

type RememberResponse struct {
	Token string    `cookie:"token"`
	Seen  time.Time `cookie:"seen"`
}

// Remember sets cookies: one whose value holds +, / and =, and a date.
func (s *Service) Remember(ctx context.Context) (*RememberResponse, error) {
	return &RememberResponse{Token: "abc+/==", Seen: seen}, nil
}

type RecallParams struct {
	Token string    `cookie:"token"`
	Seen  time.Time `cookie:"seen"`
}

type RecallResponse struct {
	Token     string `json:"token"`
	SeenAsSet bool   `json:"seen_as_set"`
}

// Recall reads back the cookies Remember set: its token, and whether its
// date is the one set.
func (s *Service) Recall(ctx context.Context, p *RecallParams) (*RecallResponse, error) {
	return &RecallResponse{Token: p.Token, SeenAsSet: p.Seen.Equal(seen)}, nil
}

type ChatParams struct {
	Room string `path:"room"`
	Name string
	// Token is a header, which a page passes as a WebSocket subprotocol.
	Token string `header:"X-Token"`
}

type ChatPost struct {
	Text string `json:"text"`
}

type ChatMessage struct {
	From string `json:"from"`
	Text string `json:"text"`
}

// Chat answers each message with one.
func (s *Service) Chat(ctx context.Context, p *ChatParams, stream *api.StreamInOut[ChatPost, ChatMessage]) error {
	if p.Token == "" {
		return &errs.Error{Code: errs.Unauthenticated, Message: "a token is needed"}
	}
	for post, err := range stream.All() {
		if err != nil {
			return err
		}
		if err := stream.Send(ChatMessage{From: p.Name + "@" + p.Room, Text: post.Text}); err != nil {
			return err
		}
	}
	return nil
}

type SumResponse struct {
	Total int `json:"total"`
}

// Sum adds up the numbers it is sent, until it is sent a zero.
func (s *Service) Sum(ctx context.Context, stream *api.StreamIn[int]) (*SumResponse, error) {
	resp := &SumResponse{}
	for n, err := range stream.All() {
		if err != nil {
			return nil, err
		}
		if n == 0 {
			break
		}
		resp.Total += n
	}
	return resp, nil
}

type CountdownParams struct {
	From int
}

// Countdown counts down to one.
func (s *Service) Countdown(ctx context.Context, p *CountdownParams, stream *api.StreamOut[int]) error {
	for i := p.From; i > 0; i-- {
		if err := stream.Send(i); err != nil {
			return err
		}
	}
	return nil
}
