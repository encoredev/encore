package api

import (
	"encoding/json/v2"
	"fmt"
	"io"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"
)

// Exercise the API server under the same tracing middleware as encore.Run,
// with the real runtime and a remote parent's sampling decision.
func BenchmarkServeTraced(b *testing.B) {
	for _, tc := range []struct{ name, flags string }{
		{"unsampled", "00"}, {"sampled", "01"},
	} {
		b.Run(tc.name, func(b *testing.B) {
			s := newServiceServer()
			s.EncorePrepare()
			h := underServe(s)
			r := httptest.NewRequest("GET", "/users/42?fields=name", nil)
			r.Header.Set("traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-"+tc.flags)
			r.Header.Set("User-Agent", "Go-http-client/1.1")
			b.ReportAllocs()
			for b.Loop() {
				w := httptest.NewRecorder()
				h.ServeHTTP(w, r)
				if w.Code != 200 {
					b.Fatal(w.Code)
				}
			}
		})
	}
}

// Include mux registration in the cost of preparing a server. A handler
// whose symbol differs from the runtime's falls back to path and methods.
func BenchmarkEncorePrepare(b *testing.B) {
	for _, n := range []int{10, 100, 500} {
		for _, mode := range []string{"handler", "fallback"} {
			b.Run(fmt.Sprintf("%s/%d", mode, n), func(b *testing.B) {
				routes := make([]route, n)
				endpoints := make([]endpoint, n)
				for i := range routes {
					path := fmt.Sprintf("/resource%d/{id}", i)
					name := fmt.Sprintf("Get%d", i)
					routes[i] = route{Service: "app", Path: path, Methods: []string{"GET"}, Endpoint: name, Handler: "main." + name}
					endpoints[i].info = EndpointInfo{Path: path, Methods: []string{"GET"}}
					endpoints[i].handlerID = routes[i].Handler
					if mode == "fallback" {
						endpoints[i].handlerID = "example.com/app." + name
					}
				}
				loader := func() ([]route, error) { return routes, nil }
				b.ReportAllocs()
				for b.Loop() {
					s := &Server{routesLoader: loader, endpoints: make([]*endpoint, n)}
					for i, ep := range endpoints {
						s.endpoints[i] = &ep
					}
					s.EncorePrepare()
					if s.endpoints[n-1].info.Service != "app" {
						b.Fatal("missing route metadata")
					}
				}
			})
		}
	}
}

// A pagination header can appear on either side of the response data.
func BenchmarkWritePage(b *testing.B) {
	type headerFirst struct {
		Next  string `header:"X-Next"`
		Items []User `json:"items"`
	}
	type headerLast struct {
		Items []User `json:"items"`
		Next  string `header:"X-Next"`
	}
	for _, n := range []int{1, 100, 1000} {
		items := make([]User, n)
		for i := range items {
			items[i] = User{ID: int64(i + 1), Name: "Anna"}
		}
		for _, tc := range []struct {
			name string
			page any
		}{
			{"first", &headerFirst{"abc", items}},
			{"last", &headerLast{items, "abc"}},
		} {
			b.Run(fmt.Sprintf("%s/%d", tc.name, n), func(b *testing.B) {
				v := reflect.ValueOf(tc.page)
				codec, err := newResponse(v.Type().Elem())
				if err != nil {
					b.Fatal(err)
				}
				b.ReportAllocs()
				for b.Loop() {
					w := httptest.NewRecorder()
					if err := codec.write(w, v, 0, nil); err != nil {
						b.Fatal(err)
					}
				}
			})
		}
	}
}

// A POST with a path parameter and a header can carry a batch of users.
func BenchmarkDecodeBatch(b *testing.B) {
	type batch struct {
		ID    int    `path:"id"`
		Token string `header:"X-Token"`
		Users []User `json:"users"`
	}
	q, err := newRequest(reflect.TypeFor[batch](), map[string]bool{"id": true})
	if err != nil {
		b.Fatal(err)
	}
	for _, n := range []int{1, 100, 1000} {
		users := make([]User, n)
		for i := range users {
			users[i] = User{ID: int64(i + 1), Name: "Anna"}
		}
		for _, tc := range []struct{ name, prefix string }{
			{"compact", `{"users":`},
			{"conflict", `{"Token":false,"users":`},
		} {
			b.Run(fmt.Sprintf("%s/%d", tc.name, n), func(b *testing.B) {
				data, err := json.Marshal(users)
				if err != nil {
					b.Fatal(err)
				}
				body := tc.prefix + string(data) + "}"
				r := httptest.NewRequest("POST", "/groups/42", nil)
				r.SetPathValue("id", "42")
				r.Header.Set("X-Token", "real")
				b.ReportAllocs()
				for b.Loop() {
					r.Body = io.NopCloser(strings.NewReader(body))
					if _, err := q.decode(r); err != nil {
						b.Fatal(err)
					}
				}
			})
		}
	}
}

func BenchmarkDecodeQuery(b *testing.B) {
	type input struct {
		Page int
		Tags []string `query:"tag"`
	}
	q, err := newRequest(reflect.TypeFor[input](), nil)
	if err != nil {
		b.Fatal(err)
	}
	for _, tc := range []struct{ name, extra string }{
		{"plain", ""},
		{"declared", strings.Repeat("&tag=abc", 100)},
		{"unused", strings.Repeat("&unused=some+value%3F", 100)},
		{"escaped", "&state=" + strings.Repeat("%2F%3D%20", 512)},
	} {
		b.Run(tc.name, func(b *testing.B) {
			r := httptest.NewRequest("GET", "/search?page=42"+tc.extra, nil)
			b.ReportAllocs()
			for b.Loop() {
				if _, err := q.decode(r); err != nil {
					b.Fatal(err)
				}
			}
		})
	}
}
