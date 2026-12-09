# A test's browser is the session's, and Encore stands on both its sides

A system test that drives the app's frontends does so with a tool of its own:
Puppeteer, Playwright, chromedp, chromiumoxide. The browser the tool drives
is not the tool's. The test session runs it: a headless Chromium, the
`browser/chromium` component, one for each test that asks, started when the
test first asks and ended with the test. The tool connects to it over the
DevTools Protocol, through the session; the browser reaches the app through
the session's HTTP proxy. From those two places the session makes the
browser the test's, and records it.

**Why:** a browser the tool launched is outside everything a test session
gives a test. Its pages would call the app where their code says it is, the
addresses of `encore run`, which in a test session is another run or
nothing. Its requests would carry no test, so the app would do their work on
the data its services share, and `settled` would not wait for it. And nothing
would tie what a page showed to the statement of the test that caused it, or
to what the app did for it. Each of those could be asked of the test's
author, in four languages and for each tool. Run by the session, the browser
needs none of it.

**The decisions:**

- *One browser to a test.* A browser has one HTTP proxy, and the proxy is
  what says which test a request is for. Tests running side by side each
  have their own process of it, with a profile that goes with it: no
  cookies, storage or pages are shared. It costs a browser's start for each
  test that uses one.
- *The tool connects through the session, which passes the protocol on.*
  Every message goes on as it came, in order. The session reads the commands
  that are a test's doing — a click, a key, a navigation — and names each by
  the element it was done to. Read off the protocol, that is the same for
  every tool and language, and needs nothing of the test.
- *The session records with a connection of its own.* What it turns on in a
  page is in sessions of its own, which the tool's sessions neither see nor
  lose. A new page is held back from the tool until the session has it, so
  nothing a page does is before its recording begins.
- *A page is recorded as its DOM, not as pictures.* rrweb serializes the
  document, then each change to it, from a world of its own in each
  document: the page's scripts see none of it, and a clock the test has
  replaced in the page is not the recording's. A recording is small, plays
  back to any moment, and knows its elements, so that an action can be
  shown on the element it was done to. A frame of another site, and what is
  drawn on a canvas, are not in it.
- *The browser reaches the app at its usual addresses.* The session's proxy
  sends each address `encore run` would give the app — its gateways', its
  service proxy's, its frontends' stable ports — to where the test session
  has it. A page's origin and its API's are then those of development, with
  their CORS and their cookies, and a frontend is told nothing new. The
  browser is started so that this machine's addresses go through the proxy
  too. A developer's own run, up on those ports, is never reached. A
  frontend `encore run` has never served has no usual address, and is
  reached at the session's own.
- *The proxy makes a request the test's.* It adds what the test's own
  clients send: the test's id, as the Request Context field `encore-test`.
  A page could not add it itself: a header of its own on a request to
  another origin has the browser ask the server first. The proxy is past
  that. A WebSocket's handshake is given it too.
- *What the browser does is spans of the test's trace.* A statement, an
  action and a request are each a span, stored as it ends, the child of
  what caused it: an action of the statement that was running, a request of
  the last action. The request's `traceparent` is its span's, so what the
  app does for it is under it. A test reads all of it with its telemetry, a
  failed test prints it, and `encore trace get <id> --test` shows it.
- *A request is put down to the last thing the test did.* Nothing in a page
  follows a click through the promises and timers it sets off. A test does
  one thing at a time, though: what a page requests after a click and
  before the next action is taken to be the click's. What a page requests
  on a timer of its own is wrongly put down to the last action.
- *An adapter says which statement is running, on the tool's connection.*
  Commands of Encore's own (`Encore.stepBegin`, `Encore.stepEnd`) go over
  the connection the tool's commands do, so the order they arrive in says
  which actions are a statement's. No clocks are compared. An adapter is a
  convenience: a tool with none is recorded all the same, by its actions.
- *What a page says went wrong is the test's to know.* An error on its
  console, an exception nothing caught, and a request that failed before it
  was sent are spans with an error, so the test's `errors()` has them.
- *A recording is one file, kept when the test failed.* When a test ends,
  what its browser recorded is written to
  `.encore/test-artifacts/<suite>/<test>/recording.html` if the test failed,
  or if its runner does not say how it ended: the pages, played back beside
  the timeline of what the test did and what the app did for it, with
  nothing else needed to open it. Beside it, the timeline as JSON and a
  picture of each page as it was left, for what reads no HTML. A test can
  ask for it always, or never (`record`, `ENCORE_TEST_RECORD`). Recordings
  older than three days are removed when one is written.

**Consequences:**

- Only Chromium is driven. A tool's own browsers, Firefox and WebKit among
  them, are not Encore's to run, and a test that launches one has a browser
  outside its test session.
- Playwright drives it over the DevTools Protocol (`connectOverCDP`), not
  its own protocol, and with the Chromium Encore pins, not the one a
  Playwright version is built against.
- A browser test needs the `browser/chromium` component, about 100 MB,
  downloaded the first time a test asks for a browser.
- A suite's tests that each open a browser start a browser each.
- What is typed into a password field is not in the timeline, and is masked
  in the recording. Anything else a page shows is in the recording, which is
  a file in the app's directory: `.encore` is not for committing.
- The session's own addresses are routed as the usual ones are, so a test
  that opens `system.url` in the browser has its requests tagged too.
- Requests to other hosts are passed on untouched, and recorded where a
  page fetched them. Blocking them, to keep tests from third parties, is
  not built.
