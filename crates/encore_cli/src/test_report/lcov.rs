//! Merging lcov files: the services' coverage, as each runner wrote it, into
//! one report for the app.
//!
//! A source file is identified by its absolute path, so one that several
//! services' tests ran is one file of the report: its lines, functions and
//! branches are the union of theirs, and its hit counts their sum. Relative
//! `SF` paths are resolved against the directory the runner ran in (coverage.py
//! writes them relative to it). The merged report names every file by its
//! absolute path, and leaves out the summary lines of each runner (`LF`,
//! `FNF`, …), which it recomputes.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

/// Line coverage of an app, merged from its services' lcov files.
#[derive(Debug, Default)]
pub(crate) struct Coverage {
    files: BTreeMap<PathBuf, FileCoverage>,
}

#[derive(Debug, Default)]
struct FileCoverage {
    /// Hits per line that can run.
    lines: BTreeMap<u32, u64>,
    /// By name, which is how lcov's `FNDA` refers to a function.
    functions: BTreeMap<String, Function>,
    /// By line, block and branch; `None` when the branch's block never ran
    /// (lcov's `-`).
    branches: BTreeMap<(u32, String, String), Option<u64>>,
}

#[derive(Debug, Default)]
struct Function {
    /// 0 until a `FN` record names the function.
    start: u32,
    end: Option<u32>,
    hits: u64,
}

/// Totals over a [`Coverage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Totals {
    /// Files with at least one line that can run.
    pub files: usize,
    /// Lines that can run.
    pub lines: usize,
    /// Lines that ran.
    pub covered: usize,
}

impl Totals {
    /// The percentage of lines that ran; 0 with no lines.
    pub fn percent(self) -> f64 {
        if self.lines == 0 {
            return 0.0;
        }
        100.0 * self.covered as f64 / self.lines as f64
    }
}

impl Coverage {
    /// Adds an lcov file's records; relative source paths are resolved
    /// against `base`. Records it cannot read are skipped, not fatal: a
    /// runner's extension to the format must not lose the rest.
    pub fn add(&mut self, lcov: &str, base: &Path) {
        let mut current: Option<&mut FileCoverage> = None;
        for line in lcov.lines() {
            let line = line.trim();
            if line == "end_of_record" {
                current = None;
                continue;
            }
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            if key == "SF" {
                current = Some(self.files.entry(resolve(base, value)).or_default());
                continue;
            }
            let Some(file) = current.as_deref_mut() else {
                continue;
            };
            match key {
                // DA:<line>,<hits>[,<checksum>]
                "DA" => {
                    let mut parts = value.split(',');
                    if let (Some(Ok(line)), Some(Ok(hits))) = (
                        parts.next().map(str::parse::<u32>),
                        parts.next().map(str::parse::<u64>),
                    ) && line > 0
                    {
                        *file.lines.entry(line).or_default() += hits;
                    }
                }
                // FN:<start>,[<end>,]<name>
                "FN" => {
                    let Some((start, rest)) = value.split_once(',') else {
                        continue;
                    };
                    let Ok(start) = start.parse::<u32>() else {
                        continue;
                    };
                    let (end, name) = match rest.split_once(',') {
                        Some((end, name)) => match end.parse::<u32>() {
                            Ok(end) => (Some(end), name),
                            // The name holds a comma; there is no end line.
                            Err(_) => (None, rest),
                        },
                        None => (None, rest),
                    };
                    let function = file.functions.entry(name.to_string()).or_default();
                    if function.start == 0 {
                        function.start = start;
                    }
                    function.end = function.end.or(end);
                }
                // FNDA:<hits>,<name>
                "FNDA" => {
                    if let Some((hits, name)) = value.split_once(',')
                        && let Ok(hits) = hits.parse::<u64>()
                    {
                        file.functions.entry(name.to_string()).or_default().hits += hits;
                    }
                }
                // BRDA:<line>,<block>,<branch>,<taken or ->
                "BRDA" => {
                    let parts: Vec<&str> = value.splitn(4, ',').collect();
                    let [line, block, branch, taken] = parts[..] else {
                        continue;
                    };
                    let Ok(line) = line.parse::<u32>() else {
                        continue;
                    };
                    let taken = taken.parse::<u64>().ok();
                    let entry = file
                        .branches
                        .entry((line, block.to_string(), branch.to_string()))
                        .or_default();
                    *entry = match (*entry, taken) {
                        (Some(a), Some(b)) => Some(a + b),
                        (a, b) => a.or(b),
                    };
                }
                _ => {}
            }
        }
    }

    /// Whether no file has a line that can run.
    pub fn is_empty(&self) -> bool {
        self.totals().files == 0
    }

    pub fn totals(&self) -> Totals {
        let mut totals = Totals {
            files: 0,
            lines: 0,
            covered: 0,
        };
        for file in self.files.values().filter(|f| !f.lines.is_empty()) {
            totals.files += 1;
            totals.lines += file.lines.len();
            totals.covered += file.lines.values().filter(|&&h| h > 0).count();
        }
        totals
    }

    /// Writes the merged report. A file with no line that can run is left
    /// out.
    pub fn write(&self, out: &mut impl Write) -> io::Result<()> {
        for (path, file) in self.files.iter().filter(|(_, f)| !f.lines.is_empty()) {
            writeln!(out, "SF:{}", path.display())?;
            let mut functions: Vec<_> =
                file.functions.iter().filter(|(_, f)| f.start > 0).collect();
            functions.sort_by_key(|(name, f)| (f.start, name.as_str()));
            for (name, f) in &functions {
                match f.end {
                    Some(end) => writeln!(out, "FN:{},{end},{name}", f.start)?,
                    None => writeln!(out, "FN:{},{name}", f.start)?,
                }
            }
            for (name, f) in &functions {
                writeln!(out, "FNDA:{},{name}", f.hits)?;
            }
            if !functions.is_empty() {
                writeln!(out, "FNF:{}", functions.len())?;
                writeln!(
                    out,
                    "FNH:{}",
                    functions.iter().filter(|(_, f)| f.hits > 0).count()
                )?;
            }
            for ((line, block, branch), taken) in &file.branches {
                match taken {
                    Some(taken) => writeln!(out, "BRDA:{line},{block},{branch},{taken}")?,
                    None => writeln!(out, "BRDA:{line},{block},{branch},-")?,
                }
            }
            if !file.branches.is_empty() {
                writeln!(out, "BRF:{}", file.branches.len())?;
                let hit = file
                    .branches
                    .values()
                    .filter(|t| t.is_some_and(|t| t > 0))
                    .count();
                writeln!(out, "BRH:{hit}")?;
            }
            for (line, hits) in &file.lines {
                writeln!(out, "DA:{line},{hits}")?;
            }
            writeln!(out, "LF:{}", file.lines.len())?;
            writeln!(
                out,
                "LH:{}",
                file.lines.values().filter(|&&h| h > 0).count()
            )?;
            writeln!(out, "end_of_record")?;
        }
        Ok(())
    }
}

/// `path` made absolute against `base` and cleaned lexically (`.` and `..`
/// removed), so that two runners' names for one file agree. Symlinks are not
/// resolved: the report should name files as the developer does.
fn resolve(base: &Path, path: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for component in base.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

// The expected reports name Unix paths.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn merged(inputs: &[(&str, &str)]) -> String {
        let mut coverage = Coverage::default();
        for (lcov, base) in inputs {
            coverage.add(lcov, Path::new(base));
        }
        let mut out = Vec::new();
        coverage.write(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn merges_one_file_seen_by_two_services() {
        // coverage.py's form: paths relative to the service, FN with an end.
        let users = "SF:../shared/util.py\nDA:1,1\nDA:2,1\nLF:2\nLH:2\nFN:1,2,helper\nFNDA:2,helper\nFNF:1\nFNH:1\nBRDA:2,0,1,1\nend_of_record\n";
        // istanbul's form: absolute paths, FN without an end, branches.
        let billing = "TN:\nSF:/app/shared/util.py\nFN:1,helper\nFNDA:3,helper\nBRDA:2,0,0,-\nBRDA:2,0,1,2\nDA:2,3\nDA:4,0\nend_of_record\n";
        assert_eq!(
            merged(&[(users, "/app/users"), (billing, "/app/billing")]),
            "SF:/app/shared/util.py\n\
             FN:1,2,helper\n\
             FNDA:5,helper\n\
             FNF:1\n\
             FNH:1\n\
             BRDA:2,0,0,-\n\
             BRDA:2,0,1,3\n\
             BRF:2\n\
             BRH:1\n\
             DA:1,1\n\
             DA:2,4\n\
             DA:4,0\n\
             LF:3\n\
             LH:2\n\
             end_of_record\n"
        );
    }

    #[test]
    fn keeps_files_apart_and_drops_empty_ones() {
        let lcov = "SF:pkg/__init__.py\nend_of_record\nSF:pkg/b.py\nDA:1,0\nend_of_record\nSF:./pkg/a.py\nDA:3,2,abc123\nend_of_record\n";
        let mut coverage = Coverage::default();
        coverage.add(lcov, Path::new("/svc"));
        assert_eq!(
            coverage.totals(),
            Totals {
                files: 2,
                lines: 2,
                covered: 1
            }
        );
        assert_eq!(coverage.totals().percent(), 50.0);
        let mut out = Vec::new();
        coverage.write(&mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SF:/svc/pkg/a.py\nDA:3,2\nLF:1\nLH:1\nend_of_record\n\
             SF:/svc/pkg/b.py\nDA:1,0\nLF:1\nLH:0\nend_of_record\n"
        );
    }

    #[test]
    fn skips_what_it_cannot_read() {
        let lcov = "DA:1,1\nSF:a.py\nDA:x,1\nDA:0,1\nDA:2\nFN:x,f\nFNDA:x,f\nBRDA:1,0\nVER:2\nDA:5,1\nend_of_record\nDA:9,9\n";
        assert_eq!(
            merged(&[(lcov, "/svc")]),
            "SF:/svc/a.py\nDA:5,1\nLF:1\nLH:1\nend_of_record\n"
        );
    }

    #[test]
    fn reads_a_function_name_with_a_comma() {
        let lcov = "SF:a.ts\nFN:3,(anonymous, 1)\nFNDA:1,(anonymous, 1)\nDA:3,1\nend_of_record\n";
        assert_eq!(
            merged(&[(lcov, "/svc")]),
            "SF:/svc/a.ts\nFN:3,(anonymous, 1)\nFNDA:1,(anonymous, 1)\nFNF:1\nFNH:1\nDA:3,1\nLF:1\nLH:1\nend_of_record\n"
        );
    }
}
