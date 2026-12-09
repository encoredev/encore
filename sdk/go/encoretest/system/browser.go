package system

import (
	"bytes"
	"context"
	"encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"net/http"
	"runtime"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testscope"
)

// BrowserOption configures [Browser]. Available options are [Record],
// [BrowserArgs], and [Window].
type BrowserOption interface {
	applyBrowser(*browserOptions)
}

// browserOptions is the JSON payload sent to the runtime when starting a test
// browser; unset fields are omitted.
type browserOptions struct {
	Record string   `json:"record,omitempty"`
	Args   []string `json:"args,omitempty"`
	Width  int      `json:"width,omitzero"`
	Height int      `json:"height,omitzero"`
}

type browserOptionFunc func(*browserOptions)

func (f browserOptionFunc) applyBrowser(o *browserOptions) { f(o) }

// RecordWhen controls when browser recordings are retained. See [Record].
type RecordWhen string

const (
	// RecordFailed keeps recordings only for failed tests. This is the
	// default unless overridden by ENCORE_TEST_RECORD.
	RecordFailed RecordWhen = "failed"
	// RecordAll keeps recordings for every test.
	RecordAll RecordWhen = "all"
	// RecordOff disables browser recordings.
	RecordOff RecordWhen = "off"
)

// Record controls when the browser recording is saved, overriding the default
// [RecordFailed] behavior.
func Record(when RecordWhen) BrowserOption {
	return browserOptionFunc(func(o *browserOptions) { o.Record = string(when) })
}

// BrowserArgs appends extra command-line arguments to the browser launch
// flags after Encore's defaults.
func BrowserArgs(args ...string) BrowserOption {
	return browserOptionFunc(func(o *browserOptions) { o.Args = append(o.Args, args...) })
}

// Window sets the browser viewport size in CSS pixels, overriding the default
// 1280×800.
func Window(width, height int) BrowserOption {
	return browserOptionFunc(func(o *browserOptions) { o.Width, o.Height = width, height })
}

// TestBrowser represents the managed browser instance for a system test. See
// [Browser].
type TestBrowser struct {
	// WSEndpoint is the Chrome DevTools Protocol WebSocket URL to connect
	// automation clients to (for example, chromedp's NewRemoteAllocator or
	// rod's ControlURL).
	WSEndpoint string
	// Recording is the path to the self-contained HTML recording written when
	// the test ends, pairing page playback with test and app telemetry. Empty
	// when recording is disabled or not retained.
	Recording string

	urls map[string]string
	// s is the owning test scope, used to report failures from URL.
	s *testscope.Scope
	// steps reports named test steps to the browser session.
	steps *steps
}

// browsers caches the active TestBrowser per test scope so repeated Browser
// calls reuse the same instance without contacting the session again.
var browsers sync.Map // *testscope.Scope → *TestBrowser

// Browser returns the headless Chromium instance managed by Encore for the
// test of ctx. It starts lazily on the first call (when opts take effect) and
// shuts down automatically when the test ends.
//
// The browser is wired into the test session just like SDK calls:
//
//   - Pages reach frontends and gateways at their normal `encore run`
//     addresses (such as http://localhost:4000), routed transparently to the
//     test session. Use [TestBrowser.URL] to get the URL to open.
//   - Requests made by pages carry the test ID automatically, so backend work
//     runs on the test's isolated data and [Settled] waits for it.
//   - Browser actions, network requests, console errors, uncaught exceptions,
//     and failed requests appear in [Telemetry] alongside the backend spans
//     they trigger.
//   - Page activity is recorded; on failure, the test logs the path to the
//     HTML replay file ([TestBrowser.Recording]).
//
// For chromedp, prefer sdk.encore.dev/v2/encoretest/system/chromedp, which
// connects automatically and records test statements as steps. Use Browser
// directly for any other DevTools Protocol client:
//
//	b := system.Browser(ctx)
//	browser := rod.New().ControlURL(b.WSEndpoint).MustConnect()
//	page := browser.MustPage(b.URL("web"))
//
// Encore downloads the browser/chromium component automatically the first time
// a test requests a browser.
//
// Browser fails the test if called outside a system test or if the browser
// fails to start.
func Browser(ctx context.Context, opts ...BrowserOption) *TestBrowser {
	s, err := systemScope(ctx)
	if s != nil && s.T != nil {
		s.T.Helper()
	}
	if err != nil {
		testscope.Fatal(s, "%v", err)
	}
	if b, ok := browsers.Load(s); ok {
		return b.(*TestBrowser)
	}
	var o browserOptions
	for _, opt := range opts {
		opt.applyBrowser(&o)
	}
	options, err := json.Marshal(o)
	if err != nil {
		testscope.Fatal(s, "system: invalid browser options: %v", err)
	}
	// Block until the test session starts the browser.
	data, err := sdkcore.TestBrowser(s.ID, string(options))
	if err != nil {
		testscope.Fatal(s, "system: %v", err)
	}
	b, err := parseBrowser(data)
	if err != nil {
		testscope.Fatal(s, "system: %v", err)
	}
	b.s = s
	if s.T != nil {
		// Reuse the same browser for the rest of the test and clear on cleanup.
		if had, loaded := browsers.LoadOrStore(s, b); loaded {
			return had.(*TestBrowser)
		}
		s.T.Cleanup(func() { browsers.Delete(s) })
	}
	return b
}

// parseBrowser decodes the runtime's JSON description of a test browser.
func parseBrowser(data []byte) (*TestBrowser, error) {
	var wire struct {
		WSEndpoint string            `json:"ws_endpoint"`
		URLs       map[string]string `json:"urls"`
		Recording  string            `json:"recording"`
		StepsURL   string            `json:"steps_url"`
	}
	if err := json.Unmarshal(data, &wire); err != nil {
		return nil, fmt.Errorf("failed to parse browser info from test session: %w", err)
	}
	return &TestBrowser{
		WSEndpoint: wire.WSEndpoint,
		Recording:  wire.Recording,
		urls:       wire.URLs,
		steps:      newSteps(wire.StepsURL),
	}, nil
}

// URL returns the URL that browser pages use to reach the named gateway or
// frontend (the same address used under `encore run`, routed to the test
// session by the browser proxy).
//
// Unlike the package-level [URL] function, which returns direct session
// addresses for non-browser clients, TestBrowser.URL is intended for pages
// loaded inside the managed browser.
//
// URL fails the test if no gateway or frontend with the given name exists.
func (b *TestBrowser) URL(name string) string {
	if b.s != nil && b.s.T != nil {
		b.s.T.Helper()
	}
	url, ok := b.urls[name]
	if !ok {
		known := make([]string, 0, len(b.urls))
		for name := range b.urls {
			// Skip the session's internal service proxy entry.
			if name != "proxy" {
				known = append(known, name)
			}
		}
		sort.Strings(known)
		has := "none"
		if len(known) > 0 {
			has = strings.Join(known, ", ")
		}
		testscope.Fatal(b.s, "system: the app has no gateway or frontend %q (it has: %s)", name, has)
	}
	return url
}

// Step runs fn as a named step in the test's telemetry and browser recording,
// capturing the caller's file and line. Browser actions and resulting requests
// executed during fn are grouped under name. If fn returns an error, the step
// is marked failed and the error is returned.
//
//	err := b.Step("pay with a saved card", func() error {
//		return page.MustElement("#pay").Click(proto.InputMouseButtonLeft, 1)
//	})
//
// Use Step to group multiple actions under one label, or when using a browser
// tool without a dedicated step adapter.
func (b *TestBrowser) Step(name string, fn func() error) error {
	_, file, line, _ := runtime.Caller(1)
	end := b.BeginStep(name, file, line)
	// Handle tests that exit early inside fn (for example via t.Fatal).
	returned := false
	defer func() {
		if !returned {
			end(errors.New("test ended during step"))
		}
	}()
	err := fn()
	returned = true
	end(err)
	return err
}

// BeginStep starts a named step at the given source file and line (pass an
// empty file to omit location) and returns a function to end it with an
// optional error. Browser actions and requests occurring until end is called
// are recorded under the step.
//
// BeginStep is intended for browser tool adapters; tests should normally use
// [TestBrowser.Step]. It blocks until the session acknowledges the step so
// subsequent browser commands stay ordered. If the session cannot be reached,
// further step notifications are silently skipped.
func (b *TestBrowser) BeginStep(name, file string, line int) (end func(err error)) {
	id := b.steps.begin(name, file, line)
	var once sync.Once
	return func(err error) {
		once.Do(func() { b.steps.end(id, err) })
	}
}

// steps posts test step lifecycle events over HTTP to the test session's
// browser listener.
type steps struct {
	// url is the step endpoint base URL, or empty if unavailable.
	url    string
	client *http.Client
	// gone disables further requests once the session stops responding.
	gone atomic.Bool
}

// stepTimeout is the HTTP timeout for reporting a step event.
const stepTimeout = 5 * time.Second

func newSteps(url string) *steps {
	return &steps{
		url: strings.TrimRight(url, "/"),
		client: &http.Client{
			Timeout: stepTimeout,
			// The session runs on localhost; bypass any HTTP proxy.
			Transport: &http.Transport{Proxy: nil, MaxIdleConnsPerHost: 2},
		},
	}
}

// begin starts the named step and returns its ID, or empty if not accepted.
func (s *steps) begin(name, file string, line int) string {
	params := map[string]any{"name": name}
	if file != "" {
		params["file"] = file
		params["line"] = line
	}
	var answer struct {
		ID string `json:"id"`
	}
	if !s.say("stepBegin", params, &answer) {
		return ""
	}
	return answer.ID
}

// end finishes step id, recording err if non-nil.
func (s *steps) end(id string, err error) {
	if id == "" {
		return
	}
	params := map[string]any{"id": id}
	if err != nil {
		params["error"] = err.Error()
	}
	s.say("stepEnd", params, nil)
}

// say sends command with params and unmarshals the response into out when
// non-nil. It reports whether the session accepted the request.
func (s *steps) say(command string, params map[string]any, out any) bool {
	if s == nil || s.url == "" || s.gone.Load() {
		return false
	}
	body, err := json.Marshal(params)
	if err != nil {
		return false
	}
	resp, err := s.client.Post(s.url+"/"+command, "application/json", bytes.NewReader(body))
	if err != nil {
		// The browser has exited or is not managed by Encore.
		s.gone.Store(true)
		return false
	}
	defer resp.Body.Close()
	answer, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil || resp.StatusCode != http.StatusOK {
		s.gone.Store(true)
		return false
	}
	if out != nil {
		return json.Unmarshal(answer, out) == nil
	}
	return true
}
