package streamclient

import (
	"context"
	"encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"

	"sdk.encore.dev/v2/appruntime/clientrt"
	"sdk.encore.dev/v2/clients"
)

type msg struct {
	Text string `json:"text"`
}

// serve answers each path as a stream endpoint would.
func serve(t *testing.T) *clients.ClientSettings {
	t.Helper()
	ctx := context.Background()
	write := func(ws *websocket.Conn, s string) { _ = ws.Write(ctx, websocket.MessageText, []byte(s)) }
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/refused":
			w.WriteHeader(404)
			_, _ = w.Write([]byte(`{"code":"not_found","message":"no such room","details":null}`))
			return
		case "/slow":
			<-r.Context().Done()
			return
		}
		ws, err := websocket.Accept(w, r, &websocket.AcceptOptions{Subprotocols: []string{"encore-ws"}})
		if err != nil {
			return
		}
		defer func() { _ = ws.CloseNow() }()
		ws.SetReadLimit(-1)
		switch r.URL.Path {
		case "/echo":
			for {
				_, b, err := ws.Read(ctx)
				if err != nil {
					return
				}
				write(ws, string(b))
			}
		case "/head":
			write(ws, fmt.Sprintf(`{"text":%q}`, r.URL.RawQuery+" "+r.Header.Get("X-A")+" "+r.Header.Get("X-B")+" "+ws.Subprotocol()))
			_ = ws.Close(1000, "")
		case "/sum":
			for n := 0; ; {
				_, b, err := ws.Read(ctx)
				if err != nil {
					return
				}
				if string(b) == "0" {
					write(ws, fmt.Sprint(n))
					_ = ws.Close(1000, "")
					return
				}
				n += int(b[0] - '0')
			}
		case "/take":
			_, _, _ = ws.Read(ctx)
			_ = ws.Close(1000, "")
		case "/fail":
			write(ws, `{"text":"first"}`)
			_ = ws.Close(websocket.StatusCode(1008), "not_found: no such log: 7")
		case "/internal":
			_ = ws.Close(1011, "internal: an internal error occurred")
		case "/shutdown":
			write(ws, `{"text":"first"}`)
			_ = ws.Close(1001, "the service is shutting down")
		case "/lost":
			write(ws, `{"text":"first"}`)
			_ = ws.CloseNow()
		case "/bad":
			write(ws, `{"text":1}`)
			_, _, _ = ws.Read(ctx)
		case "/wait":
			_, _, _ = ws.Read(ctx)
		}
	}))
	t.Cleanup(srv.Close)
	return &clients.ClientSettings{BaseURL: srv.URL}
}

func req(path string) *clientrt.Request { return &clientrt.Request{Method: "GET", Path: path} }

func receive(t *testing.T, settings *clients.ClientSettings, path string) *Receiver[msg] {
	t.Helper()
	r, err := Receive[msg](t.Context(), clientrt.Service("nowhere"), settings, nil, req(path))
	if err != nil {
		t.Fatal(err)
	}
	return r
}

func TestAStreamBothWays(t *testing.T) {
	s, err := Connect[msg, msg](t.Context(), clientrt.Service("nowhere"), serve(t), nil, req("/echo"))
	if err != nil {
		t.Fatal(err)
	}
	for _, text := range []string{"a", strings.Repeat("x", 1<<20)} {
		if err := s.Send(msg{text}); err != nil {
			t.Fatal(err)
		}
		if got, err := s.Recv(); got.Text != text || err != nil {
			t.Errorf("received %d bytes, %v", len(got.Text), err)
		}
	}
	if err := s.Close(); err != nil {
		t.Error(err)
	}
	if _, err := s.Recv(); err != io.EOF {
		t.Errorf("received once closed: %v", err)
	}
	if err := s.Send(msg{"b"}); clients.Code(err) != clients.Unavailable {
		t.Errorf("sent once closed: %v", err)
	}
}

func TestAHandshakeCarriesItsParameters(t *testing.T) {
	settings := serve(t)
	settings.Header = http.Header{"X-A": {"client"}, "X-B": {"client"}}
	r, err := Receive[msg](t.Context(), clientrt.Service("nowhere"), settings,
		[]clients.CallOption{clients.WithHeader("X-A", "call")},
		&clientrt.Request{Method: "GET", Path: "/head", Query: map[string][]string{"q": {"x y"}}, Header: http.Header{"x-b": {"param"}}})
	if err != nil {
		t.Fatal(err)
	}
	var got []string
	for m, err := range r.All() {
		if err != nil {
			t.Fatal(err)
		}
		got = append(got, m.Text)
	}
	if len(got) != 1 || got[0] != "q=x+y call param encore-ws" {
		t.Errorf("the service got %q", got)
	}
}

func TestAStreamInAnswers(t *testing.T) {
	settings := serve(t)
	c, err := Call[int, int](t.Context(), clientrt.Service("nowhere"), settings, nil, req("/sum"))
	if err != nil {
		t.Fatal(err)
	}
	for _, n := range []int{1, 2, 3, 0} {
		if err := c.Send(n); err != nil {
			t.Fatal(err)
		}
	}
	for range 2 {
		if sum, err := c.Response(); sum != 6 || err != nil {
			t.Errorf("response %d, %v", sum, err)
		}
	}

	// It may end without one.
	c, _ = Call[int, int](t.Context(), clientrt.Service("nowhere"), settings, nil, req("/take"))
	_ = c.Send(1)
	if _, err := c.Response(); clients.Code(err) != clients.Unavailable {
		t.Errorf("no response: %v", err)
	}

	s, err := Send[int](t.Context(), clientrt.Service("nowhere"), settings, nil, req("/take"))
	if err != nil {
		t.Fatal(err)
	}
	_ = s.Send(1)
	if err := s.Wait(); err != nil {
		t.Errorf("ended with %v", err)
	}
}

func TestAStreamFailsAsItsEndpointDid(t *testing.T) {
	settings := serve(t)
	for path, want := range map[string]struct {
		code   clients.ErrCode
		status int
		text   string
	}{
		"/fail":     {clients.NotFound, 404, "no such log: 7"},
		"/internal": {clients.Internal, 500, "an internal error occurred"},
		"/shutdown": {clients.Unavailable, 0, "shutting down"},
		"/lost":     {clients.Unavailable, 0, "connection was lost"},
		"/bad":      {clients.Internal, 0, "decoding the message"},
	} {
		r := receive(t, settings, path)
		var last error
		for _, err := range r.All() {
			last = err
		}
		var callErr *clients.CallError
		if !errors.As(last, &callErr) || callErr.Code != want.code || callErr.Status != want.status || !strings.Contains(callErr.Message, want.text) {
			t.Errorf("%s ended with %#v", path, last)
		}
		_ = r.Close()
	}
	// A sender learns why too, once the close has come.
	s, err := Send[int](t.Context(), clientrt.Service("nowhere"), settings, nil, req("/internal"))
	if err != nil {
		t.Fatal(err)
	}
	if err := s.Wait(); clients.Code(err) != clients.Internal {
		t.Errorf("ended with %v", err)
	}
	if err := s.Send(1); clients.Code(err) != clients.Internal {
		t.Errorf("sent with %v", err)
	}
}

func TestARefusedHandshakeIsItsAnswer(t *testing.T) {
	settings := serve(t)
	_, err := Receive[msg](t.Context(), clientrt.Service("nowhere"), settings, nil, req("/refused"))
	var callErr *clients.CallError
	if !errors.As(err, &callErr) || callErr.Code != clients.NotFound || callErr.Status != 404 || callErr.Message != "no such room" {
		t.Errorf("refused with %#v", err)
	}
	_, err = Receive[msg](t.Context(), clientrt.Service("nowhere"), &clients.ClientSettings{BaseURL: "http://127.0.0.1:1"}, nil, req("/x?secret"))
	if clients.Code(err) != clients.Unavailable || strings.Contains(err.Error(), "secret") {
		t.Errorf("no answer: %v", err)
	}
	// A plain `go test` has no runtime config, so the service is unknown,
	// which Encore never lets a deployed client be: it panics.
	defer func() {
		if r := recover(); r == nil || !strings.Contains(fmt.Sprint(r), `unknown service "nowhere"`) {
			t.Errorf("an unknown service: recovered %v", r)
		}
	}()
	_, _ = Receive[msg](t.Context(), clientrt.Service("nowhere"), nil, nil, req("/x"))
}

func TestATimeoutLimitsConnectingAlone(t *testing.T) {
	settings := serve(t)
	timeout := clients.WithTimeout(50 * time.Millisecond)
	_, err := Receive[msg](t.Context(), clientrt.Service("nowhere"), settings, []clients.CallOption{timeout}, req("/slow"))
	if clients.Code(err) != clients.DeadlineExceeded {
		t.Errorf("connected with %v", err)
	}
	s, err := Connect[msg, msg](t.Context(), clientrt.Service("nowhere"), settings, []clients.CallOption{timeout}, req("/echo"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	time.Sleep(150 * time.Millisecond)
	if err := s.Send(msg{"a"}); err != nil {
		t.Error(err)
	}
	if _, err := s.Recv(); err != nil {
		t.Errorf("past its timeout: %v", err)
	}
}

func TestAContextsEndEndsItsStream(t *testing.T) {
	settings := serve(t)
	ctx, cancel := context.WithCancel(t.Context())
	r, err := Receive[msg](ctx, clientrt.Service("nowhere"), settings, nil, req("/wait"))
	if err != nil {
		t.Fatal(err)
	}
	time.AfterFunc(20*time.Millisecond, cancel)
	if _, err := r.Recv(); clients.Code(err) != clients.Canceled || !errors.Is(err, context.Canceled) {
		t.Errorf("received %v", err)
	}
	if err := r.c.(*conn).send(1); clients.Code(err) != clients.Canceled {
		t.Errorf("sent %v", err)
	}
}

func TestGraphQLSubscribe(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("X-GQL-Sub", "ok")
		c, err := websocket.Accept(w, r, &websocket.AcceptOptions{
			Subprotocols: []string{graphqlWSProtocol},
		})
		if err != nil {
			return
		}
		defer c.CloseNow()
		ctx := r.Context()

		// 1. Expect connection_init.
		_, raw, err := c.Read(ctx)
		if err != nil {
			return
		}
		var initMsg struct {
			Type string `json:"type"`
		}
		if err := json.Unmarshal(raw, &initMsg); err != nil || initMsg.Type != "connection_init" {
			return
		}
		// Send a ping before connection_ack to exercise ping/pong during handshake.
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"ping"}`))
		_, pongRaw, err := c.Read(ctx)
		if err != nil || !strings.Contains(string(pongRaw), `"pong"`) {
			return
		}
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"connection_ack"}`))

		// 2. Expect subscribe.
		_, subRaw, err := c.Read(ctx)
		if err != nil {
			return
		}
		var sub struct {
			Type    string `json:"type"`
			ID      string `json:"id"`
			Payload struct {
				Query     string         `json:"query"`
				Variables map[string]any `json:"variables"`
			} `json:"payload"`
		}
		if err := json.Unmarshal(subRaw, &sub); err != nil || sub.Type != "subscribe" {
			return
		}
		if sub.Payload.Variables["fail"] == true {
			_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"error","id":"`+sub.ID+`","payload":[{"message":"denied","extensions":{"code":"PERMISSION_DENIED"}}]}`))
			return
		}
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"next","id":"`+sub.ID+`","payload":{"data":{"tick":1}}}`))
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"ping"}`))
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"next","id":"`+sub.ID+`","payload":{"data":{"tick":2}}}`))
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"complete","id":"`+sub.ID+`"}`))
	}))
	t.Cleanup(srv.Close)

	type tickResult struct {
		Tick int `json:"tick"`
	}
	settings := &clients.ClientSettings{BaseURL: srv.URL}

	// Happy path + ResponseInfo + All()
	var info clients.ResponseInfo
	sub, err := GraphQLSubscribe[tickResult](
		t.Context(),
		clientrt.Service("nowhere"),
		settings,
		[]clients.CallOption{clients.WithResponseInfo(&info)},
		"/graphql",
		"subscription OnTick { tick }",
		nil,
	)
	if err != nil {
		t.Fatalf("GraphQLSubscribe: %v", err)
	}
	defer sub.Close()
	if info.Status != http.StatusSwitchingProtocols || info.Header.Get("X-GQL-Sub") != "ok" {
		t.Errorf("ResponseInfo = (%d, %q), want (101, ok)", info.Status, info.Header.Get("X-GQL-Sub"))
	}
	var ticks []int
	for item, err := range sub.All() {
		if err != nil {
			t.Fatalf("All error: %v", err)
		}
		ticks = append(ticks, item.Tick)
	}
	if len(ticks) != 2 || ticks[0] != 1 || ticks[1] != 2 {
		t.Errorf("ticks = %v, want [1 2]", ticks)
	}

	// Error path -> GraphQLErrors + mapped ErrCode
	sub2, err := GraphQLSubscribe[tickResult](
		t.Context(),
		clientrt.Service("nowhere"),
		settings,
		nil,
		"/graphql",
		"subscription OnTick($fail: Boolean) { tick }",
		map[string]any{"fail": true},
	)
	if err != nil {
		t.Fatalf("GraphQLSubscribe (error case): %v", err)
	}
	defer sub2.Close()
	_, err = sub2.Recv()
	var callErr *clients.CallError
	if !errors.As(err, &callErr) {
		t.Fatalf("err = %v, want *clients.CallError", err)
	}
	if callErr.Code != clients.PermissionDenied || len(callErr.GraphQLErrors) != 1 || callErr.GraphQLErrors[0].Message != "denied" {
		t.Errorf("callErr = %+v", callErr)
	}
}
