//! Turning a Go cover profile into lcov, the format the services' coverage is
//! merged in.
//!
//! The rules are the platform's for v1 apps (buildsys's
//! `wrappers/internal/testcover`, `gocover.go`), so a Go service's coverage
//! reads as it did: files are named by import path in the profile and mapped
//! to disk through the build's modules; files not on disk (generated into the
//! build's overlay) and generated code are left out. The profile holds
//! blocks, not lines: a line can run when a block covers something on it
//! other than whitespace, a comment or closing punctuation, and it ran as
//! often as its busiest block. A block reported more than once (by several
//! test binaries) has its counts summed.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::PathBuf;

/// A Go module of the build: its import path and directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Module {
    pub path: String,
    pub dir: PathBuf,
}

/// The `go list -m` format [`parse_modules`] reads.
pub(crate) const LIST_MODULES_FORMAT: &str = "{{.Path}}\t{{.Dir}}";

/// Reads the output of `go list -m -f` [`LIST_MODULES_FORMAT`]: the main
/// modules of the build, several in a workspace.
pub(crate) fn parse_modules(output: &str) -> Vec<Module> {
    output
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(path, dir)| !path.is_empty() && !dir.is_empty())
        .map(|(path, dir)| Module {
            path: path.to_string(),
            dir: PathBuf::from(dir),
        })
        .collect()
}

/// A profile block: a range of source, by line and byte column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Block {
    start_line: u32,
    start_col: u32,
    end_line: u32,
    end_col: u32,
}

/// Writes the profile's coverage as lcov, one record per source file, named
/// by absolute path.
pub(crate) fn to_lcov(profile: &str, modules: &[Module], out: &mut impl Write) -> io::Result<()> {
    let mut by_file: BTreeMap<&str, HashMap<Block, u64>> = BTreeMap::new();
    for line in profile.lines() {
        if line.is_empty() || line.starts_with("mode:") {
            continue;
        }
        if let Some((name, block, count)) = parse_profile_line(line) {
            *by_file.entry(name).or_default().entry(block).or_default() += count;
        }
    }

    for (name, blocks) in by_file {
        let Some(path) = file_path(name, modules) else {
            continue;
        };
        // Not on disk: generated into the overlay.
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        let lines: Vec<&str> = source.split('\n').collect();
        if is_generated(&lines) {
            continue;
        }
        let mut hits: BTreeMap<u32, u64> = BTreeMap::new();
        for (block, &count) in &blocks {
            let last = block.end_line.min(lines.len() as u32);
            for number in block.start_line..=last {
                let text = lines[number as usize - 1].as_bytes();
                let from = if number == block.start_line {
                    (block.start_col as usize).saturating_sub(1).min(text.len())
                } else {
                    0
                };
                let to = if number == block.end_line {
                    (block.end_col as usize).saturating_sub(1).min(text.len())
                } else {
                    text.len()
                };
                if from >= to || is_noise(&text[from..to]) {
                    continue;
                }
                let line_hits = hits.entry(number).or_default();
                *line_hits = (*line_hits).max(count);
            }
        }
        if hits.is_empty() {
            continue;
        }

        writeln!(out, "SF:{}", path.display())?;
        let functions = functions(&lines);
        for function in &functions {
            writeln!(
                out,
                "FN:{},{},{}",
                function.start, function.end, function.name
            )?;
        }
        for function in &functions {
            // A function ran as often as its first line that can run: the
            // start of its body, which every call runs.
            let calls = hits
                .range(function.start..=function.end)
                .next()
                .map_or(0, |(_, &hits)| hits);
            writeln!(out, "FNDA:{calls},{}", function.name)?;
        }
        for (number, count) in &hits {
            writeln!(out, "DA:{number},{count}")?;
        }
        let covered = hits.values().filter(|&&count| count > 0).count();
        writeln!(out, "LF:{}\nLH:{covered}\nend_of_record", hits.len())?;
    }
    Ok(())
}

/// Reads "name.go:line.col,line.col numStmts count".
fn parse_profile_line(line: &str) -> Option<(&str, Block, u64)> {
    // The file name may itself hold a colon; the position is after the last.
    let (name, rest) = line.rsplit_once(':')?;
    let mut fields = rest.split_whitespace();
    let (range, _statements, count) = (fields.next()?, fields.next()?, fields.next()?);
    if name.is_empty() || fields.next().is_some() {
        return None;
    }
    let (start, end) = range.split_once(',')?;
    let position = |p: &str| -> Option<(u32, u32)> {
        let (line, col) = p.split_once('.')?;
        Some((line.parse().ok()?, col.parse().ok()?))
    };
    let ((start_line, start_col), (end_line, end_col)) = (position(start)?, position(end)?);
    if start_line == 0 || end_line < start_line {
        return None;
    }
    let block = Block {
        start_line,
        start_col,
        end_line,
        end_col,
    };
    Some((name, block, count.parse().ok()?))
}

/// Maps a profile's file name (import path and file) to its path on disk
/// through the module that holds it, the deepest when modules nest.
fn file_path(name: &str, modules: &[Module]) -> Option<PathBuf> {
    let module = modules
        .iter()
        .filter(|m| {
            name.strip_prefix(&m.path)
                .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|m| m.path.len())?;
    let rest = &name[module.path.len() + 1..];
    Some(
        rest.split('/')
            .fold(module.dir.clone(), |dir, part| dir.join(part)),
    )
}

/// Whether a source file is generated code: a "// Code generated … DO NOT
/// EDIT." line before its package clause, as `go/ast.IsGenerated` reads it.
fn is_generated(lines: &[&str]) -> bool {
    lines
        .iter()
        .map(|line| line.trim_end_matches('\r'))
        .take_while(|line| !line.starts_with("package "))
        .any(|line| line.starts_with("// Code generated ") && line.ends_with(" DO NOT EDIT."))
}

/// Whether a block's part of a line is nothing that runs: whitespace, a
/// comment, or the punctuation that closes a block or a call.
fn is_noise(text: &[u8]) -> bool {
    let text = text.trim_ascii();
    text.is_empty() || text.starts_with(b"//") || text.iter().all(|b| b"{}()[];, \t".contains(b))
}

/// A function's extent in its file.
#[derive(Debug, PartialEq, Eq)]
struct Function {
    /// "Func" or "Type.Method".
    name: String,
    start: u32,
    end: u32,
}

/// The file's functions and methods, read from gofmt's layout: a declaration
/// starts at a line beginning `func `, and its body ends at the next line that
/// is only `}`, or on the same line. A declaration without a body (one written
/// in assembly) is left out.
fn functions(lines: &[&str]) -> Vec<Function> {
    let mut functions = Vec::new();
    let mut open: Option<(String, u32)> = None;
    for (number, line) in (1u32..).zip(lines) {
        let line = line.trim_end_matches('\r');
        if let Some(signature) = line.strip_prefix("func ") {
            // A declaration before this one never found its body.
            open = None;
            let Some(name) = function_name(signature) else {
                continue;
            };
            if line.ends_with('}') {
                functions.push(Function {
                    name,
                    start: number,
                    end: number,
                });
            } else {
                open = Some((name, number));
            }
        } else if line == "}"
            && let Some((name, start)) = open.take()
        {
            functions.push(Function {
                name,
                start,
                end: number,
            });
        }
    }
    functions
}

/// The name a declaration's signature (after `func `) declares: "Func", or
/// "Type.Method" for a method, whatever its receiver's pointer or type
/// parameters.
fn function_name(signature: &str) -> Option<String> {
    let identifier = |s: &str| -> Option<String> {
        let end = s
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(s.len());
        (end > 0).then(|| s[..end].to_string())
    };
    let Some(receiver) = signature.strip_prefix('(') else {
        return identifier(signature);
    };
    let (receiver, rest) = receiver.split_once(')')?;
    let method = identifier(rest.trim_start())?;
    let receiver_type = receiver.split_whitespace().last()?.trim_start_matches('*');
    Some(match identifier(receiver_type) {
        Some(receiver_type) => format!("{receiver_type}.{method}"),
        None => method,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn module(path: &str, dir: &Path) -> Module {
        Module {
            path: path.to_string(),
            dir: dir.to_path_buf(),
        }
    }

    #[test]
    fn reads_the_modules_go_list_prints() {
        let modules = parse_modules("example.com/app\t/src/app\nencr.dev\t/sdk/go\n\nbroken\n");
        assert_eq!(
            modules,
            [
                module("example.com/app", Path::new("/src/app")),
                module("encr.dev", Path::new("/sdk/go")),
            ]
        );
    }

    #[test]
    fn converts_blocks_to_lines_and_functions() {
        let dir = tempfile::tempdir().unwrap();
        let source = "package svc

// Greet says hello.
func Greet(name string) string {
	if name == \"\" {
		return \"hello\"
	}
	return \"hello \" + name
}

func (s *Store[T]) Get() T { return s.v }

func Sum() (n int) {
	for i := 0; i < 3; i++ { n += i }
	return n
}

type Store[T any] struct{ v T }
";
        std::fs::create_dir(dir.path().join("svc")).unwrap();
        std::fs::write(dir.path().join("svc/greet.go"), source).unwrap();
        std::fs::write(
            dir.path().join("svc/gen.go"),
            "// Code generated by encore. DO NOT EDIT.\n\npackage svc\n\nfunc gen() int {\n\treturn 1\n}\n",
        )
        .unwrap();
        // Greet's body ran twice, once with a name, through two test binaries
        // whose blocks are summed; Get never ran. Sum's loop header and body
        // share a line, which ran as often as the busier of the two. gen.go ran
        // but is generated.
        let profile = "mode: count
example.com/app/svc/greet.go:4.32,5.16 1 1
example.com/app/svc/greet.go:5.16,7.3 1 0
example.com/app/svc/greet.go:8.2,8.24 1 1
example.com/app/svc/greet.go:4.32,5.16 1 1
example.com/app/svc/greet.go:8.2,8.24 1 1
example.com/app/svc/greet.go:11.28,11.40 1 0
example.com/app/svc/greet.go:13.21,14.26 1 1
example.com/app/svc/greet.go:14.26,14.35 1 3
example.com/app/svc/greet.go:15.2,15.10 1 1
example.com/app/svc/gen.go:5.17,7.2 1 1
example.com/app/svc/overlay.go:1.1,2.2 1 1
example.com/other/x.go:1.1,2.2 1 1
not a profile line
";
        let mut lcov = Vec::new();
        to_lcov(profile, &[module("example.com/app", dir.path())], &mut lcov).unwrap();
        let path = dir.path().join("svc").join("greet.go");
        assert_eq!(
            String::from_utf8(lcov).unwrap(),
            format!(
                "SF:{}
FN:4,9,Greet
FN:11,11,Store.Get
FN:13,16,Sum
FNDA:2,Greet
FNDA:0,Store.Get
FNDA:3,Sum
DA:5,2
DA:6,0
DA:8,2
DA:11,0
DA:14,3
DA:15,1
LF:6
LH:4
end_of_record
",
                path.display()
            )
        );
    }

    #[test]
    fn maps_files_through_the_deepest_module() {
        let modules = [
            module("example.com/app", Path::new("/src/app")),
            module("example.com/app/tools", Path::new("/src/tools")),
        ];
        assert_eq!(
            file_path("example.com/app/tools/x/y.go", &modules),
            Some(Path::new("/src/tools").join("x").join("y.go"))
        );
        assert_eq!(
            file_path("example.com/app/a.go", &modules),
            Some(Path::new("/src/app").join("a.go"))
        );
        assert_eq!(file_path("example.com/application/a.go", &modules), None);
    }

    #[test]
    fn names_functions_and_methods() {
        for (signature, want) in [
            ("Greet(name string) string {", Some("Greet")),
            (
                "(s *Service) Get(ctx context.Context) error {",
                Some("Service.Get"),
            ),
            ("(Service) Name() string {", Some("Service.Name")),
            ("(s *Set[T]) Add(v T) {", Some("Set.Add")),
            ("Map[K comparable, V any](m map[K]V) {", Some("Map")),
            ("(", None),
        ] {
            assert_eq!(function_name(signature).as_deref(), want, "{signature}");
        }
    }
}
