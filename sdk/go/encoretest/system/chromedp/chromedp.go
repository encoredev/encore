// Package encorechromedp integrates chromedp with Encore system test browsers.
//
// [New] connects chromedp to the headless Chromium managed by Encore for the
// test (see [system.Browser]). Pages reach the application at their normal
// `encore run` addresses, requests automatically carry the test ID, and page
// activity is recorded.
//
//	func TestPaysFromTheBrowser(t *testing.T) {
//		ctx := encoretest.Begin(t)
//		browser := encorechromedp.New(ctx)
//
//		err := encorechromedp.Do(browser,
//			chromedp.Navigate(encorechromedp.URL(browser, "web")),
//			chromedp.Click(`button[name="pay"]`),
//			chromedp.WaitVisible(`#thanks`),
//		)
//		if err != nil {
//			t.Fatal(err)
//		}
//		// Wait for backend work triggered by the click to finish.
//		system.Settled(ctx)
//	}
//
// [Do] and [Run] wrap chromedp.Do and chromedp.Run and automatically record
// the calling test statement and source location as a step. Both the browser
// recording and test telemetry then show which statement triggered each action
// and backend request:
//
//	encorechromedp.Do(browser, chromedp.Click(`button[name="pay"]`))    checkout_test.go:21
//	  click button "Pay"
//	    POST http://localhost:4000/orders 500
//	      POST orders /orders 500
//
// Browser actions executed directly through chromedp.Do and chromedp.Run are
// still recorded by action and target element, just without the enclosing test
// statement label. Use [Step] to group multiple actions under a custom name.
//
// This package uses your module's chromedp dependency (v2 action API with
// chromedp.Action[T], chromedp.Run, and chromedp.Do) and connects to Encore's
// managed browser/chromium component instead of launching a separate browser.
package encorechromedp

import (
	"context"
	"errors"
	"os"
	"regexp"
	"runtime"
	"strings"
	"sync"
	"time"

	"github.com/chromedp/chromedp"
	"github.com/chromedp/chromedp/remote"

	"sdk.encore.dev/v2/encoretest/system"
	"sdk.encore.dev/v2/internal/testscope"
)

// lingerAfterTest is how long after test cleanup chromedp contexts remain open
// as a fallback if the browser has not already closed them.
const lingerAfterTest = time.Minute

// New connects chromedp to the managed browser for the test of ctx—starting it
// if needed—and returns a chromedp context with a new tab (equivalent to
// chromedp.NewContext). Any opts apply only on the first call that starts the
// browser.
//
// The returned context stays bound to the test: pass it (or a derived context)
// to [Do], [Run], [URL], and other encoretest/system helpers. It is closed
// automatically when the browser shuts down at the end of the test rather than
// canceled early, so open pages remain available for failure screenshots; there
// is no cancel function to call. For per-action timeouts, derive a child
// context as usual:
//
//	within, cancel := context.WithTimeout(browser, 10*time.Second)
//	defer cancel()
//	err := encorechromedp.Do(within, chromedp.WaitVisible(`#thanks`))
//
// Open additional tabs with chromedp.NewContext(browser).
//
// New fails the test if called outside a system test or if the browser cannot
// be started or reached.
func New(ctx context.Context, opts ...system.BrowserOption) context.Context {
	s, _ := testscope.Lookup(ctx)
	if s != nil && s.T != nil {
		s.T.Helper()
	}
	alloc := NewAllocator(ctx, opts...)
	browser, cancel := chromedp.NewContext(alloc)
	linger(s, cancel)

	// Connect eagerly so connection errors fail here rather than on the first
	// action. chromedp ties its connection lifetime to this context.
	if err := chromedp.Do(browser); err != nil {
		testscope.Fatal(s, "encorechromedp: failed to connect chromedp to test browser: %v", err)
	}
	return browser
}

// NewAllocator returns the remote allocator context used by [New], for tests
// that want to call chromedp.NewContext directly with custom chromedp options:
//
//	alloc := encorechromedp.NewAllocator(ctx)
//	browser, _ := chromedp.NewContext(alloc, chromedp.WithDebugf(t.Logf))
//
// Like [New], the allocator ends automatically when the test browser shuts
// down.
func NewAllocator(ctx context.Context, opts ...system.BrowserOption) context.Context {
	s, _ := testscope.Lookup(ctx)
	if s != nil && s.T != nil {
		s.T.Helper()
	}
	b := system.Browser(ctx, opts...)
	// Detach from ctx cancellation so chromedp does not close tabs before the
	// test session captures failure screenshots when the test finishes.
	alloc, cancel := remote.NewAllocator(context.WithoutCancel(ctx), b.WSEndpoint, remote.NoModifyURL)
	linger(s, cancel)
	return alloc
}

// linger schedules cancel to run after test cleanup in case closing the
// browser did not already tear down the chromedp context.
func linger(s *testscope.Scope, cancel context.CancelFunc) {
	if s == nil || s.T == nil {
		return
	}
	s.T.Cleanup(func() { time.AfterFunc(lingerAfterTest, cancel) })
}

// URL returns the URL that browser pages use to reach the named gateway or
// frontend (the same address used under `encore run`). See
// [system.TestBrowser.URL].
//
// URL fails the test if no gateway or frontend with the given name exists.
func URL(ctx context.Context, name string) string {
	if s, _ := testscope.Lookup(ctx); s != nil && s.T != nil {
		s.T.Helper()
	}
	return system.Browser(ctx).URL(name)
}

// Run executes action via chromedp.Run and records the calling statement and
// source location as a test step. Browser actions and resulting requests are
// grouped under that step, which is marked failed if action returns an error.
//
//	total, err := encorechromedp.Run(browser, chromedp.Text(`#total`))
//
// Pass the context returned by [New] (or a context derived from it).
func Run[T any](ctx context.Context, action chromedp.Action[T]) (T, error) {
	_, file, line, _ := runtime.Caller(1)
	end := begin(ctx, file, line, "chromedp.Run")
	returned := false
	defer func() {
		if !returned {
			end(errEndedInStep)
		}
	}()
	value, err := chromedp.Run(ctx, action)
	returned = true
	end(err)
	return value, err
}

// Do executes actions in order via chromedp.Do and records the calling
// statement as a test step (see [Run]). It stops at the first error, marks the
// step failed, and returns the error.
func Do(ctx context.Context, actions ...chromedp.Action[chromedp.Void]) error {
	_, file, line, _ := runtime.Caller(1)
	end := begin(ctx, file, line, "chromedp.Do")
	returned := false
	defer func() {
		if !returned {
			end(errEndedInStep)
		}
	}()
	err := chromedp.Do(ctx, actions...)
	returned = true
	end(err)
	return err
}

// errEndedInStep is recorded when the test terminates mid-step (for example
// via t.Fatal inside a custom action).
var errEndedInStep = errors.New("test ended during step")

// begin starts a step labeled with the source statement at file:line, falling
// back to fallback if the source file cannot be read.
func begin(ctx context.Context, file string, line int, fallback string) (end func(error)) {
	name := statement(file, line)
	if name == "" {
		name = fallback
	}
	return system.Browser(ctx).BeginStep(name, file, line)
}

// Step groups actions into a single named test step that can be passed to [Do]
// or chromedp.Do. When executed, it records the step with the file and line
// where Step was called (nested under the outer call when used inside [Do]).
//
//	err := chromedp.Do(browser,
//		encorechromedp.Step("sign in",
//			chromedp.SendKeys(`#email`, "ada@example.com"),
//			chromedp.SendKeys(`#password`, password),
//			chromedp.Submit(`#email`),
//		),
//		encorechromedp.Step("open the cart", chromedp.Click(`#cart`)),
//	)
func Step(name string, actions ...chromedp.Action[chromedp.Void]) chromedp.Action[chromedp.Void] {
	_, file, line, _ := runtime.Caller(1)
	all := chromedp.Steps(actions...)
	return func(ctx context.Context, t *chromedp.Target) (chromedp.Void, error) {
		end := system.Browser(ctx).BeginStep(name, file, line)
		returned := false
		defer func() {
			if !returned {
				end(errEndedInStep)
			}
		}()
		_, err := all(ctx, t)
		returned = true
		end(err)
		return chromedp.Void{}, err
	}
}

// sources caches source file lines by path (nil when unreadable).
var sources sync.Map // string → []string

// Maximum lines and bytes included when formatting a source statement label.
const (
	maxStatementLines = 12
	maxStatementLen   = 120
)

// wrapped strips surrounding boilerplate (`if err := `, `err = `, `; err != nil {`)
// from a call statement.
var wrapped = regexp.MustCompile(`^(?:if\s+)?(?:[\w, ]+:?=\s*)?(.*?)(?:;\s*\w+\s*!=\s*nil\s*\{)?$`)

// statement reads and compacts the Go call expression starting at file:line
// into a single-line step label, returning empty if the file cannot be read.
func statement(file string, line int) string {
	lines := sourceLines(file)
	if line < 1 || line > len(lines) {
		return ""
	}
	// Collect lines until the call's parentheses balance.
	var b strings.Builder
	depth := 0
	for i := line - 1; i < len(lines) && i < line-1+maxStatementLines; i++ {
		text := strings.TrimSpace(lines[i])
		if strings.HasPrefix(text, "//") {
			continue
		}
		if b.Len() > 0 && !strings.HasSuffix(b.String(), "(") && !strings.HasPrefix(text, ")") {
			b.WriteByte(' ')
		}
		b.WriteString(text)
		depth += brackets(text)
		if depth <= 0 {
			break
		}
	}
	text := b.String()
	if m := wrapped.FindStringSubmatch(text); m != nil && m[1] != "" {
		text = m[1]
	}
	// Remove trailing commas from multiline argument lists.
	text = strings.ReplaceAll(text, ",)", ")")
	if len(text) > maxStatementLen {
		cut := maxStatementLen - 1
		for cut > 0 && !utf8Start(text[cut]) {
			cut--
		}
		text = text[:cut] + "…"
	}
	return text
}

// utf8Start reports whether b is the leading byte of a UTF-8 rune.
func utf8Start(b byte) bool { return b&0xC0 != 0x80 }

// brackets returns the net parenthesis depth change in text, ignoring string
// and rune literals.
func brackets(text string) int {
	depth := 0
	var quote byte
	for i := 0; i < len(text); i++ {
		c := text[i]
		switch {
		case quote != 0:
			if c == '\\' && quote != '`' {
				i++
			} else if c == quote {
				quote = 0
			}
		case c == '"' || c == '\'' || c == '`':
			quote = c
		case c == '(':
			depth++
		case c == ')':
			depth--
		}
	}
	return depth
}

// sourceLines reads and caches the lines of the file at path.
func sourceLines(path string) []string {
	if lines, ok := sources.Load(path); ok {
		return lines.([]string)
	}
	var lines []string
	if data, err := os.ReadFile(path); err == nil {
		lines = strings.Split(string(data), "\n")
	}
	sources.Store(path, lines)
	return lines
}
