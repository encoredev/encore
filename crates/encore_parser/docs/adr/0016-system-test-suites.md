# System test suites are directories marked by `encore.systest.json`

A Service's tests run as that Service's code. They can't test what crosses
Services: a call answered by another Service, a message another Service
handles. We decided an app also has **system tests**: tests that run as no
Service, against the whole app, with its Services started when a test first
reaches them. They live in **Suites**: directories marked by an
`encore.systest.json` file, written in any of the four languages, and run by
that language's own test runner.

```jsonc
// systemtests/encore.systest.json
{
  "name": "checkout",              // default: the directory's name
  "lang": "typescript",            // default: the nearest project file's language
  "test": { "type": "script", "script": "test" },
  "clients": ["orders", "billing"], // default: every service
  "gateways": ["api"],              // default: every gateway (TypeScript)
  "start": ["orders"],              // default: none
  "data": "per-test"                // default; or "shared"
}
```

## Why a marker file

Three things need to know where the Suites are.

- **The parser.** A resource used outside every Service is an error (ADR
  0004), which catches shared code using a database that no Service would be
  granted. A Suite's code needs that rule lifted, and only its code. File
  names can't say which code that is: test files follow naming patterns, a
  Suite's fixtures and helpers do not.
- **The daemon.** A system test's process is not a Service test's: its calls
  reach running Services. "Outside every Service" does not say which it is,
  as a Service test may be run from the app root.
- **`encore test`**, to find the Suites it runs.

The file is the same answer a Service, a Frontend, a Gateway and a Domain
give (ADR 0003): a root is declared by a file in its own directory.

## Decisions

- **Every key is optional**, so `{}` marks a Suite. Its name is its
  directory's, respelled as names are; its language is that of the nearest
  project file (`package.json`, `go.mod`, `pyproject.toml`, `Cargo.toml`): the
  one in its directory, or in the closest directory above it that has one, as
  a Go app's one `go.mod` at its root. An app with none there, or a directory
  with several languages', must say. Unknown
  keys are refused: where leaving a key out means "all of them", a misspelled
  key must not read as left out.
- **A Suite says whose data its tests run on**, in `data`. By default each
  test has data of its own, which is what lets tests run side by side and
  leaves none to clean up after. But a test's data is only what is done for
  the test, and the app does some things for no request: a Worker's loop, a
  job that finds its work in a table. Those work on the data the services
  share, so a Suite that tests them says `"data": "shared"`, and its tests
  share that data too. It is the Suite's to say and not each test's: one
  setting, written once, in every language.
- **A Suite is not a Service.** It is never built for release, never
  deployed, and in no Domain. It does not enter the `meta.v2` proto: only the
  CLI and the daemon need it.
- **Its code may use any resource and name any Service.** What it uses is
  recorded as the Suite's own (`SuiteUsage`), apart from the Services' Usage
  Records, and grants nothing. It says what the Suite's tests can reach.
- **It declares no infrastructure** (ENC0066). A resource declared in a Suite
  could exist only under test. A Suite binds the app's resources with `named`
  (ADR 0006), or imports a Service's declaration when the two share a
  language.
- **It is beside the Services, not in one.** A Suite's directory may not be
  in a Service's or a Frontend's, nor hold one (ENC0020): a Service's files
  are all the Service's. Suites may nest: a file is the innermost's.
- **Its name is no Service's and no other Suite's** (ENC0065), as `encore
  test` selects both by name.
- **It gets generated clients as a Service does**, in its `encore_gen`: for
  each Service in `clients`, and for a TypeScript Suite a Gateway Client for
  each of `gateways`. Left out, each means every one. A client must exist
  before code can import it, so the list can't be read from what the code
  uses. A Suite's Gateway Client is generated for a Suite: a Frontend's is
  given its base URL by the app (ADR 0018), but Encore runs the gateway a
  test calls, so with no `baseURL` option the Suite's calls that gateway in
  the test session, and each request carries the test it is made for.
- **Its files are in no Service's build fingerprint.** Editing a test
  restarts nothing.

## Considered Options

- **A directory-name convention** (`systemtests/`, `e2e/`): rejected. A
  Frontend's existing `e2e/` directory of browser tests would become a Suite
  unasked, and there is nowhere to put options.
- **A list in `encore.app.json`**: rejected. Every other root is declared in
  its own directory, and moving a Suite would mean editing the manifest.
- **A kind of Service** (`encore.service.json` with a test type): rejected.
  A Service is deployed and granted what it uses; a Suite is neither, and
  would be an exception to every rule about Services.
- **Allowing resource use anywhere outside Services**: rejected. It loses
  the check on shared code.

## Consequences

- Go test files (`*_test.go`) are not parsed, so a `named` Bind in one is not
  checked against the app: an unknown name fails when the test runs. A Go
  Suite's helpers in other files are checked.
- A secret or a config is declared, not bound by name, so a Suite reads one
  through the declaring Service's declaration.
