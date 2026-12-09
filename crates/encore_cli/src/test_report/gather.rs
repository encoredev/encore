//! The reports a test script writes itself, found once it has run.
//!
//! A JavaScript service's tests are a `package.json` script, so its runner's
//! configuration decides which files it writes, and where. The script is told
//! its service's directory (`ENCORE_TEST_REPORT_DIR`, the variable Encore v1
//! set), and its reports are found there by v1's rules: JUnit in `.xml`
//! files, lcov in `lcov.info` and `.lcov` files, in the directory or one
//! directly below it (a reporter configured with a subdirectory, as v8
//! coverage is). The manifest names one file of each, so several are merged.

use std::ops::Range;
use std::path::{Path, PathBuf};

use super::{junit, lcov};

/// The service's JUnit report: the one file its script wrote, or `dest`,
/// merged from several. An XML file that is not JUnit, such as a Cobertura
/// coverage report, is passed over.
pub(super) fn junit_report(dir: &Path, dest: &Path, service: &str) -> Option<PathBuf> {
    let mut reports: Vec<(PathBuf, String, Vec<Suite>)> = files(dir, |name| name.ends_with(".xml"))
        .into_iter()
        .filter_map(|path| {
            let xml = String::from_utf8_lossy(&std::fs::read(&path).ok()?).into_owned();
            let suites = testsuites(&xml)?;
            Some((path, xml, suites))
        })
        .collect();
    if reports.len() <= 1 {
        return reports.pop().map(|(path, ..)| path);
    }
    // Each suite as its runner wrote it, under one root with their totals,
    // as the JUnit a runner writes itself has.
    let suites: Vec<(&str, &Suite)> = reports
        .iter()
        .flat_map(|(_, xml, suites)| suites.iter().map(move |s| (xml.as_str(), s)))
        .collect();
    let mut counts = junit::Counts::default();
    let mut time = 0.0;
    for (_, suite) in &suites {
        counts.tests += suite.counts.tests;
        counts.failures += suite.counts.failures;
        counts.errors += suite.counts.errors;
        counts.skipped += suite.counts.skipped;
        time += suite.time;
    }
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites name=\"{}\" {} time=\"{time}\">\n",
        junit::attr(service),
        counts.attributes()
    );
    for (xml, suite) in suites {
        out.push_str("  ");
        out.push_str(&xml[suite.span.clone()]);
        out.push('\n');
    }
    out.push_str("</testsuites>\n");
    write(dest, out.as_bytes())
}

/// A `<testsuite>` element of a JUnit report.
#[derive(Debug, PartialEq)]
struct Suite {
    /// Where it is in the report.
    span: Range<usize>,
    /// Its cases by outcome, counted from the cases rather than taken from
    /// its attributes, which a runner may leave out.
    counts: junit::Counts,
    /// Seconds: its `time`, else its cases' summed.
    time: f64,
}

/// The `<testsuite>` elements of a JUnit report, whose root is either
/// `<testsuites>` or a single `<testsuite>`, as runners differ. `None` when
/// `xml` is not a whole JUnit report.
fn testsuites(xml: &str) -> Option<Vec<Suite>> {
    use xmlparser::{ElementEnd, Token};
    /// Whose attributes are being read.
    #[derive(PartialEq)]
    enum Tag {
        Suite,
        Case,
        Other,
    }
    // The depth a suite starts at: 0 under a bare `<testsuite>` root, 1
    // under `<testsuites>`.
    let mut suite_depth = None;
    let mut depth = 0usize;
    let mut tag = Tag::Other;
    // The suite being read, with its own time and its cases' summed.
    let mut suite: Option<(Suite, Option<f64>, f64)> = None;
    // The depth of the case being read, and whether its outcome is counted.
    let mut case: Option<(usize, bool)> = None;
    let mut suites = Vec::new();
    for token in xmlparser::Tokenizer::from(xml) {
        match token.ok()? {
            Token::ElementStart { local, span, .. } => {
                let local = local.as_str();
                if depth == 0 {
                    suite_depth = Some(match local {
                        "testsuites" if suite_depth.is_none() => 1,
                        "testsuite" if suite_depth.is_none() => 0,
                        _ => return None,
                    });
                }
                tag = Tag::Other;
                if Some(depth) == suite_depth && local == "testsuite" {
                    let counts = junit::Counts::default();
                    let span = span.start()..span.start();
                    suite = Some((
                        Suite {
                            span,
                            counts,
                            time: 0.0,
                        },
                        None,
                        0.0,
                    ));
                    tag = Tag::Suite;
                } else if let Some((s, ..)) = suite.as_mut() {
                    match case.as_mut() {
                        None if local == "testcase" => {
                            s.counts.tests += 1;
                            case = Some((depth, false));
                            tag = Tag::Case;
                        }
                        Some((case_depth, counted)) if depth == *case_depth + 1 && !*counted => {
                            *counted = true;
                            match local {
                                "failure" => s.counts.failures += 1,
                                "error" => s.counts.errors += 1,
                                "skipped" => s.counts.skipped += 1,
                                _ => *counted = false,
                            }
                        }
                        _ => {}
                    }
                }
                depth += 1;
            }
            Token::Attribute { local, value, .. } if local.as_str() == "time" => {
                let seconds = value.as_str().trim().parse::<f64>().ok();
                match (&tag, suite.as_mut()) {
                    (Tag::Suite, Some((_, time, _))) => *time = seconds,
                    (Tag::Case, Some((_, _, cases))) => *cases += seconds.unwrap_or(0.0),
                    _ => {}
                }
            }
            Token::ElementEnd { end, span } => {
                tag = Tag::Other;
                if end == ElementEnd::Open {
                    continue;
                }
                depth = depth.checked_sub(1)?;
                if case.is_some_and(|(case_depth, _)| case_depth == depth) {
                    case = None;
                }
                if Some(depth) == suite_depth
                    && let Some((mut s, time, cases)) = suite.take()
                {
                    s.span.end = span.end();
                    s.time = time.unwrap_or(cases);
                    suites.push(s);
                }
            }
            _ => {}
        }
    }
    (suite_depth.is_some() && depth == 0).then_some(suites)
}

/// The service's lcov coverage: the one file its script wrote, or `dest`,
/// merged from several. Relative paths in them are resolved against
/// `root_dir`, where the script ran.
pub(super) fn lcov_report(dir: &Path, dest: &Path, root_dir: &Path) -> Option<PathBuf> {
    let mut found = files(dir, |name| name == "lcov.info" || name.ends_with(".lcov"));
    if found.len() <= 1 {
        return found.pop();
    }
    let mut coverage = lcov::Coverage::default();
    for path in &found {
        if let Ok(data) = std::fs::read(path) {
            coverage.add(&String::from_utf8_lossy(&data), root_dir);
        }
    }
    let mut out = Vec::new();
    coverage.write(&mut out).expect("writing to memory");
    write(dest, &out)
}

/// The regular files in `dir` and the directories directly below it whose
/// names `wanted` accepts, sorted so that a merge is the same every run.
fn files(dir: &Path, wanted: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let entries = |dir: &Path| -> Vec<(PathBuf, std::fs::FileType)> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| Some((e.path(), e.file_type().ok()?)))
            .collect()
    };
    let mut found = Vec::new();
    for (path, kind) in entries(dir) {
        if kind.is_dir() {
            found.extend(
                entries(&path)
                    .into_iter()
                    .filter(|(_, kind)| kind.is_file())
                    .map(|(path, _)| path),
            );
        } else if kind.is_file() {
            found.push(path);
        }
    }
    found.retain(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(&wanted)
    });
    found.sort();
    found
}

/// Writes a merged report, saying so when it cannot: that costs the report,
/// not the run.
fn write(dest: &Path, data: &[u8]) -> Option<PathBuf> {
    match std::fs::write(dest, data) {
        Ok(()) => Some(dest.to_path_buf()),
        Err(err) => {
            eprintln!("==> writing {} failed: {err}", dest.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_suites_under_either_root() {
        fn suites(xml: &str) -> Option<Vec<&str>> {
            testsuites(xml).map(|found| found.into_iter().map(|s| &xml[s.span]).collect())
        }
        let jest = r#"<?xml version="1.0"?>
<testsuites name="jest tests" tests="2">
  <testsuite name="a.test.ts" tests="1"><testcase name="x"/></testsuite>
  <testsuite name="b.test.ts" tests="1">
    <testcase name="y"><failure message="no">&lt;b&gt;<![CDATA[<raw>]]></failure></testcase>
  </testsuite>
</testsuites>"#;
        assert_eq!(
            suites(jest).unwrap(),
            [
                r#"<testsuite name="a.test.ts" tests="1"><testcase name="x"/></testsuite>"#,
                "<testsuite name=\"b.test.ts\" tests=\"1\">\n    <testcase name=\"y\"><failure message=\"no\">&lt;b&gt;<![CDATA[<raw>]]></failure></testcase>\n  </testsuite>",
            ]
        );
        let bare = r#"<testsuite name="mocha"><testcase name="z"/></testsuite>"#;
        assert_eq!(suites(bare).unwrap(), [bare]);
        assert_eq!(suites("<testsuite/>").unwrap(), ["<testsuite/>"]);
        assert_eq!(suites("<testsuites/>").unwrap(), Vec::<&str>::new());

        // A Cobertura coverage report, a report cut short, and not XML.
        assert_eq!(suites(r#"<coverage line-rate="1"/>"#), None);
        assert_eq!(suites("<testsuites><testsuite name=\"a\">"), None);
        assert_eq!(suites("PASS a.test.ts"), None);
    }

    #[test]
    fn counts_each_suites_cases_and_time() {
        // Counts and times as attributes that disagree with the cases, a
        // suite without a time, and output beside the outcome.
        let xml = r#"<testsuites tests="99" time="99">
  <testsuite name="a" tests="7" failures="0" time="1.5">
    <testcase name="ok" time="0.25"><system-out>log</system-out></testcase>
    <testcase name="bad" time="0.5"><system-out>log</system-out><failure message="no"/></testcase>
    <testcase name="broken"><error message="boom"><![CDATA[<trace>]]></error></testcase>
  </testsuite>
  <testsuite name="b">
    <testcase name="later" time="0.25"><skipped/></testcase>
    <testcase name="fine" time="0.5"/>
  </testsuite>
</testsuites>"#;
        let found: Vec<_> = testsuites(xml)
            .unwrap()
            .into_iter()
            .map(|s| (s.counts, s.time))
            .collect();
        let counts = |tests, failures, errors, skipped| junit::Counts {
            tests,
            failures,
            errors,
            skipped,
        };
        assert_eq!(
            found,
            [(counts(3, 1, 1, 0), 1.5), (counts(2, 0, 0, 1), 0.75)]
        );
    }

    #[test]
    fn merges_the_reports_a_script_wrote() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let dest = dir.join("junit.xml");
        std::fs::create_dir(dir.join("unit")).unwrap();
        std::fs::create_dir_all(dir.join("deep").join("er")).unwrap();
        std::fs::write(dir.join("api.xml"), r#"<testsuite name="api" time="0.5"><testcase name="c"><failure/></testcase></testsuite>"#).unwrap();
        // Coverage's XML, which is not JUnit.
        std::fs::write(dir.join("unit").join("cobertura.xml"), "<coverage/>").unwrap();
        // Too deep to be found.
        std::fs::write(dir.join("deep").join("er").join("x.xml"), "<testsuite/>").unwrap();
        assert_eq!(
            junit_report(dir, &dest, "web"),
            Some(dir.join("api.xml")),
            "one report is the report"
        );
        assert!(!dest.exists());

        std::fs::write(
            dir.join("unit").join("results.xml"),
            r#"<testsuites><testsuite name="a &amp; b"><testcase name="t" time="0.25"/></testsuite></testsuites>"#,
        )
        .unwrap();
        assert_eq!(junit_report(dir, &dest, "w\"eb"), Some(dest.clone()));
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="w&quot;eb" tests="2" failures="1" errors="0" skipped="0" time="0.75">
  <testsuite name="api" time="0.5"><testcase name="c"><failure/></testcase></testsuite>
  <testsuite name="a &amp; b"><testcase name="t" time="0.25"/></testsuite>
</testsuites>
"#
        );
        assert_eq!(junit_report(&dir.join("missing"), &dest, "web"), None);
    }

    #[test]
    fn merges_the_coverage_a_script_wrote() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("reports");
        let root = tmp.path().join("src");
        let dest = dir.join("coverage.lcov");
        std::fs::create_dir_all(dir.join("coverage")).unwrap();
        std::fs::write(
            dir.join("coverage").join("lcov.info"),
            "SF:a.ts\nDA:1,1\nDA:2,0\nend_of_record\n",
        )
        .unwrap();
        assert_eq!(
            lcov_report(&dir, &dest, &root),
            Some(dir.join("coverage").join("lcov.info"))
        );

        std::fs::write(dir.join("e2e.lcov"), "SF:a.ts\nDA:2,3\nend_of_record\n").unwrap();
        assert_eq!(lcov_report(&dir, &dest, &root), Some(dest.clone()));
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            format!(
                "SF:{}\nDA:1,1\nDA:2,3\nLF:2\nLH:2\nend_of_record\n",
                root.join("a.ts").display()
            )
        );
    }
}
