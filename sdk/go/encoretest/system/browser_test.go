package system

import (
	"encoding/json/v2"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync"
	"testing"
)

// said is one command a test's browser session was sent over HTTP.
type said struct {
	Command string
	Params  map[string]any
}

// stepsServer stands in for the session a test's browser is run by: it
// takes the commands that say which statement is running, and keeps them
// in the order they came.
func stepsServer(t *testing.T) (url string, heard func() []said) {
	t.Helper()
	var mu sync.Mutex
	var all []said
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		command, ok := strings.CutPrefix(r.URL.Path, "/encore/token/")
		if !ok || r.Method != http.MethodPost {
			http.Error(w, "not a command", http.StatusNotFound)
			return
		}
		body, _ := io.ReadAll(r.Body)
		var params map[string]any
		if err := json.Unmarshal(body, &params); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		mu.Lock()
		all = append(all, said{command, params})
		n := len(all)
		mu.Unlock()
		w.Header().Set("Content-Type", "application/json")
		if command == "stepBegin" {
			json.MarshalWrite(w, map[string]any{"id": "step" + string(rune('0'+n))})
			return
		}
		io.WriteString(w, "{}")
	}))
	t.Cleanup(srv.Close)
	return srv.URL + "/encore/token", func() []said {
		mu.Lock()
		defer mu.Unlock()
		return append([]said(nil), all...)
	}
}

// How a test wants its browser is handed to the runtime as JSON, with what
// it did not say left out.
func TestBrowserOptionsAreEncodedForTheRuntime(t *testing.T) {
	encode := func(opts ...BrowserOption) string {
		var o browserOptions
		for _, opt := range opts {
			opt.applyBrowser(&o)
		}
		data, err := json.Marshal(o)
		if err != nil {
			t.Fatal(err)
		}
		return string(data)
	}
	if got := encode(); got != `{}` {
		t.Errorf("no options encode as %s", got)
	}
	got := encode(Record(RecordAll), BrowserArgs("--lang=sv"), BrowserArgs("--force-dark-mode"), Window(800, 600))
	want := `{"record":"all","args":["--lang=sv","--force-dark-mode"],"width":800,"height":600}`
	if got != want {
		t.Errorf("the options encode as %s, want %s", got, want)
	}
}

// The runtime's JSON of a test's browser is read into what a test uses of
// it.
func TestBrowserIsReadFromTheRuntimesJSON(t *testing.T) {
	b, err := parseBrowser([]byte(`{
		"ws_endpoint": "ws://127.0.0.1:53211/devtools/browser/abc",
		"urls": {"api": "http://127.0.0.1:4001", "web": "http://localhost:5173", "proxy": "http://127.0.0.1:4000"},
		"recording": "/app/.encore/test-artifacts/suite/test/recording.html",
		"steps_url": "http://127.0.0.1:53211/encore/abc"
	}`))
	if err != nil {
		t.Fatal(err)
	}
	if b.WSEndpoint != "ws://127.0.0.1:53211/devtools/browser/abc" {
		t.Errorf("the endpoint is %q", b.WSEndpoint)
	}
	if !strings.HasSuffix(b.Recording, "recording.html") {
		t.Errorf("the recording is %q", b.Recording)
	}
	if got := b.URL("web"); got != "http://localhost:5173" {
		t.Errorf("web is at %q", got)
	}
	if b.steps.url != "http://127.0.0.1:53211/encore/abc" {
		t.Errorf("steps are said at %q", b.steps.url)
	}
	if _, err := parseBrowser([]byte(`not json`)); err == nil {
		t.Error("what is no JSON was read as a browser")
	}
}

// A browser asked for a gateway or frontend the app has none of fails the
// test, naming those it has.
func TestBrowserURLOfWhatTheAppHasNoneOf(t *testing.T) {
	b, err := parseBrowser([]byte(`{"urls": {"api": "http://127.0.0.1:4001", "web": "http://localhost:5173", "proxy": "http://127.0.0.1:4000"}}`))
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		// With no test to fail, as in a fixture's setup, it panics.
		msg, _ := recover().(string)
		want := `system: the app has no gateway or frontend "shop" (it has: api, web)`
		if msg != want {
			t.Errorf("it said %q, want %q", msg, want)
		}
	}()
	b.URL("shop")
}

// A step is said to begin before what it runs, with where it was called,
// and to end after, with the error it failed with.
func TestStepsAreSaidInOrderWithWhereTheyAre(t *testing.T) {
	url, heard := stepsServer(t)
	b := &TestBrowser{steps: newSteps(url)}

	ran := false
	err := b.Step("add a tee", func() error {
		// The session has heard of the step by the time it runs.
		if got := heard(); len(got) != 1 || got[0].Command != "stepBegin" {
			t.Errorf("when the step ran the session had heard %v", got)
		}
		ran = true
		return nil
	})
	if err != nil || !ran {
		t.Fatalf("the step ran: %v, and returned %v", ran, err)
	}
	failed := errors.New("no such button")
	if err := b.Step("pay", func() error { return failed }); err != failed {
		t.Errorf("the step returned %v, want its own error", err)
	}

	got := heard()
	if len(got) != 4 {
		t.Fatalf("the session heard %d commands, want 4: %v", len(got), got)
	}
	begin := got[0]
	if begin.Params["name"] != "add a tee" {
		t.Errorf("the first step is named %v", begin.Params["name"])
	}
	if file, _ := begin.Params["file"].(string); !strings.HasSuffix(file, "browser_test.go") {
		t.Errorf("the step is at %v, want this file", begin.Params["file"])
	}
	if line, _ := begin.Params["line"].(float64); line <= 0 {
		t.Errorf("the step is at line %v", begin.Params["line"])
	}
	if want := (said{"stepEnd", map[string]any{"id": "step1"}}); !reflect.DeepEqual(got[1], want) {
		t.Errorf("the first step ended as %v, want %v", got[1], want)
	}
	if want := (said{"stepEnd", map[string]any{"id": "step3", "error": "no such button"}}); !reflect.DeepEqual(got[3], want) {
		t.Errorf("the failed step ended as %v, want %v", got[3], want)
	}
}

// A step begun for an adapter says no place when given none, and ends once
// however often it is ended.
func TestBeginStepEndsOnce(t *testing.T) {
	url, heard := stepsServer(t)
	b := &TestBrowser{steps: newSteps(url)}
	end := b.BeginStep("chromedp.Click(`#pay`)", "", 0)
	end(nil)
	end(errors.New("again"))
	got := heard()
	if len(got) != 2 {
		t.Fatalf("the session heard %d commands, want 2: %v", len(got), got)
	}
	if _, has := got[0].Params["file"]; has {
		t.Errorf("a step with no place said one: %v", got[0].Params)
	}
	if _, has := got[1].Params["error"]; has {
		t.Errorf("the step ended with an error it was not first given: %v", got[1].Params)
	}
}

// A session that cannot be told of a step is not told again: the test goes
// on, and does not wait on each step for what has gone.
func TestStepsStopOnceTheSessionIsGone(t *testing.T) {
	var asked int
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		asked++
		http.Error(w, "gone", http.StatusNotFound)
	}))
	defer srv.Close()
	b := &TestBrowser{steps: newSteps(srv.URL)}
	for range 3 {
		if err := b.Step("click", func() error { return nil }); err != nil {
			t.Fatal(err)
		}
	}
	if asked != 1 {
		t.Errorf("the session was asked %d times, want once", asked)
	}

	// One that gave nowhere to say it is never asked.
	none := &TestBrowser{steps: newSteps("")}
	if err := none.Step("click", func() error { return nil }); err != nil {
		t.Fatal(err)
	}
}

// A step the test is failed in is ended all the same.
func TestStepTheTestEndsInIsEnded(t *testing.T) {
	url, heard := stepsServer(t)
	b := &TestBrowser{steps: newSteps(url)}
	done := make(chan struct{})
	go func() {
		defer close(done)
		defer func() { recover() }()
		b.Step("pay", func() error { panic("t.Fatal, in effect") })
	}()
	<-done
	got := heard()
	if len(got) != 2 || got[1].Command != "stepEnd" || got[1].Params["error"] == nil {
		t.Errorf("the session heard %v, want the step ended with an error", got)
	}
}
