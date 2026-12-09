# Test reports

`encore test --report-dir DIR [--coverage]` runs the services' tests so that they leave
machine-readable results: JUnit XML per service, and line coverage merged across the services
into one lcov file. It is for CI systems and for Encore Cloud's test Jobs (the platform's
`buildsys/images/wrappers/cmd/test-v2`), which read the files rather than the output.

## Who does what

- **A test strategy makes its runner report** (`daemon/test/strategy.rs`). Only the strategy knows
  its runner, so it adds the runner's own flags or environment and declares the files that will
  result (`TestOutputs`: the runner's name, a JUnit file, an lcov file). A strategy whose runner's
  own configuration decides the files (a JavaScript test script) declares that they are to be
  searched for (`TestOutputs.search`), and where to merge several. A strategy that declares
  nothing is not supported yet. Its service is still run and listed in the manifest, and the CLI
  says that it wrote no report.
- **The daemon picks the layout**: each service writes to `DIR/<service>/`, and the paths travel
  back in `GetTestCommands` (`TestCommand.outputs`) with the command that writes them.
- **Every reporting command is told the same**, whatever its language: `ENCORE_TEST_REPORT_DIR`
  is its service's directory (v1's name for where a test script reports), and
  `ENCORE_TEST_COVERAGE` is `1` when coverage is wanted. A runner Encore drives reads them
  (`python_runner.py` writes `coverage.lcov` there), as does a test script, and a test may write a
  report of its own beside its runner's. A strategy that does not report sets neither: nothing
  would read what was written.
- **The CLI does what spans the services** (this module). Before the run it empties each selected
  service's directory and removes the previous `manifest.json` and `coverage.lcov`, so a stale
  file is never read as this run's. A service's directory is cleared only when it is empty or
  marked `.encore-test-report` by a previous run, and the run is refused before anything is
  removed otherwise: `DIR` is the user's to name, and `--report-dir .` at the root of an app whose
  service `users` lives in `users/` must not delete it. After the run it writes the manifest and
  merges the coverage. It touches nothing else in `DIR`. Services that were not selected keep their old directories, so
  read the manifest rather than the directory listing.
- **Reporting never decides the result.** `encore test --report-dir` exits as its tests did, so a
  CI system never sees passing tests fail over a report. Coverage that cannot be read or written
  costs the coverage only (the manifest says why), and a manifest that cannot be written is a
  warning; the runners keep to it too (`python_runner.py` treats anything coverage.py raises as
  no coverage, and `encore go-test-report` warns of a report it cannot write). Only preparing the
  report directory, before any test runs, is an error: it refuses to clear a directory that is not
  its own.
- **No tests is an empty manifest.** With `--pass-with-no-tests`, which the test Job passes, a
  run where no selected target has a test command exits 0 and writes a manifest listing no
  services, so the reader never mistakes a previous run's for this one's.
- **An explicit command (`encore test pytest -x`) cannot report**, so `--report-dir` conflicts
  with one: the CLI cannot know what an arbitrary command writes.

## The layout

```
DIR/
  manifest.json          what this run wrote; read it first
  coverage.lcov          with --coverage: every service's coverage, merged
  <service>/.encore-test-report  marks the directory as encore test's to clear
  <service>/junit.xml    the runner's report
  <service>/coverage.lcov  the service's own coverage, as its runner wrote it
```

`manifest.json` holds `version` (raised for a change a reader must know of), `coverage` (the merged
file, when any service reported coverage) and `services[]`. Each service entry has `name`,
`language` (its strategy's: go, rust, python, typescript, script, custom), `runner`, `root_dir`
(absolute), `exit_code`, and `junit` and `lcov` when the runner actually wrote them. With
`--coverage`, a service without coverage has `coverage_unavailable`, saying why: what its runner
recorded in `<service>/coverage-unavailable.txt` (Python's when coverage.py is not installed), else
that the runner wrote none, or that its language cannot measure coverage yet. Paths are relative
to `DIR` and `/`-separated. Exit codes are the shell's: a command killed by a signal is 128 plus
the signal.

## Coverage is one report for the app

The services' lcov files are merged by absolute source path (`lcov.rs`). A file that several
services' tests ran is one file of the report, with its lines, functions and branches unioned and
its hits summed. Relative `SF` paths resolve against the service's root, where its runner ran. The
merged file names files by absolute path and recomputes the summary records (`LF`, `FNF`, …).
lcov is the format every runner can produce, so this is where the languages meet. The platform
turns the merged file into its own format, with service attribution from `root_dir`.

A service is measured over its own sources only, and that includes the files no test imported, at
zero: a service without tests counts against the total, as an untested Go package does. Code
outside every service root (a shared library directory) is not measured unless a service's coverage
configuration names it.

## The process

Without reporting, a single service's test command replaces the CLI (`exec`), as before. With
reporting the CLI must outlive the command to write the manifest, so the command runs in the
foreground instead (`encore_os::process::wait_foreground`). It still has the terminal. While it
runs, Ctrl-C and SIGQUIT are left to it, since the terminal signals the whole foreground group.
SIGTERM and SIGHUP sent to the CLI are forwarded, so ending the CLI ends the tests. Several
services already ran as children, with their output prefixed.

## Languages

| Strategy | Report | Coverage |
|---|---|---|
| python | pytest's `--junitxml`; the suite is named for the service | coverage.py, driven by `python_runner.py` |
| go | `go test -json`, turned into JUnit by `encore go-test-report`; a suite per package | go test's cover profile, turned into lcov |
| typescript, script | whatever the script's runner writes to `ENCORE_TEST_REPORT_DIR`, found and merged (`gather.rs`) | the same, in lcov |
| rust, custom | not yet | not yet |

### Python

- **A service opts in to coverage by depending on coverage.py** (`uv add --dev coverage`), as an
  Encore.ts app opts in by installing its runner's coverage provider. Encore ships no coverage.py
  of its own, so a service's version is the only one there is. Without it the tests run without
  coverage, and the manifest's `coverage_unavailable` says to add the dependency, so a missing
  report reads as a step not taken rather than a fault.
- **The runner drives coverage.py itself** rather than relying on pytest-cov: the runner controls
  where the lcov goes. A service already running pytest-cov from its own `addopts` has two tracers
  running; keep coverage settings in coverage.py's configuration instead. Processes the tests start,
  pytest-xdist's workers among them, are not measured yet.
- **A service's coverage configuration wins** (`.coveragerc`, `[tool.coverage]` and the rest, as
  coverage.py reads them). Without a `source`, the service root is measured, without its tests
  (`test_*.py`, `*_test.py`, `conftest.py`, `tests/`) unless the configuration sets `omit`. An
  environment inside the service (`.venv`, `site-packages`) is always omitted.
- An empty suite is a pass, as without reporting. Its JUnit file has no tests, and its coverage is
  the service's files, at zero.

### TypeScript and scripts

- **The script reports, as in Encore v1.** The tests are the app's `package.json` script, so only
  its runner's configuration knows what it writes, to the directory in `ENCORE_TEST_REPORT_DIR`.
  As the name is v1's, a configuration written from v1's docs reports unchanged; with
  `ENCORE_TEST_COVERAGE`, it can also leave coverage out when it is not wanted, which v1 had no
  way to say. The runner is named from the script's text (vitest, jest, mocha, `bun test`,
  `node --test`), else for the command.
- **The reports are found by v1's rules** once the script has run: JUnit in `.xml` files, lcov in
  `lcov.info` and `.lcov` files, in the service's directory or one directly below it, which is
  where a reporter configured with a subdirectory writes (v8 coverage's `reportsDirectory`). An XML
  file whose root is neither `<testsuites>` nor `<testsuite>` (a Cobertura report) is not JUnit.
  Without `--coverage`, lcov files are ignored, as v1 ignored them.
- **Several are merged into one**, as the manifest names one of each: each `<testsuite>` element
  is copied as its runner wrote it under one `<testsuites>` root, into `junit.xml`. The root
  carries their totals, as a runner's own root does: counted from their cases, as `junit.rs`
  counts, and their times summed. The lcov files are merged by `lcov.rs` into `coverage.lcov`.
  One file is named where it is.
- **A runner may clear the directory it writes to** (Vitest clears its coverage directory before a
  run), so the CLI marks each service's directory again after the run if its marker is gone.

### Go

- **go test writes no JUnit**, so the strategy runs it with `-json` through a hidden command of the
  CLI, `encore go-test-report` (`go.rs`), rather than teaching the CLI's run loop one runner's
  stream. The command stays a plain command that the run loop runs like any other, and its exit
  code is go test's.
- **The output is `go test -v`'s**: with `-json`, go test reports every test, and the wrapper shows
  each event's text as it comes. A Job log reads as a v1 app's did.
- **The JUnit is the platform's v1 converter, ported** (`gotest.rs`, from buildsys's
  `wrappers/internal/testreport`): a suite per package, a case per test and subtest, and for a
  failed case the line that says why (a testify assertion, a panic, then the testing package's
  first `file.go:NN:` line). A package that does not build is one `build` error, with the
  packages it kept from building folded in. A test the binary never finished (a timeout, a panic
  elsewhere, `os.Exit`) is an error that says where it stopped. A package replayed from the cache
  is marked with the `cached` property. Two differences: v1's collapsing of its runtime's request
  logs is left out, as the v2 runtime does not write them, and a skip's reason is read from
  before its `--- SKIP` line, where go test's streamed output puts it.
- **Coverage is go test's profile** (`-coverprofile`, kept as `coverage.out` for
  `go tool cover`), converted to lcov by the v1 rules (`gocover.rs`). Files are mapped to disk
  through `go list -m`, as go test ran them. A line counts when a block covers code on it, not
  only whitespace, a comment or closing punctuation, and its hits are its busiest block's. Generated
  files (`// Code generated … DO NOT EDIT.`) and files that are not on disk are left out.
  Functions come from gofmt's layout, as `FN` records. The mode is `atomic`, which counts like
  `count` and is the one `-race` allows.
- **Each package is covered by its own tests only**: there is no `-coverpkg`, as in v1. With
  `-coverpkg=./...` every test binary depends on every package, so any change reruns every test,
  and one package that does not compile fails them all. Packages without tests are in the
  profile regardless, at zero.
