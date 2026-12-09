package api

import (
	"context"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

// --- endpoints whose payloads use what encoding/json/v2 does differently ---

type JSONService struct{}

type Audit struct{ By string }

type Doc struct {
	ID       int64             `json:"id,string"`
	Name     string            `json:"name"`
	Tags     []string          `json:"tags"`
	Labels   map[string]string `json:"labels"`
	Hash     [4]byte           `json:"hash"`
	Note     string            `json:"note,omitempty"`
	Modified time.Time         `json:"modified,omitzero"`
	*Audit
	Rest map[string]any `json:",embed"`
}

func (JSONService) Echo(ctx context.Context, d *Doc) (*Doc, error) { return d, nil }

type Window struct {
	Since time.Time   `query:"since"`
	Days  []time.Time `query:"day"`
	Stamp time.Time   `header:"X-Stamp"`
}

type WindowResponse struct {
	Since time.Time `header:"X-Since"`
	Count int       `json:"count"`
}

func (JSONService) Range(ctx context.Context, w *Window) (*WindowResponse, error) {
	return &WindowResponse{Since: w.Since, Count: len(w.Days)}, nil
}

var jsonAPI = Service[JSONService]{
	Routes: Routes[JSONService]{
		"POST /docs": {Handle: Handler(JSONService.Echo)},
		"GET /range": {Handle: Handler(JSONService.Range)},
	},
}

func TestBodiesAreEncodedWithJSONV2(t *testing.T) {
	s := jsonAPI.Bind(JSONService{})
	w := do(t, s, httptest.NewRequest("POST", "/docs", strings.NewReader(`{"id":"42","name":"n","hash":"AQIDBA==","extra":true}`)))
	if w.Code != 200 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	got := w.Body.String()
	for _, want := range []string{
		// ,string quotes the number both ways.
		`"id":"42"`,
		// Nil slices and maps are [] and {}, not null.
		`"tags":[]`,
		`"labels":{}`,
		// A [4]byte is base64.
		`"hash":"AQIDBA=="`,
		// The embedded map took the member no field did, and writes it back.
		`"extra":true`,
	} {
		if !strings.Contains(got, want) {
			t.Errorf("the response %s lacks %s", got, want)
		}
	}
	for _, absent := range []string{
		// omitempty and omitzero leave the zero values out.
		`"note"`, `"modified"`,
		// A nil embedded pointer's fields are left out.
		`"By"`,
	} {
		if strings.Contains(got, absent) {
			t.Errorf("the response %s holds %s", got, absent)
		}
	}
}

func TestJSONV2RefusesWhatV1Took(t *testing.T) {
	s := jsonAPI.Bind(JSONService{})
	for _, body := range []string{
		// A number where ,string wants it quoted.
		`{"id":42}`,
		// Duplicate names.
		`{"name":"a","name":"b"}`,
		// Invalid UTF-8.
		"{\"name\":\"\xff\"}",
		// Trailing data after the value.
		`{"name":"a"} {}`,
	} {
		w := do(t, s, httptest.NewRequest("POST", "/docs", strings.NewReader(body)))
		if w.Code != 400 {
			t.Errorf("%q: status %d, want 400: %s", body, w.Code, w.Body)
		}
		if e := decodeJSON[errBody](t, w); e.Code != "invalid_argument" {
			t.Errorf("%q: code %q", body, e.Code)
		}
	}
}

func TestNamesMatchCaseSensitively(t *testing.T) {
	s := jsonAPI.Bind(JSONService{})
	// "Name" is not "name": in v2 it is an unknown member, which the
	// embedded map takes.
	w := do(t, s, httptest.NewRequest("POST", "/docs", strings.NewReader(`{"Name":"upper"}`)))
	got := w.Body.String()
	if !strings.Contains(got, `"name":""`) || !strings.Contains(got, `"Name":"upper"`) {
		t.Errorf("got %s", got)
	}
}

func TestParametersMayBeTextTypes(t *testing.T) {
	s := jsonAPI.Bind(JSONService{})
	req := httptest.NewRequest("GET", "/range?since=2026-10-26T10:00:00Z&day=2026-10-01T00:00:00Z&day=2026-10-02T00:00:00Z", nil)
	req.Header.Set("X-Stamp", "2026-10-26T11:00:00+02:00")
	w := do(t, s, req)
	if w.Code != 200 {
		t.Fatalf("status %d: %s", w.Code, w.Body)
	}
	if got := w.Header().Get("X-Since"); got != "2026-10-26T10:00:00Z" {
		t.Errorf("X-Since %q", got)
	}
	if got := decodeJSON[map[string]any](t, w)["count"]; got != float64(2) {
		t.Errorf("count %v", got)
	}

	w = do(t, s, httptest.NewRequest("GET", "/range?since=yesterday", nil))
	if w.Code != 400 {
		t.Errorf("a bad time: status %d: %s", w.Code, w.Body)
	}
}
