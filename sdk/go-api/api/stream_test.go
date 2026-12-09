package api

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/coder/websocket"

	"framework.encore.dev/v2/errs"
)

type Streams struct {
	ended chan error
	began chan struct{}
}

func newStreams() *Streams {
	return &Streams{ended: make(chan error, 8), began: make(chan struct{}, 8)}
}

type Join struct {
	Room  string `path:"room"`
	Name  string
	Token string `header:"X-Token"`
	Limit int
}

func (j *Join) Validate() error {
	if j.Limit < 0 {
		return errors.New("the limit is negative")
	}
	return nil
}

type Post struct {
	Text string `json:"text"`
}

type Said struct {
	By   string `json:"by"`
	Text string `json:"text"`
}

func (s *Streams) Chat(ctx context.Context, p *Join, stream *StreamInOut[Post, Said]) (err error) {
	defer func() { s.ended <- err }()
	s.began <- struct{}{}
	for post, err := range stream.All() {
		if err != nil {
			return err
		}
		if post.Text == "bye" {
			return nil
		}
		if err := stream.Send(Said{By: p.Name + "@" + p.Room + p.Token, Text: post.Text}); err != nil {
			return err
		}
	}
	return nil
}

type Sum struct {
	Total int `json:"total"`
}

func (s *Streams) Add(ctx context.Context, stream *StreamIn[int]) (*Sum, error) {
	sum := &Sum{}
	for {
		n, err := stream.Recv()
		if err == io.EOF || n == 0 && err == nil {
			return sum, nil
		} else if err != nil {
			return nil, err
		}
		sum.Total += n
	}
}

func (s *Streams) Drop(ctx context.Context, stream *StreamIn[Post]) error {
	_, err := stream.Recv()
	return err
}

func (s *Streams) Count(ctx context.Context, p *struct{ To int }, stream *StreamOut[int]) error {
	for i := range p.To {
		if err := stream.Send(i + 1); err != nil {
			return err
		}
	}
	if err := stream.Close(); err != nil {
		return err
	}
	s.ended <- stream.Send(0)
	return nil
}

// Wait sends nothing, until the client is gone.
func (s *Streams) Wait(ctx context.Context, stream *StreamOut[int]) error {
	s.began <- struct{}{}
	<-ctx.Done()
	s.ended <- ctx.Err()
	return nil
}

func (s *Streams) Fail(ctx context.Context, p *struct{ With string }, stream *StreamOut[int]) error {
	switch p.With {
	case "code":
		return errs.WrapCode(errors.New("row 7 is bad"), errs.NotFound, "no such log")
	case "long":
		return &errs.Error{Code: errs.Unavailable, Message: strings.Repeat("é", 200)}
	case "wrapped":
		return fmt.Errorf("the password is hunter2: %w", errs.B().Code(errs.NotFound).Msg("no such log").Err())
	case "panic":
		panic("boom")
	}
	return errors.New("the password is hunter2")
}

var streamsAPI = Service[*Streams]{
	Routes: Routes[*Streams]{
		"/chat/{room}": {Handle: HandleStreamInOutReq((*Streams).Chat)},
		"/add":         {Handle: HandleStreamInResp((*Streams).Add)},
		"/drop":        {Handle: HandleStreamIn((*Streams).Drop)},
		"/count":       {Handle: HandleStreamOutReq((*Streams).Count)},
		"/wait":        {Handle: HandleStreamOut((*Streams).Wait)},
		"/fail":        {Handle: HandleStreamOutReq((*Streams).Fail)},
	},
}

// serveStreams serves s, returning its URL and the drain it registered.
func serveStreams(t *testing.T, s *Streams, mw ...func(http.Handler) http.Handler) (string, func(context.Context) error) {
	t.Helper()
	prev := onShutdown
	var drain func(context.Context) error
	onShutdown = func(fn func(context.Context) error) { drain = fn }
	t.Cleanup(func() { onShutdown = prev })
	srv := streamsAPI.Bind(s)
	srv.Use(mw...)
	srv.EncorePrepare()
	if drain == nil {
		t.Fatal("no drain was registered")
	}
	ts := httptest.NewServer(srv)
	t.Cleanup(ts.Close)
	return ts.URL, drain
}

func dial(t *testing.T, url string, opts *websocket.DialOptions) *websocket.Conn {
	t.Helper()
	ws, _, err := websocket.Dial(t.Context(), url, opts)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = ws.CloseNow() })
	return ws
}

func write(t *testing.T, ws *websocket.Conn, typ websocket.MessageType, msg string) {
	t.Helper()
	if err := ws.Write(t.Context(), typ, []byte(msg)); err != nil {
		t.Fatal(err)
	}
}

// read is the next message, or the close status and reason.
func read(t *testing.T, ws *websocket.Conn) string {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	_, b, err := ws.Read(ctx)
	if ce := (websocket.CloseError{}); errors.As(err, &ce) {
		return fmt.Sprintf("closed %d %s", ce.Code, ce.Reason)
	} else if err != nil {
		t.Fatal(err)
	}
	return string(b)
}

func expect(t *testing.T, ws *websocket.Conn, want ...string) {
	t.Helper()
	for _, w := range want {
		if got := read(t, ws); got != w {
			t.Fatalf("read %q, want %q", got, w)
		}
	}
}

// within receives from c.
func within[T any](t *testing.T, c chan T) T {
	t.Helper()
	select {
	case v := <-c:
		return v
	case <-time.After(10 * time.Second):
		t.Fatal("timed out")
		panic("unreachable")
	}
}

func TestAStreamBothWays(t *testing.T) {
	s := newStreams()
	url, _ := serveStreams(t, s)
	ws := dial(t, url+"/chat/go?name=ada", &websocket.DialOptions{
		Subprotocols: []string{"other", "encore-ws"},
		HTTPHeader:   http.Header{"X-Token": {"!"}, "Origin": {"https://elsewhere.example"}},
	})
	if got := ws.Subprotocol(); got != "encore-ws" {
		t.Errorf("subprotocol %q", got)
	}
	write(t, ws, websocket.MessageText, `{"text":"hi"}`)
	expect(t, ws, `{"by":"ada@go!","text":"hi"}`)
	// A message may be binary, and one that is not of the type is skipped.
	write(t, ws, websocket.MessageText, `{"text":`)
	write(t, ws, websocket.MessageText, `{"text":1}`)
	write(t, ws, websocket.MessageBinary, `{"text":"again"}`)
	expect(t, ws, `{"by":"ada@go!","text":"again"}`)
	// The endpoint returning closes it.
	write(t, ws, websocket.MessageText, `{"text":"bye"}`)
	expect(t, ws, "closed 1000 ")
	if err := within(t, s.ended); err != nil {
		t.Errorf("ended with %v", err)
	}
}

func TestAClientLeavingEndsTheStream(t *testing.T) {
	s := newStreams()
	url, _ := serveStreams(t, s)
	for _, code := range []websocket.StatusCode{websocket.StatusNormalClosure, websocket.StatusGoingAway} {
		ws := dial(t, url+"/chat/go", nil)
		if err := ws.Close(code, ""); err != nil {
			t.Fatal(err)
		}
		if err := within(t, s.ended); err != nil {
			t.Errorf("%v: ended with %v", code, err)
		}
	}
	// The connection lost is an error.
	ws := dial(t, url+"/chat/go", nil)
	_ = ws.CloseNow()
	if err := within(t, s.ended); !errors.Is(err, ErrStreamClosed) {
		t.Errorf("ended with %v", err)
	}
	// So it is to one who only sends, whose context is done.
	<-s.began
	ws = dial(t, url+"/wait", nil)
	_ = ws.CloseNow()
	if err := within(t, s.ended); err != context.Canceled {
		t.Errorf("ended with %v", err)
	}
}

func TestAStreamInAnswersWithItsLastMessage(t *testing.T) {
	url, _ := serveStreams(t, newStreams())
	ws := dial(t, url+"/add", nil)
	for _, n := range []string{"1", "2", "39", "0"} {
		write(t, ws, websocket.MessageText, n)
	}
	expect(t, ws, `{"total":42}`, "closed 1000 ")

	// Without a response there is none.
	ws = dial(t, url+"/drop", nil)
	write(t, ws, websocket.MessageText, `{"text":"a"}`)
	expect(t, ws, "closed 1000 ")
}

func TestAStreamOut(t *testing.T) {
	s := newStreams()
	url, _ := serveStreams(t, s)
	ws := dial(t, url+"/count?to=3", nil)
	expect(t, ws, "1", "2", "3", "closed 1000 ")
	// Once closed, nothing can be sent.
	if err := within(t, s.ended); !errors.Is(err, ErrStreamClosed) {
		t.Errorf("sent once closed: %v", err)
	}
	// It takes no messages.
	ws = dial(t, url+"/wait", nil)
	write(t, ws, websocket.MessageText, "1")
	expect(t, ws, "closed 1008 the stream takes no messages")
}

func TestAStreamThatFailsIsClosedWithItsError(t *testing.T) {
	url, _ := serveStreams(t, newStreams())
	for with, want := range map[string]string{
		// What an error wraps stays out of it.
		"code":    "closed 1008 not_found: no such log",
		"wrapped": "closed 1008 not_found: no such log",
		"other":   "closed 1011 internal: an internal error occurred",
		"panic":   "closed 1011 internal: an internal error occurred",
		// Cut to what a reason may hold, between characters.
		"long": "closed 1011 unavailable: " + strings.Repeat("é", 55),
	} {
		expect(t, dial(t, url+"/fail?with="+with, nil), want)
	}
}

func TestAHandshakeIsRefusedBeforeTheWebSocket(t *testing.T) {
	var ran atomic.Bool
	url, _ := serveStreams(t, newStreams(), func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			ran.Store(true)
			if r.URL.Query().Has("denied") {
				errs.HTTPError(w, &errs.Error{Code: errs.PermissionDenied, Message: "no"})
				return
			}
			next.ServeHTTP(w, r)
		})
	})
	for path, status := range map[string]int{"/chat/go?limit=x": 400, "/chat/go?limit=-1": 400, "/chat/go?denied": 403, "/chat": 404} {
		_, resp, err := websocket.Dial(t.Context(), url+path, nil)
		if err == nil || resp == nil || resp.StatusCode != status {
			t.Errorf("%s: %v, %v, want %d", path, resp, err, status)
		}
	}
	if !ran.Load() {
		t.Error("the middleware did not run")
	}
	// A request that is no WebSocket's.
	resp, err := http.Get(url + "/chat/go")
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	b, _ := io.ReadAll(resp.Body)
	if resp.StatusCode != 400 || !strings.Contains(string(b), "connect to it with a WebSocket") {
		t.Errorf("%d %s", resp.StatusCode, b)
	}
}

func TestAMessageTooLargeClosesTheStream(t *testing.T) {
	url, _ := serveStreams(t, newStreams())
	ws := dial(t, url+"/chat/go", nil)
	ws.SetReadLimit(-1)
	// More than coder/websocket takes by default.
	text := strings.Repeat("x", 1<<20)
	write(t, ws, websocket.MessageText, `{"text":"`+text+`"}`)
	expect(t, ws, `{"by":"@go","text":"`+text+`"}`)
	write(t, ws, websocket.MessageText, `{"text":"`+strings.Repeat("x", maxMessage)+`"}`)
	if got := read(t, ws); !strings.HasPrefix(got, "closed 1009") {
		t.Errorf("read %q", got)
	}
}

func TestShutdownClosesStreams(t *testing.T) {
	s := newStreams()
	url, drain := serveStreams(t, s)
	chat, wait := dial(t, url+"/chat/go", nil), dial(t, url+"/wait", nil)
	<-s.began
	<-s.began
	done := make(chan error, 1)
	go func() { done <- drain(t.Context()) }()
	expect(t, chat, "closed 1001 the service is shutting down")
	expect(t, wait, "closed 1001 the service is shutting down")
	if err := within(t, done); err != nil {
		t.Error(err)
	}
	for range 2 {
		if err := within(t, s.ended); err != nil && err != context.Canceled {
			t.Errorf("ended with %v", err)
		}
	}
	_, resp, err := websocket.Dial(t.Context(), url+"/chat/go", nil)
	if err == nil || resp == nil || resp.StatusCode != 503 {
		t.Errorf("connected while shutting down: %v, %v", resp, err)
	}
}

func TestAStreamsSpanIsItsRequests(t *testing.T) {
	rec := installTracing(t)
	url, _ := serveStreams(t, newStreams())
	for path, want := range map[string]struct {
		msgs   []string
		status string
	}{
		"/count": {[]string{"1", "closed 1000 "}, "Unset"},
		"/fail":  {[]string{"closed 1011 internal: an internal error occurred"}, "Error"},
	} {
		expect(t, dial(t, url+path+"?to=1", nil), want.msgs...)
		// It ends once the client has been told of the close.
		for start := time.Now(); len(rec.Spans()) == 0 || rec.Spans()[len(rec.Spans())-1].Name != "GET "+path; {
			if time.Since(start) > 10*time.Second {
				t.Fatalf("no span of %s", path)
			}
			time.Sleep(time.Millisecond)
		}
		span := rec.Find(t, "GET "+path)
		if got := span.StatusCode.String(); got != want.status {
			t.Errorf("%s: status %s, want %s", path, got, want.status)
		}
		if got, _ := span.Attr("http.response.status_code"); got.AsInt64() != 101 {
			t.Errorf("%s: status code %d", path, got.AsInt64())
		}
	}
}

// --- what is no stream ---

type BadStreams struct{}

func (BadStreams) Tagged(ctx context.Context, stream *StreamIn[Join]) error { return nil }

func TestBindRefusesInvalidStreamMessagesAndOptions(t *testing.T) {
	for name, tc := range map[string]struct {
		bind func()
		want string
	}{
		"tagged message": {
			bind: func() {
				Service[BadStreams]{
					Routes: Routes[BadStreams]{
						"/x": {Handle: HandleStreamIn(BadStreams.Tagged)},
					},
				}.Bind(BadStreams{})
			},
			want: "tagged to travel outside the message",
		},
		"explicit POST method on stream": {
			bind: func() {
				Service[*Streams]{
					Routes: Routes[*Streams]{
						"POST /wait": {Handle: HandleStreamOut((*Streams).Wait)},
					},
				}.Bind(newStreams())
			},
			want: "stream endpoints always use GET",
		},
		"mixed GET,POST methods on stream": {
			bind: func() {
				Service[*Streams]{
					Routes: Routes[*Streams]{
						"GET,POST /wait": {Handle: HandleStreamOut((*Streams).Wait)},
					},
				}.Bind(newStreams())
			},
			want: "stream endpoints always use GET",
		},
		"wildcard method on stream": {
			bind: func() {
				Service[*Streams]{
					Routes: Routes[*Streams]{
						"* /wait": {Handle: HandleStreamOut((*Streams).Wait)},
					},
				}.Bind(newStreams())
			},
			want: "stream endpoints always use GET",
		},
		"body limit on stream": {
			bind: func() {
				Service[*Streams]{
					Routes: Routes[*Streams]{
						"/wait": {BodyLimit: KiB, Handle: HandleStreamOut((*Streams).Wait)},
					},
				}.Bind(newStreams())
			},
			want: "BodyLimit cannot be set on a stream endpoint",
		},
		"NoBodyLimit on stream": {
			bind: func() {
				Service[*Streams]{
					Routes: Routes[*Streams]{
						"/wait": {BodyLimit: NoBodyLimit, Handle: HandleStreamOut((*Streams).Wait)},
					},
				}.Bind(newStreams())
			},
			want: "BodyLimit cannot be set on a stream endpoint",
		},
	} {
		if got := panicked(tc.bind); !strings.Contains(got, tc.want) {
			t.Errorf("%s: panic %q, want %q", name, got, tc.want)
		}
	}
}

func TestStreamExplicitGETAndInheritedBodyLimitAndStatelessAdapters(t *testing.T) {
	inSeen := make(chan string, 1)
	inReqSeen := make(chan string, 1)
	var streamMWCount atomic.Int32

	srv := Stateless{
		BodyLimit: MiB,
		Routes: StatelessRoutes{
			"GET /in": {
				Handle: FuncStreamIn(func(ctx context.Context, s *StreamIn[string]) error {
					v, err := s.Recv()
					if err != nil {
						return err
					}
					inSeen <- v
					return nil
				}),
			},
			"/in/{tag}": {
				Methods: []string{"GET"},
				Handle: FuncStreamInReq(func(ctx context.Context, p *struct {
					Tag string `path:"tag"`
				}, s *StreamIn[string]) error {
					v, err := s.Recv()
					if err != nil {
						return err
					}
					inReqSeen <- p.Tag + ":" + v
					return nil
				}),
			},
			"/in-resp": {
				Handle: FuncStreamInResp(func(ctx context.Context, s *StreamIn[int]) (*Sum, error) {
					n, err := s.Recv()
					if err != nil {
						return nil, err
					}
					return &Sum{Total: n}, nil
				}),
			},
			"/in-req-resp/{mult}": {
				Handle: FuncStreamInReqResp(func(ctx context.Context, p *struct {
					Mult int `path:"mult"`
				}, s *StreamIn[int]) (*Sum, error) {
					n, err := s.Recv()
					if err != nil {
						return nil, err
					}
					return &Sum{Total: n * p.Mult}, nil
				}),
			},
			"GET /out": {
				Handle: FuncStreamOut(func(ctx context.Context, s *StreamOut[int]) error {
					return s.Send(7)
				}),
			},
			"/out/{n}": {
				Handle: FuncStreamOutReq(func(ctx context.Context, p *struct {
					N int `path:"n"`
				}, s *StreamOut[int]) error {
					return s.Send(p.N)
				}),
			},
			"/inout": {
				Handle: FuncStreamInOut(func(ctx context.Context, s *StreamInOut[string, string]) error {
					v, err := s.Recv()
					if err != nil {
						return err
					}
					return s.Send("echo:" + v)
				}),
			},
			"GET /inout/{prefix}": {
				Handle: FuncStreamInOutReq(func(ctx context.Context, p *struct {
					Prefix string `path:"prefix"`
				}, s *StreamInOut[string, string]) error {
					v, err := s.Recv()
					if err != nil {
						return err
					}
					return s.Send(p.Prefix + ":" + v)
				}),
			},
			"GET /plain": {
				Handle: FuncVoid(func(ctx context.Context) error { return nil }),
			},
		},
		Groups: StatelessGroups{
			"/g": {
				BodyLimit: KiB,
				Routes: StatelessRoutes{
					"GET /out": {
						Handle: FuncStreamOut(func(ctx context.Context, s *StreamOut[string]) error {
							return s.Send("group-ok")
						}),
					},
				},
			},
		},
	}.Bind()

	srv.UseFor(IsStream(), func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			streamMWCount.Add(1)
			next.ServeHTTP(w, r)
		})
	})

	ts := httptest.NewServer(srv)
	t.Cleanup(ts.Close)

	// Plain HTTP route should not trigger IsStream() middleware.
	resp, err := http.Get(ts.URL + "/plain")
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if got := streamMWCount.Load(); got != 0 {
		t.Fatalf("IsStream middleware ran %d times on non-stream route", got)
	}

	// FuncStreamIn (explicit GET)
	ws := dial(t, ts.URL+"/in", nil)
	write(t, ws, websocket.MessageText, `"hello"`)
	expect(t, ws, "closed 1000 ")
	if got := within(t, inSeen); got != "hello" {
		t.Fatalf("inSeen = %q, want hello", got)
	}

	// FuncStreamInReq (Methods: []string{"GET"})
	ws = dial(t, ts.URL+"/in/k", nil)
	write(t, ws, websocket.MessageText, `"v"`)
	expect(t, ws, "closed 1000 ")
	if got := within(t, inReqSeen); got != "k:v" {
		t.Fatalf("inReqSeen = %q, want k:v", got)
	}

	// FuncStreamInResp
	ws = dial(t, ts.URL+"/in-resp", nil)
	write(t, ws, websocket.MessageText, "9")
	expect(t, ws, `{"total":9}`, "closed 1000 ")

	// FuncStreamInReqResp
	ws = dial(t, ts.URL+"/in-req-resp/6", nil)
	write(t, ws, websocket.MessageText, "7")
	expect(t, ws, `{"total":42}`, "closed 1000 ")

	// FuncStreamOut (explicit GET)
	expect(t, dial(t, ts.URL+"/out", nil), "7", "closed 1000 ")

	// FuncStreamOutReq
	expect(t, dial(t, ts.URL+"/out/11", nil), "11", "closed 1000 ")

	// FuncStreamInOut
	ws = dial(t, ts.URL+"/inout", nil)
	write(t, ws, websocket.MessageText, `"a"`)
	expect(t, ws, `"echo:a"`, "closed 1000 ")

	// FuncStreamInOutReq (explicit GET)
	ws = dial(t, ts.URL+"/inout/p", nil)
	write(t, ws, websocket.MessageText, `"b"`)
	expect(t, ws, `"p:b"`, "closed 1000 ")

	// Group with BodyLimit containing a stream route
	expect(t, dial(t, ts.URL+"/g/out", nil), `"group-ok"`, "closed 1000 ")

	if got := streamMWCount.Load(); got != 9 {
		t.Fatalf("IsStream middleware ran %d times, want 9", got)
	}
}
