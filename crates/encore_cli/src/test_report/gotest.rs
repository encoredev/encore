//! Turning a `go test -json` stream into a JUnit report.
//!
//! A port of the platform's converter for v1 apps (buildsys's
//! `wrappers/internal/testreport`, `gotest.go` and `output.go`), so that a v2
//! app's Go tests read on Encore Cloud as a v1 app's did: a suite per package,
//! a case per test (subtests included, under their full name), and for a
//! failed case the line of its output that says why. The one part left out is
//! the collapsing of the v1 Go runtime's request logs, which the v2 runtime
//! does not write.

use std::collections::HashMap;

use super::junit::{CACHED_PROPERTY, Outcome, Testcase, Testsuite, Testsuites};

/// Caps the output attached to a failed or errored test case.
const MAX_TEST_OUTPUT: usize = 64 << 10;

/// How much of the start of a test's output survives a cut; the rest of
/// [`MAX_TEST_OUTPUT`] goes to its end, where a failure is usually reported.
const OUTPUT_HEAD: usize = 16 << 10;

/// The end of a test's output kept past a cut, leaving room for the marker.
const TAIL_SIZE: usize = MAX_TEST_OUTPUT - OUTPUT_HEAD - 64;

const TRUNCATED_MARKER: &str = "\n… [truncated]";

/// One line of `go test -json` (see `go doc test2json`).
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct Event {
    action: String,
    package: String,
    test: String,
    elapsed: f64,
    output: String,
    /// Names the package of a build event in place of `Package`:
    /// "example.com/app/a [example.com/app/a.test]".
    import_path: String,
    /// On a package's "fail", the package whose build failed and kept this
    /// one from running: the package itself, or one it imports.
    failed_build: String,
}

#[derive(Debug, Default)]
struct Test {
    /// Empty while running; pass, fail, skip.
    status: String,
    elapsed: f64,
    output: TestOutput,
}

#[derive(Debug, Default)]
struct Package {
    /// Empty until the package's own pass, fail or skip.
    status: String,
    elapsed: f64,
    build_failed: bool,
    /// The package whose failed build kept this one from building, when that
    /// is another package.
    broken_by: String,
    /// go test replayed the package's result from its cache rather than ran
    /// it: the tests' times are then the original run's.
    cached: bool,
    build_output: CappedBuffer,
    /// Output not attributed to a test (panics, TestMain).
    output: TestOutput,
    tests: HashMap<String, Test>,
    order: Vec<String>,
}

/// Reads a `go test -json` stream a line at a time, and builds the JUnit
/// report of it once the stream has ended ([`GoConverter::report`]).
#[derive(Debug, Default)]
pub(crate) struct GoConverter {
    packages: HashMap<String, Package>,
    order: Vec<String>,
}

impl GoConverter {
    /// Takes one line of the stream, without its newline, and returns the text
    /// to show for it: an output event's text, which is what `go test -v`
    /// would have printed, or a line that is not an event (toolchain noise, a
    /// stray "[no test files]") as it was.
    pub fn line(&mut self, line: &str) -> Option<String> {
        // test2json lines are JSON objects, and the tests' own stdout has
        // already been wrapped in output events.
        let event = line
            .starts_with('{')
            .then(|| serde_json::from_str::<Event>(line).ok())
            .flatten()
            .filter(|event| !event.action.is_empty());
        let Some(event) = event else {
            return Some(format!("{line}\n"));
        };
        let name = if event.package.is_empty() {
            // A build event: without this its output, the compiler's errors,
            // went to a suite with no name.
            first_word(&event.import_path).to_string()
        } else {
            event.package.clone()
        };
        let name = name.as_str();
        if !self.packages.contains_key(name) {
            self.order.push(name.to_string());
        }
        let package = self.packages.entry(name.to_string()).or_default();
        if event.test.is_empty() {
            return package.event(name, event);
        }
        if !package.tests.contains_key(&event.test) {
            package.order.push(event.test.clone());
        }
        let test = package.tests.entry(event.test).or_default();
        match event.action.as_str() {
            "output" => {
                test.output.write(&event.output);
                return Some(event.output);
            }
            "pass" | "fail" | "skip" => {
                test.status = event.action;
                test.elapsed = event.elapsed;
            }
            // Benchmarks have no run/pass pair; a bench event is the whole
            // result.
            "bench" => test.status = "pass".to_string(),
            // run, pause, cont carry nothing the report needs.
            _ => {}
        }
        None
    }

    /// Builds the report, named `name`: one suite per package, one case per
    /// test. Output is attached only to failed and errored cases; a passing
    /// test's output is already in the log. Tests without a result by now
    /// are errors: the test binary ended without reporting one.
    pub fn report(mut self, name: &str) -> Testsuites {
        for package in self.packages.values_mut() {
            package.output.finish();
            for test in package.tests.values_mut() {
                test.output.finish();
            }
        }
        // A package that does not compile keeps every package importing it
        // from building too, and go test fails each of them with only
        // "[build failed]". That is one failure, not one per package: they are
        // folded into the build case of the package that does not compile.
        let mut knock_on: HashMap<&str, Vec<&str>> = HashMap::new();
        for name in &self.order {
            if let Some(broken) = self.broken_by(&self.packages[name]) {
                knock_on.entry(broken).or_default().push(name);
            }
        }

        let mut report = Testsuites {
            name: name.to_string(),
            suites: Vec::new(),
        };
        for name in &self.order {
            let package = &self.packages[name];
            if self.broken_by(package).is_some() {
                continue;
            }
            let mut suite = Testsuite {
                name: name.clone(),
                time: package.elapsed,
                ..Default::default()
            };
            if package.cached {
                suite
                    .properties
                    .push((CACHED_PROPERTY.to_string(), "true".to_string()));
            }
            let case = |test: &str, time, outcome| Testcase {
                name: test.to_string(),
                classname: name.clone(),
                time,
                outcome,
            };
            if package.build_failed {
                let output = package.build_output.text();
                let note = knock_on_note(knock_on.get(name.as_str()).map_or(&[], Vec::as_slice));
                suite.cases.push(case(
                    "build",
                    0.0,
                    Outcome::Error {
                        message: compiler_error(&output).unwrap_or_else(|| "build failed".into()),
                        kind: "build".to_string(),
                        body: output + &note,
                    },
                ));
            }
            let mut any_failed = package.build_failed;
            for test_name in &package.order {
                let test = &package.tests[test_name];
                let outcome = match test.status.as_str() {
                    "fail" => {
                        any_failed = true;
                        let why = test.output.why();
                        // A parent fails with its subtests, and its own output
                        // is then often only its === RUN and --- FAIL lines.
                        let message = if why.says_why() {
                            None
                        } else {
                            subtest_failure(package, test_name)
                        };
                        Outcome::Failed {
                            message: message.unwrap_or_else(|| why.failure().to_string()),
                            body: test.output.text(),
                        }
                    }
                    "skip" => Outcome::Skipped {
                        message: skip_message(&test.output.text()),
                    },
                    "pass" => Outcome::Passed,
                    _ => {
                        any_failed = true;
                        Outcome::Error {
                            message: unfinished_message(package, test),
                            kind: String::new(),
                            body: test.output.text(),
                        }
                    }
                };
                suite.cases.push(case(test_name, test.elapsed, outcome));
            }
            // A package that fails without a failing test (a panic in TestMain
            // or init, a timeout) must still show up as red somewhere.
            if package.status == "fail" && !any_failed {
                let message = if package.broken_by.is_empty() {
                    let panic = &package.output.why().panic;
                    if panic.is_empty() {
                        "package failed"
                    } else {
                        panic
                    }
                    .to_string()
                } else {
                    // The package that does not compile reported no build of
                    // its own to fold this one into.
                    format!(
                        "build failed: imports {}, which does not compile",
                        package.broken_by
                    )
                };
                suite.cases.push(case(
                    "package",
                    0.0,
                    Outcome::Error {
                        message,
                        kind: "package".to_string(),
                        body: package.output.text(),
                    },
                ));
            }
            // [no test files], or nothing matched: nothing to report.
            if !suite.cases.is_empty() {
                report.suites.push(suite);
            }
        }
        report
    }

    /// The package that does not compile and kept `package` from building,
    /// when `package` ran no tests of its own and that package reported its
    /// build.
    fn broken_by(&self, package: &Package) -> Option<&str> {
        let (name, broken) = self.packages.get_key_value(&package.broken_by)?;
        (broken.build_failed && package.order.is_empty()).then_some(name.as_str())
    }
}

impl Package {
    fn event(&mut self, name: &str, event: Event) -> Option<String> {
        match event.action.as_str() {
            "output" => {
                if is_cached_result(&event.output) {
                    self.cached = true;
                }
                self.output.write(&event.output);
                return Some(event.output);
            }
            "build-output" => {
                self.build_output.write(&event.output);
                return Some(event.output);
            }
            "build-fail" => {
                self.build_failed = true;
                self.status = "fail".to_string();
            }
            "pass" | "fail" | "skip" => {
                self.status = event.action;
                self.elapsed = event.elapsed;
                let broken = first_word(&event.failed_build);
                if !broken.is_empty() && broken != name {
                    self.broken_by = broken.to_string();
                }
            }
            _ => {}
        }
        None
    }
}

/// The text before the first space: a package's import path, without the
/// test variant go test appends to it ("example.com/app/a [example.com/app/a.test]").
fn first_word(s: &str) -> &str {
    s.split(' ').next().unwrap_or_default()
}

/// Whether a package's output line is go test's summary of a result replayed
/// from the cache: "ok  \tpkg\t(cached)", possibly followed by coverage.
/// test2json has no field for it.
fn is_cached_result(line: &str) -> bool {
    let fields: Vec<&str> = line.split_whitespace().take(3).collect();
    fields.len() == 3 && fields[0] == "ok" && fields[2] == "(cached)"
}

/// The first error in go build output, past the "# pkg" header each package's
/// errors start with.
fn compiler_error(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .map(clip)
}

/// Ends a build failure's output with the packages it kept from building.
fn knock_on_note(packages: &[&str]) -> String {
    const LISTED: usize = 20;
    let note = match packages.len() {
        0 => return String::new(),
        1 => "\n1 other package could not be built because of this: ".to_string(),
        n => format!("\n{n} other packages could not be built because of this: "),
    };
    if packages.len() > LISTED {
        return format!(
            "{note}{} and {} more\n",
            packages[..LISTED].join(", "),
            packages.len() - LISTED
        );
    }
    format!("{note}{}\n", packages.join(", "))
}

/// Why the first failed subtest of `parent` failed, named relative to it:
/// "case: file.go:NN: ...". `None` when no failed subtest's output says.
fn subtest_failure(package: &Package, parent: &str) -> Option<String> {
    let prefix = format!("{parent}/");
    package.order.iter().find_map(|name| {
        let sub = name.strip_prefix(&prefix)?;
        let test = &package.tests[name];
        let why = test.output.why();
        (test.status == "fail" && why.says_why())
            .then(|| clip(&format!("{sub}: {}", why.failure())))
    })
}

/// Why a test never reported a result: the test binary stopped while it ran.
/// A panic or a timeout says where it stopped, in the test's own output when
/// go test attributed it there, else in the package's or another test's; a
/// binary that exited (os.Exit, log.Fatal) or was killed leaves only the
/// test's last line to go on.
fn unfinished_message(package: &Package, test: &Test) -> String {
    let why = test.output.why();
    if !why.panic.is_empty() {
        return why.panic.clone();
    }
    let panic = &package.output.why().panic;
    if !panic.is_empty() {
        return clip(&format!("no result reported: {panic}"));
    }
    for name in &package.order {
        let panic = &package.tests[name].output.why().panic;
        if !panic.is_empty() {
            return clip(&format!("no result reported: {name}: {panic}"));
        }
    }
    if !why.last.is_empty() {
        return clip(&format!(
            "no result reported: the test binary exited while this test ran; its last line was: {}",
            why.last
        ));
    }
    "no result reported: the test binary exited while this test ran".to_string()
}

/// The reason given to t.Skip. go test -json streams a test's output, so the
/// reason is the line before the last "--- SKIP" marker; go test without -v
/// prints it after the marker, which is read first. Without either, the
/// marker line itself.
fn skip_message(output: &str) -> String {
    let lines: Vec<&str> = output.split('\n').map(str::trim).collect();
    let Some(last) = lines.iter().rposition(|line| line.starts_with("--- SKIP")) else {
        return String::new();
    };
    let reason =
        |line: &&&str| !line.is_empty() && !line.starts_with("=== ") && !line.starts_with("--- ");
    let after = lines[last + 1..].iter().find(reason);
    clip(
        after
            .or_else(|| lines[..last].iter().rfind(reason))
            .unwrap_or(&lines[last]),
    )
}

/// Shortens a message to about 300 bytes.
fn clip(s: &str) -> String {
    if s.len() <= 300 {
        return s.to_string();
    }
    format!("{}…", &s[..floor_char_boundary(s, 300)])
}

fn floor_char_boundary(s: &str, mut at: usize) -> usize {
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Keeps the first [`MAX_TEST_OUTPUT`] bytes and remembers that more followed,
/// so a build that writes megabytes cannot bloat the report.
#[derive(Debug, Default)]
struct CappedBuffer {
    text: String,
    truncated: bool,
}

impl CappedBuffer {
    fn write(&mut self, s: &str) {
        let room = MAX_TEST_OUTPUT.saturating_sub(self.text.len());
        if s.len() > room {
            self.truncated = true;
        }
        self.text
            .push_str(&s[..floor_char_boundary(s, room.min(s.len()))]);
    }

    fn text(&self) -> String {
        if self.truncated {
            return format!("{}{TRUNCATED_MARKER}", self.text);
        }
        self.text.clone()
    }
}

/// A test's output, kept for its case: the middle cut out when it is too
/// long. The lines that say why the test failed are noted as they go by, so a
/// cut cannot lose them.
#[derive(Debug, Default)]
struct TestOutput {
    /// A line not ended yet.
    partial: String,
    body: HeadTail,
    why: FailureLines,
}

impl TestOutput {
    fn write(&mut self, s: &str) {
        let mut s = std::mem::take(&mut self.partial) + s;
        while let Some(i) = s.find('\n') {
            let rest = s.split_off(i + 1);
            self.line(&s);
            s = rest;
        }
        self.partial = s;
    }

    fn line(&mut self, line: &str) {
        self.why.line(line.trim_end_matches('\n'));
        self.body.write(line);
    }

    /// Takes in a last line without a newline: the stream has ended.
    fn finish(&mut self) {
        let partial = std::mem::take(&mut self.partial);
        if !partial.is_empty() {
            self.line(&partial);
        }
        self.why.end();
    }

    fn text(&self) -> String {
        self.body.text()
    }

    /// What the output said about why the test failed.
    fn why(&self) -> &FailureLines {
        &self.why
    }
}

/// Keeps the first [`OUTPUT_HEAD`] bytes of what is written to it and as much
/// of the end as fits in the rest of [`MAX_TEST_OUTPUT`], cutting the middle
/// out with a marker that says how much went.
#[derive(Debug, Default)]
struct HeadTail {
    head: String,
    tail: Vec<u8>,
    written: usize,
}

impl HeadTail {
    fn write(&mut self, mut s: &str) {
        self.written += s.len();
        let room = OUTPUT_HEAD - self.head.len();
        if room > 0 && self.tail.is_empty() {
            let n = floor_char_boundary(s, room.min(s.len()));
            self.head.push_str(&s[..n]);
            s = &s[n..];
        }
        self.tail.extend_from_slice(s.as_bytes());
        // Drop the front of the tail now and then rather than on every write.
        if self.tail.len() > 2 * TAIL_SIZE {
            self.tail.drain(..self.tail.len() - TAIL_SIZE);
        }
    }

    fn text(&self) -> String {
        if self.written <= MAX_TEST_OUTPUT {
            return format!("{}{}", self.head, String::from_utf8_lossy(&self.tail));
        }
        // End the head and start the tail on whole lines where there are any,
        // and on whole characters regardless.
        let head = match self.head.rfind('\n') {
            Some(i) if i > 0 => &self.head[..=i],
            _ => &self.head,
        };
        let mut tail = &self.tail[self.tail.len() - TAIL_SIZE..];
        match tail.iter().position(|&b| b == b'\n') {
            Some(i) if i < tail.len() - 1 => tail = &tail[i + 1..],
            _ => {
                while tail.first().is_some_and(|&b| b & 0xc0 == 0x80) {
                    tail = &tail[1..];
                }
            }
        }
        let cut = self.written - head.len() - tail.len();
        format!(
            "{head}… [truncated: {cut} bytes]\n{}",
            String::from_utf8_lossy(tail)
        )
    }
}

/// Notes, as a test's output goes by, the lines that can say why it failed.
/// Go's output does not tell t.Log from t.Error, so this goes by the format of
/// each line, and prefers what cannot be a log line: an assertion testify
/// reported, then a panic, then the testing package's first "file.go:NN: text"
/// line. Each is the first of its kind, because when a test reports several
/// failures the first one usually caused the rest.
#[derive(Debug, Default)]
struct FailureLines {
    /// "file.go:NN: what testify said".
    assertion: String,
    /// The first "panic: ..." or "fatal error: ..." line.
    panic: String,
    /// The first "file.go:NN: text" line.
    reported: String,
    /// The first other line that is not a JSON log.
    other: String,
    /// The last line, for a test that never finished.
    last: String,

    /// The bare "file.go:NN:" line just before, testify's.
    header: String,
    block: Option<TestifyBlock>,
}

impl FailureLines {
    fn line(&mut self, line: &str) {
        if let Some(block) = &mut self.block {
            if is_testify_line(line) {
                block.add(line);
                return;
            }
            self.close_block();
        }
        let s = line.trim();
        if s.is_empty() || s.starts_with("=== ") || s.starts_with("--- ") {
            return;
        }
        if s.starts_with("Error Trace:") && is_testify_line(line) {
            let mut block = TestifyBlock {
                location: std::mem::take(&mut self.header),
                ..Default::default()
            };
            block.add(line);
            self.block = Some(block);
            return;
        }
        if let Some(location) = bare_report(line) {
            self.header = location.to_string();
            return;
        }
        self.header.clear();
        self.last = clip(s);
        let first = |kept: &mut String| {
            if kept.is_empty() {
                *kept = clip(s);
            }
        };
        if s.starts_with("panic: ") || s.starts_with("fatal error: ") {
            first(&mut self.panic);
        } else if is_reported_line(line) {
            first(&mut self.reported);
        } else if !s.starts_with('{') {
            first(&mut self.other);
        }
    }

    fn close_block(&mut self) {
        let Some(block) = self.block.take() else {
            return;
        };
        self.header.clear();
        if !self.assertion.is_empty() || block.error_text.is_empty() {
            return;
        }
        let mut message = block.error_text.join(" ");
        if !block.messages.is_empty() {
            message = format!("{}: {message}", block.messages.join(" "));
        }
        if !block.location.is_empty() {
            message = format!("{}: {message}", block.location);
        }
        self.assertion = clip(&message);
    }

    fn end(&mut self) {
        self.close_block();
    }

    /// Whether the output had a line that says why the test failed, rather
    /// than only log lines.
    fn says_why(&self) -> bool {
        !self.assertion.is_empty() || !self.panic.is_empty() || !self.reported.is_empty()
    }

    /// The message for a failed test.
    fn failure(&self) -> &str {
        [&self.assertion, &self.panic, &self.reported, &self.other]
            .into_iter()
            .find(|s| !s.is_empty())
            .map_or("test failed", String::as_str)
    }
}

/// Splits the testing package's "    file.go:NN:" prefix off an indented line:
/// the position and the rest of the line, after its colon.
fn go_position(line: &str) -> Option<(&str, &str)> {
    let s = line.trim_start();
    if s.len() == line.len() {
        return None;
    }
    let colon = s.find(':')?;
    let file = s[..colon].strip_suffix(".go")?;
    let file_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-');
    if file.is_empty() || !file.chars().all(file_char) {
        return None;
    }
    let after = &s[colon + 1..];
    let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let rest = after[digits..].strip_prefix(':')?;
    (digits > 0).then(|| (&s[..colon + 1 + digits], rest))
}

/// The testing package's own report of t.Error, t.Log and the like:
/// "file.go:NN: text", indented under the test.
fn is_reported_line(line: &str) -> bool {
    go_position(line).is_some_and(|(_, rest)| {
        rest.strip_prefix(' ')
            .and_then(|r| r.chars().next())
            .is_some_and(|c| !c.is_whitespace())
    })
}

/// The same with no text, which is how testify starts the block it reports
/// a failed assertion in; the block follows on its own lines.
fn bare_report(line: &str) -> Option<&str> {
    go_position(line).and_then(|(location, rest)| rest.trim().is_empty().then_some(location))
}

/// Whether `line` is a line of a testify block: indented with spaces, then a
/// tab.
fn is_testify_line(line: &str) -> bool {
    line.trim_start_matches(' ').starts_with('\t')
}

/// The block testify reports a failed assertion in, read as it goes by. Each
/// line after the first is indented with spaces and then a tab, and its label
/// and value are separated by a tab:
///
/// ```text
/// foo_test.go:42:
///     Error Trace:  /src/foo_test.go:42
///     Error:        Not equal:
///                   expected: 1
///                   actual  : 2
///                   (blank, then the diff)
///     Test:         TestFoo
///     Messages:     what the test said
/// ```
#[derive(Debug, Default)]
struct TestifyBlock {
    /// "foo_test.go:42".
    location: String,
    /// The field being read.
    label: String,
    error_text: Vec<String>,
    /// The error's text ended at a blank line, before a diff.
    error_done: bool,
    messages: Vec<String>,
}

impl TestifyBlock {
    fn add(&mut self, line: &str) {
        let rest = line.trim_start_matches(' ');
        let rest = rest.strip_prefix('\t').unwrap_or(rest);
        let (label, value) = rest.split_once('\t').unwrap_or(("", rest));
        let label = label.trim();
        if !label.is_empty() {
            self.label = label.strip_suffix(':').unwrap_or(label).to_string();
        }
        let value = value.trim();
        match self.label.as_str() {
            "Error Trace" if self.location.is_empty() && !value.is_empty() => {
                self.location = value.rsplit('/').next().unwrap_or(value).to_string();
            }
            // The error's text runs to a blank line, before a diff.
            "Error" if !self.error_done => {
                if !value.is_empty() {
                    self.error_text.push(value.to_string());
                } else if !self.error_text.is_empty() {
                    self.error_done = true;
                }
            }
            "Messages" if !value.is_empty() => self.messages.push(value.to_string()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PKG_A: &str = "example.com/app/a";
    const PKG_B: &str = "example.com/app/b";

    /// Feeds a stream to a converter, and returns the report and what it
    /// passed through.
    fn feed(stream: &str) -> (Testsuites, String) {
        let mut converter = GoConverter::default();
        let mut out = String::new();
        for line in stream.lines() {
            out.extend(converter.line(line));
        }
        (converter.report("svc"), out)
    }

    /// Every output event's text plus every line that is not an event:
    /// exactly what `go test -v` would have printed.
    fn expected_passthrough(stream: &str) -> String {
        let mut out = String::new();
        for line in stream.lines() {
            match serde_json::from_str::<Event>(line) {
                Ok(event) if !event.action.is_empty() => {
                    if event.action == "output" || event.action == "build-output" {
                        out.push_str(&event.output);
                    }
                }
                _ => out.push_str(&format!("{line}\n")),
            }
        }
        out
    }

    /// Feeds a stream, checks what passed through, and returns the report.
    fn replay(stream: &str) -> Testsuites {
        let (report, out) = feed(stream);
        assert_eq!(out, expected_passthrough(stream));
        report
    }

    fn ev(action: &str, package: &str, test: &str, elapsed: f64, output: &str) -> String {
        let mut event = serde_json::json!({
            "Time": "2026-01-02T03:04:05Z",
            "Action": action,
            "Package": package,
        });
        if !test.is_empty() {
            event["Test"] = test.into();
        }
        if elapsed != 0.0 {
            event["Elapsed"] = elapsed.into();
        }
        if !output.is_empty() {
            event["Output"] = output.into();
        }
        format!("{event}\n")
    }

    fn find<'a>(report: &'a Testsuites, suite: &str, name: &str) -> &'a Testcase {
        report
            .suites
            .iter()
            .filter(|s| s.name == suite)
            .flat_map(|s| &s.cases)
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("case {suite}/{name} not in the report: {report:#?}"))
    }

    fn failure(case: &Testcase) -> (&str, &str) {
        match &case.outcome {
            Outcome::Failed { message, body } => (message, body),
            other => panic!("{} is not a failure: {other:?}", case.name),
        }
    }

    fn error(case: &Testcase) -> (&str, &str, &str) {
        match &case.outcome {
            Outcome::Error {
                message,
                kind,
                body,
            } => (message, kind, body),
            other => panic!("{} is not an error: {other:?}", case.name),
        }
    }

    #[test]
    fn a_passing_test() {
        let stream = ev("start", PKG_A, "", 0.0, "")
            + &ev("run", PKG_A, "TestOK", 0.0, "")
            + &ev("output", PKG_A, "TestOK", 0.0, "=== RUN   TestOK\n")
            + &ev("output", PKG_A, "TestOK", 0.0, "--- PASS: TestOK (0.01s)\n")
            + &ev("pass", PKG_A, "TestOK", 0.01, "")
            + &ev("output", PKG_A, "", 0.0, "PASS\n")
            + &ev(
                "output",
                PKG_A,
                "",
                0.0,
                "ok  \texample.com/app/a\t0.020s\n",
            )
            + &ev("pass", PKG_A, "", 0.02, "");
        let report = replay(&stream);
        assert_eq!(report.name, "svc");
        assert_eq!(report.counts().tests, 1);
        assert_eq!(report.suites[0].name, PKG_A);
        assert_eq!(report.suites[0].time, 0.02);
        let case = find(&report, PKG_A, "TestOK");
        assert_eq!(
            (case.classname.as_str(), case.time, &case.outcome),
            (PKG_A, 0.01, &Outcome::Passed)
        );
    }

    #[test]
    fn a_skipped_test_gives_its_reason() {
        // As go test -json streams it, the reason first.
        let stream = ev("run", PKG_A, "TestSkip", 0.0, "")
            + &ev("output", PKG_A, "TestSkip", 0.0, "=== RUN   TestSkip\n")
            + &ev(
                "output",
                PKG_A,
                "TestSkip",
                0.0,
                "    skip_test.go:8: needs docker\n",
            )
            + &ev(
                "output",
                PKG_A,
                "TestSkip",
                0.0,
                "--- SKIP: TestSkip (0.00s)\n",
            )
            + &ev("skip", PKG_A, "TestSkip", 0.0, "")
            + &ev("run", PKG_A, "TestBare", 0.0, "")
            + &ev("output", PKG_A, "TestBare", 0.0, "=== RUN   TestBare\n")
            + &ev(
                "output",
                PKG_A,
                "TestBare",
                0.0,
                "--- SKIP: TestBare (0.00s)\n",
            )
            + &ev("skip", PKG_A, "TestBare", 0.0, "")
            + &ev("pass", PKG_A, "", 0.01, "");
        let report = replay(&stream);
        let skipped = |message: &str| Outcome::Skipped {
            message: message.to_string(),
        };
        assert_eq!(
            find(&report, PKG_A, "TestSkip").outcome,
            skipped("skip_test.go:8: needs docker")
        );
        assert_eq!(
            find(&report, PKG_A, "TestBare").outcome,
            skipped("--- SKIP: TestBare (0.00s)")
        );

        // As go test without -v prints it, after the marker.
        let stream = ev("run", PKG_A, "TestSkip", 0.0, "")
            + &ev("output", PKG_A, "TestSkip", 0.0, "=== RUN   TestSkip\n")
            + &ev(
                "output",
                PKG_A,
                "TestSkip",
                0.0,
                "--- SKIP: TestSkip (0.00s)\n",
            )
            + &ev(
                "output",
                PKG_A,
                "TestSkip",
                0.0,
                "    skip_test.go:8: needs docker\n",
            )
            + &ev("skip", PKG_A, "TestSkip", 0.0, "")
            + &ev("pass", PKG_A, "", 0.01, "");
        let report = replay(&stream);
        assert_eq!(
            find(&report, PKG_A, "TestSkip").outcome,
            Outcome::Skipped {
                message: "skip_test.go:8: needs docker".to_string()
            }
        );
    }

    #[test]
    fn packages_without_tests_and_other_lines_pass_through() {
        let stream = "?   \texample.com/app/empty\t[no test files]\n".to_string()
            + &ev(
                "output",
                PKG_A,
                "",
                0.0,
                "ok  \texample.com/app/a\t0.010s\n",
            )
            + &ev("pass", PKG_A, "", 0.01, "");
        let report = replay(&stream);
        assert!(report.suites.is_empty(), "{report:#?}");
    }

    #[test]
    fn interleaved_packages_keep_their_order() {
        // In the order they started: not by name, nor by when they finished.
        let stream = ev("start", PKG_B, "", 0.0, "")
            + &ev("start", PKG_A, "", 0.0, "")
            + &ev("run", PKG_B, "TestB2", 0.0, "")
            + &ev("run", PKG_A, "TestA", 0.0, "")
            + &ev("run", PKG_B, "TestB1", 0.0, "")
            + &ev("pass", PKG_A, "TestA", 0.002, "")
            + &ev("pass", PKG_A, "", 0.009, "")
            + &ev("pass", PKG_B, "TestB1", 0.001, "")
            + &ev("pass", PKG_B, "TestB2", 0.001, "")
            + &ev("pass", PKG_B, "", 0.005, "");
        let report = replay(&stream);
        let suites: Vec<_> = report
            .suites
            .iter()
            .map(|s| {
                let cases: Vec<_> = s.cases.iter().map(|c| c.name.as_str()).collect();
                (s.name.as_str(), s.time, cases)
            })
            .collect();
        assert_eq!(
            suites,
            [
                (PKG_B, 0.005, vec!["TestB2", "TestB1"]),
                (PKG_A, 0.009, vec!["TestA"]),
            ]
        );
    }

    #[test]
    fn a_build_failure_is_an_error() {
        // What go test -json writes: build events name the package being
        // built as ImportPath, its test variant suffixed, and no Package.
        let stream = r##"{"ImportPath":"example.com/app/a [example.com/app/a.test]","Action":"build-output","Output":"# example.com/app/a [example.com/app/a.test]\n"}
{"ImportPath":"example.com/app/a [example.com/app/a.test]","Action":"build-output","Output":"a/a_test.go:6:6: undefined: nope\n"}
{"ImportPath":"example.com/app/a [example.com/app/a.test]","Action":"build-fail"}
{"Time":"2026-10-20T15:49:24.310756+02:00","Action":"output","Package":"example.com/app/a","Output":"FAIL\texample.com/app/a [build failed]\n"}
{"Time":"2026-10-20T15:49:24.310762+02:00","Action":"fail","Package":"example.com/app/a","Elapsed":0,"FailedBuild":"example.com/app/a [example.com/app/a.test]"}
"##;
        let report = replay(stream);
        assert_eq!(report.suites.len(), 1);
        assert_eq!(report.counts().errors, 1);
        let (message, kind, body) = error(find(&report, PKG_A, "build"));
        assert_eq!(
            (message, kind),
            ("a/a_test.go:6:6: undefined: nope", "build")
        );
        assert!(body.contains("undefined: nope"));
    }

    #[test]
    fn packages_a_broken_build_stopped_are_folded_into_it() {
        // The package that does not compile has no tests, and the one
        // importing it is reported before it.
        let stream = r##"{"ImportPath":"example.com/app/lib","Action":"build-output","Output":"# example.com/app/lib\n"}
{"ImportPath":"example.com/app/lib","Action":"build-output","Output":"lib/lib.go:3:23: undefined: nope\n"}
{"ImportPath":"example.com/app/lib","Action":"build-fail"}
{"Action":"start","Package":"example.com/app/b"}
{"Action":"output","Package":"example.com/app/b","Output":"FAIL\texample.com/app/b [build failed]\n"}
{"Action":"fail","Package":"example.com/app/b","Elapsed":0,"FailedBuild":"example.com/app/lib"}
{"Action":"start","Package":"example.com/app/lib"}
{"Action":"output","Package":"example.com/app/lib","Output":"FAIL\texample.com/app/lib [build failed]\n"}
{"Action":"fail","Package":"example.com/app/lib","Elapsed":0,"FailedBuild":"example.com/app/lib"}
"##;
        let report = replay(stream);
        assert_eq!(report.suites.len(), 1);
        assert_eq!(report.counts().tests, 1);
        let (message, _, body) = error(find(&report, "example.com/app/lib", "build"));
        assert_eq!(message, "lib/lib.go:3:23: undefined: nope");
        assert!(
            body.contains("1 other package could not be built because of this: example.com/app/b"),
            "{body}"
        );
    }

    #[test]
    fn a_package_whose_broken_import_reported_no_build_is_an_error() {
        // Nothing to fold it into: the broken package was not built here.
        let stream = r##"{"Action":"start","Package":"example.com/app/b"}
{"Action":"fail","Package":"example.com/app/b","Elapsed":0,"FailedBuild":"example.com/app/gone [example.com/app/gone.test]"}
"##;
        let report = replay(stream);
        assert_eq!(
            error(find(&report, PKG_B, "package")).0,
            "build failed: imports example.com/app/gone, which does not compile"
        );
    }

    #[test]
    fn a_package_failing_without_a_failing_test_is_an_error() {
        let stream = ev("run", PKG_A, "TestOK", 0.0, "")
            + &ev("pass", PKG_A, "TestOK", 0.001, "")
            + &ev("output", PKG_A, "", 0.0, "panic: boom in TestMain\n")
            + &ev("fail", PKG_A, "", 0.01, "");
        let report = replay(&stream);
        assert_eq!(report.counts().tests, 2);
        let (message, kind, body) = error(find(&report, PKG_A, "package"));
        assert_eq!((message, kind), ("panic: boom in TestMain", "package"));
        assert!(body.contains("boom in TestMain"));
    }

    #[test]
    fn packages_replayed_from_the_cache_are_marked() {
        let stream = ev("run", PKG_A, "TestSlow", 0.0, "")
            + &ev("pass", PKG_A, "TestSlow", 0.3, "")
            + &ev(
                "output",
                PKG_A,
                "",
                0.0,
                "ok  \texample.com/app/a\t(cached)\tcoverage: 50.0% of statements\n",
            )
            + &ev("pass", PKG_A, "", 0.0, "")
            + &ev("run", PKG_B, "TestFresh", 0.0, "")
            + &ev("pass", PKG_B, "TestFresh", 0.1, "")
            + &ev(
                "output",
                PKG_B,
                "",
                0.0,
                "ok  \texample.com/app/b\t0.105s\n",
            )
            + &ev("pass", PKG_B, "", 0.105, "");
        let report = replay(&stream);
        let cached = vec![(CACHED_PROPERTY.to_string(), "true".to_string())];
        assert_eq!(report.suites[0].properties, cached);
        assert!(report.suites[1].properties.is_empty());
        assert_eq!(find(&report, PKG_A, "TestSlow").time, 0.3);
    }

    #[test]
    fn subtests_say_why_their_parents_failed() {
        let run = |test: &str| {
            ev("run", PKG_A, test, 0.0, "")
                + &ev("output", PKG_A, test, 0.0, &format!("=== RUN   {test}\n"))
        };
        let stream = run("TestA")
            // A passing subtest's log line says nothing of why its parent failed.
            + &run("TestA/ok")
            + &ev("output", PKG_A, "TestA/ok", 0.0, "    a_test.go:5: note\n")
            + &ev("pass", PKG_A, "TestA/ok", 0.001, "")
            + &run("TestA/b")
            + &run("TestA/b/c")
            + &ev("output", PKG_A, "TestA/b/c", 0.0, "    a_test.go:9: want 1, got 2\n")
            + &ev("output", PKG_A, "TestA/b/c", 0.0, "        --- FAIL: TestA/b/c (0.00s)\n")
            + &ev("fail", PKG_A, "TestA/b/c", 0.001, "")
            + &ev("output", PKG_A, "TestA/b", 0.0, "    --- FAIL: TestA/b (0.00s)\n")
            + &ev("fail", PKG_A, "TestA/b", 0.001, "")
            + &run("TestA/d")
            + &ev("output", PKG_A, "TestA/d", 0.0, "    a_test.go:20: also wrong\n")
            + &ev("fail", PKG_A, "TestA/d", 0.001, "")
            + &ev("output", PKG_A, "TestA", 0.0, "--- FAIL: TestA (0.00s)\n")
            + &ev("fail", PKG_A, "TestA", 0.002, "")
            // A parent that reports a failure of its own keeps it.
            + &run("TestE")
            + &run("TestE/f")
            + &ev("output", PKG_A, "TestE/f", 0.0, "    e_test.go:5: sub\n")
            + &ev("fail", PKG_A, "TestE/f", 0.001, "")
            + &ev("output", PKG_A, "TestE", 0.0, "    e_test.go:9: parent\n")
            + &ev("fail", PKG_A, "TestE", 0.002, "")
            + &ev("fail", PKG_A, "", 0.003, "");
        let report = replay(&stream);
        for (name, want) in [
            ("TestA", "b/c: a_test.go:9: want 1, got 2"),
            ("TestA/b", "c: a_test.go:9: want 1, got 2"),
            ("TestA/b/c", "a_test.go:9: want 1, got 2"),
            ("TestA/d", "a_test.go:20: also wrong"),
            ("TestE", "e_test.go:9: parent"),
        ] {
            assert_eq!(failure(find(&report, PKG_A, name)).0, want, "{name}");
        }
    }

    #[test]
    fn unfinished_tests_are_errors_that_say_where_the_binary_stopped() {
        // Go attributes a timeout's panic to the test that was running.
        let timeout = ev("run", PKG_A, "TestQuick", 0.0, "")
            + &ev("pass", PKG_A, "TestQuick", 0.001, "")
            + &ev("run", PKG_A, "TestHangs", 0.0, "")
            + &ev(
                "output",
                PKG_A,
                "TestHangs",
                0.0,
                "    t_test.go:4: waiting on db\n",
            )
            + &ev(
                "output",
                PKG_A,
                "TestHangs",
                0.0,
                "panic: test timed out after 2s\n",
            )
            + &ev("output", PKG_A, "TestHangs", 0.0, "\trunning tests:\n")
            + &ev("fail", PKG_A, "", 2.43, "");
        let another = ev("run", PKG_A, "TestOne", 0.0, "")
            + &ev("output", PKG_A, "TestOne", 0.0, "=== RUN   TestOne\n")
            + &ev("run", PKG_A, "TestTwo", 0.0, "")
            + &ev(
                "output",
                PKG_A,
                "TestTwo",
                0.0,
                "panic: assignment to entry in nil map\n",
            )
            + &ev("fail", PKG_A, "", 0.4, "");
        // os.Exit or log.Fatal in a test, or the binary killed: nothing says
        // why but what the test printed last.
        let exit = ev("run", PKG_A, "TestExits", 0.0, "")
            + &ev("output", PKG_A, "TestExits", 0.0, "=== RUN   TestExits\n")
            + &ev(
                "output",
                PKG_A,
                "TestExits",
                0.0,
                "2026/10/20 18:00:00 cannot reach the database\n",
            )
            + &ev("fail", PKG_A, "", 0.197, "");
        let in_package = ev("run", PKG_A, "TestHang", 0.0, "")
            + &ev("output", PKG_A, "", 0.0, "panic: test timed out after 1s\n")
            + &ev("fail", PKG_A, "", 1.0, "");
        // The unfinished tests are the package's errors: it gets none of its own.
        for (stream, test, want, errors) in [
            (&timeout, "TestHangs", "panic: test timed out after 2s", 1),
            (
                &another,
                "TestOne",
                "no result reported: TestTwo: panic: assignment to entry in nil map",
                2,
            ),
            (
                &another,
                "TestTwo",
                "panic: assignment to entry in nil map",
                2,
            ),
            (
                &exit,
                "TestExits",
                "no result reported: the test binary exited while this test ran; its last line was: 2026/10/20 18:00:00 cannot reach the database",
                1,
            ),
            (
                &in_package,
                "TestHang",
                "no result reported: panic: test timed out after 1s",
                1,
            ),
        ] {
            let report = replay(stream);
            assert_eq!(error(find(&report, PKG_A, test)).0, want);
            assert_eq!(report.counts().errors, errors, "{test}");
        }
    }

    /// The case of one failing test with the given output lines.
    fn failed_with(lines: &[&str]) -> Testcase {
        let mut stream = ev("run", PKG_A, "TestX", 0.0, "")
            + &ev("output", PKG_A, "TestX", 0.0, "=== RUN   TestX\n");
        for line in lines {
            stream += &ev("output", PKG_A, "TestX", 0.0, &format!("{line}\n"));
        }
        stream += &(ev("output", PKG_A, "TestX", 0.0, "--- FAIL: TestX (0.00s)\n")
            + &ev("fail", PKG_A, "TestX", 0.001, "")
            + &ev("fail", PKG_A, "", 0.002, ""));
        find(&replay(&stream), PKG_A, "TestX").clone()
    }

    #[test]
    fn the_failure_message_is_the_line_that_says_why() {
        // What testify writes for a failed assert.Equal and require.NoError.
        let testify = [
            "    pets_test.go:13: setting up",
            "    pets_test.go:16: ",
            "        \tError Trace:\t/workspace/pets/pets_test.go:16",
            "        \tError:      \tNot equal: ",
            "        \t            \texpected: map[string]int{\"a\":1}",
            "        \t            \tactual  : map[string]int{\"a\":2}",
            "        \t            \t",
            "        \t            \tDiff:",
            "        \t            \t--- Expected",
            "        \t            \t+++ Actual",
            "        \tTest:       \tTestX",
            "        \tMessages:   \tpets should match",
            "    pets_test.go:17: ",
            "        \tError Trace:\t/workspace/pets/pets_test.go:17",
            "        \tError:      \tReceived unexpected error:",
            "        \t            \tinternal: failed to upsert user: context deadline exceeded",
            "        \tTest:       \tTestX",
        ];
        let cases: [(&[&str], &str); 7] = [
            (
                &testify,
                r#"pets_test.go:16: pets should match: Not equal: expected: map[string]int{"a":1} actual  : map[string]int{"a":2}"#,
            ),
            (
                &testify[12..],
                "pets_test.go:17: Received unexpected error: internal: failed to upsert user: context deadline exceeded",
            ),
            (
                &[
                    r#"{"level":"info","service":"seeding","message":"seeding"}"#,
                    "    seed_test.go:30: want 3 algorithms, got 0",
                ],
                "seed_test.go:30: want 3 algorithms, got 0",
            ),
            // t.Errorf several times: the first is usually the cause of the rest.
            (
                &[
                    "    rent_test.go:290: a new rent: want FailedPrecondition, got <nil>",
                    "    rent_test.go:312: read arrangement: no rows in result set",
                ],
                "rent_test.go:290: a new rent: want FailedPrecondition, got <nil>",
            ),
            (
                &[
                    "    orders_test.go:12: creating order",
                    "panic: runtime error: invalid memory address or nil pointer dereference [recovered]",
                ],
                "panic: runtime error: invalid memory address or nil pointer dereference [recovered]",
            ),
            (
                &[r#"{"level":"error","message":"oops"}"#, "starting server"],
                "starting server",
            ),
            (&[], "test failed"),
        ];
        for (lines, want) in cases {
            assert_eq!(failure(&failed_with(lines)).0, want, "{lines:?}");
        }
    }

    #[test]
    fn long_output_keeps_both_ends_and_the_assertion_cut_from_it() {
        let mut lines: Vec<String> = (0..1000)
            .map(|i| format!("    loud_test.go:9: line {i:04} {}", "x".repeat(100)))
            .collect();
        lines.splice(
            300..300,
            [
                "    seed_test.go:44: ",
                "        \tError Trace:\t/workspace/seeding/seed_test.go:44",
                "        \tError:      \tShould be true",
                "        \tTest:       \tTestX",
            ]
            .map(String::from),
        );
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let case = failed_with(&lines);
        let (message, body) = failure(&case);
        assert!(body.len() <= MAX_TEST_OUTPUT, "{} bytes", body.len());
        assert!(body.starts_with("=== RUN   TestX\n    loud_test.go:9: line 0000 "));
        assert!(body.ends_with(&format!(
            "line 0999 {}\n--- FAIL: TestX (0.00s)\n",
            "x".repeat(100)
        )));
        // The marker says how much of the output it stands for, and the tail
        // starts on a whole line.
        let (head, rest) = body.split_once("… [truncated: ").unwrap();
        let (cut, tail) = rest.split_once(" bytes]\n").unwrap();
        let written = "=== RUN   TestX\n".len()
            + lines.iter().map(|l| l.len() + 1).sum::<usize>()
            + "--- FAIL: TestX (0.00s)\n".len();
        assert_eq!(
            cut.parse::<usize>().unwrap(),
            written - head.len() - tail.len()
        );
        assert!(head.ends_with('\n'));
        assert!(
            tail.starts_with("    loud_test.go:9: line "),
            "{}",
            &tail[..40]
        );
        assert!(
            !body.contains("Should be true"),
            "the assertion was not cut"
        );
        assert_eq!(message, "seed_test.go:44: Should be true");
    }
}
