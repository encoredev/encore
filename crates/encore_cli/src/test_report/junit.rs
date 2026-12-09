//! JUnit XML, for the runners that cannot write it themselves (go test).
//!
//! The shape is the platform's (`testreport.Testsuites` in buildsys's
//! wrappers), so a v2 app's report reads as a v1 app's did: suites of cases,
//! each case passed, failed, errored or skipped, and the counts recomputed
//! from the cases when written.

use std::io::{self, Write};

/// The property that marks a suite whose results the runner replayed from a
/// cache rather than ran (value `true`). The platform reads it by this name.
pub(crate) const CACHED_PROPERTY: &str = "cached";

/// A report: the `<testsuites>` root.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Testsuites {
    pub name: String,
    pub suites: Vec<Testsuite>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Testsuite {
    pub name: String,
    /// Seconds.
    pub time: f64,
    /// Name and value.
    pub properties: Vec<(String, String)>,
    pub cases: Vec<Testcase>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Testcase {
    pub name: String,
    pub classname: String,
    /// Seconds.
    pub time: f64,
    pub outcome: Outcome,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) enum Outcome {
    #[default]
    Passed,
    /// An assertion failed.
    Failed {
        message: String,
        body: String,
    },
    /// The test could not run or finish: a build failure, a panic, a timeout.
    Error {
        message: String,
        kind: String,
        body: String,
    },
    Skipped {
        message: String,
    },
}

/// Cases by outcome.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    pub tests: usize,
    pub failures: usize,
    pub errors: usize,
    pub skipped: usize,
}

impl Counts {
    fn of<'a>(cases: impl IntoIterator<Item = &'a Testcase>) -> Self {
        let mut counts = Self::default();
        for case in cases {
            counts.tests += 1;
            match case.outcome {
                Outcome::Passed => {}
                Outcome::Failed { .. } => counts.failures += 1,
                Outcome::Error { .. } => counts.errors += 1,
                Outcome::Skipped { .. } => counts.skipped += 1,
            }
        }
        counts
    }

    pub(super) fn attributes(self) -> String {
        format!(
            r#"tests="{}" failures="{}" errors="{}" skipped="{}""#,
            self.tests, self.failures, self.errors, self.skipped
        )
    }
}

impl Testsuites {
    pub fn counts(&self) -> Counts {
        Counts::of(self.suites.iter().flat_map(|s| &s.cases))
    }

    /// Writes the report as indented XML with a declaration.
    pub fn write(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(out, r#"<?xml version="1.0" encoding="UTF-8"?>"#)?;
        let time: f64 = self.suites.iter().map(|s| s.time).sum();
        writeln!(
            out,
            r#"<testsuites name="{}" {} time="{time}">"#,
            attr(&self.name),
            self.counts().attributes()
        )?;
        for suite in &self.suites {
            writeln!(
                out,
                r#"  <testsuite name="{}" {} time="{}">"#,
                attr(&suite.name),
                Counts::of(&suite.cases).attributes(),
                suite.time
            )?;
            if !suite.properties.is_empty() {
                writeln!(out, "    <properties>")?;
                for (name, value) in &suite.properties {
                    writeln!(
                        out,
                        r#"      <property name="{}" value="{}"></property>"#,
                        attr(name),
                        attr(value)
                    )?;
                }
                writeln!(out, "    </properties>")?;
            }
            for case in &suite.cases {
                write!(
                    out,
                    r#"    <testcase name="{}" classname="{}" time="{}""#,
                    attr(&case.name),
                    attr(&case.classname),
                    case.time
                )?;
                match &case.outcome {
                    Outcome::Passed => writeln!(out, "></testcase>")?,
                    Outcome::Failed { message, body } => writeln!(
                        out,
                        ">\n      <failure{}>{}</failure>\n    </testcase>",
                        optional_attr("message", message),
                        text(body)
                    )?,
                    Outcome::Error {
                        message,
                        kind,
                        body,
                    } => writeln!(
                        out,
                        ">\n      <error{}{}>{}</error>\n    </testcase>",
                        optional_attr("message", message),
                        optional_attr("type", kind),
                        text(body)
                    )?,
                    Outcome::Skipped { message } => writeln!(
                        out,
                        ">\n      <skipped{}></skipped>\n    </testcase>",
                        optional_attr("message", message)
                    )?,
                }
            }
            writeln!(out, "  </testsuite>")?;
        }
        writeln!(out, "</testsuites>")
    }
}

fn optional_attr(name: &str, value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    format!(r#" {name}="{}""#, attr(value))
}

/// Escapes an attribute value, its whitespace included, so a reader gets
/// back the newlines a message has.
pub(super) fn attr(s: &str) -> String {
    escape(s, true)
}

fn text(s: &str) -> String {
    escape(s, false)
}

/// Escapes XML's markup, and replaces what XML 1.0 cannot hold at all (most
/// control characters, such as a terminal's escape sequences) with U+FFFD,
/// as Go's encoding/xml does.
fn escape(s: &str, attribute: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            '\n' if attribute => out.push_str("&#xA;"),
            '\t' if attribute => out.push_str("&#x9;"),
            '\r' => out.push_str("&#xD;"),
            '\t' | '\n' => out.push(c),
            '\u{0}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_each_outcome_with_its_counts() {
        let case = |name: &str, outcome| Testcase {
            name: name.to_string(),
            classname: "example.com/app/a".to_string(),
            time: 0.25,
            outcome,
        };
        let report = Testsuites {
            name: "users".to_string(),
            suites: vec![
                Testsuite {
                    name: "example.com/app/a".to_string(),
                    time: 1.5,
                    properties: vec![(CACHED_PROPERTY.to_string(), "true".to_string())],
                    cases: vec![
                        case("TestOK", Outcome::Passed),
                        case(
                            "TestBad",
                            Outcome::Failed {
                                message: "a_test.go:3: want <1> & \"2\"\nreally".to_string(),
                                body: "\tgot <3>\r\n\u{1b}[31m".to_string(),
                            },
                        ),
                        case(
                            "build",
                            Outcome::Error {
                                message: "undefined: nope".to_string(),
                                kind: "build".to_string(),
                                body: String::new(),
                            },
                        ),
                        case(
                            "TestSkip",
                            Outcome::Skipped {
                                message: String::new(),
                            },
                        ),
                    ],
                },
                // The root's totals are every suite's.
                Testsuite {
                    name: "example.com/app/b".to_string(),
                    time: 0.5,
                    properties: vec![],
                    cases: vec![case("TestB", Outcome::Passed)],
                },
            ],
        };
        let mut out = Vec::new();
        report.write(&mut out).unwrap();
        let expected = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="users" tests="5" failures="1" errors="1" skipped="1" time="2">
  <testsuite name="example.com/app/a" tests="4" failures="1" errors="1" skipped="1" time="1.5">
    <properties>
      <property name="cached" value="true"></property>
    </properties>
    <testcase name="TestOK" classname="example.com/app/a" time="0.25"></testcase>
    <testcase name="TestBad" classname="example.com/app/a" time="0.25">
      <failure message="a_test.go:3: want &lt;1&gt; &amp; &quot;2&quot;&#xA;really">	got &lt;3&gt;&#xD;
�[31m</failure>
    </testcase>
    <testcase name="build" classname="example.com/app/a" time="0.25">
      <error message="undefined: nope" type="build"></error>
    </testcase>
    <testcase name="TestSkip" classname="example.com/app/a" time="0.25">
      <skipped></skipped>
    </testcase>
  </testsuite>
  <testsuite name="example.com/app/b" tests="1" failures="0" errors="0" skipped="0" time="0.5">
    <testcase name="TestB" classname="example.com/app/a" time="0.25"></testcase>
  </testsuite>
</testsuites>
"#;
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }
}
