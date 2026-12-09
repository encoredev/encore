//! Finding a command's keys among its arguments, as Redis does
//! (`getKeysFromCommandWithSpecs` in `db.c`): by the key specs, or, when
//! those are incomplete, by the command's own rules.

use std::fmt;

use crate::{BeginSearch, Command, FindKeys, KeyFlags, KeysFn};

/// The positions in `args` (without the command's name) of `command`'s keys,
/// sorted.
pub(crate) fn positions(command: &Command, args: &[&[u8]]) -> Vec<usize> {
    // Redis's positions count the name as 0.
    let argv = Argv(args);
    let incomplete = command.key_specs.iter().any(|spec| {
        spec.flags.contains(KeyFlags::INCOMPLETE)
            || spec.begin_search == BeginSearch::Unknown
            || spec.find_keys == FindKeys::Unknown
    });
    let mut found = match command.keys_fn {
        Some(keys_fn) if incomplete => by_fn(keys_fn, argv),
        _ => by_specs(command, argv),
    };
    found.sort_unstable();
    found.dedup();
    found.into_iter().map(|i| i - 1).collect()
}

/// The arguments with the name before them, as Redis indexes them.
#[derive(Clone, Copy)]
struct Argv<'a>(&'a [&'a [u8]]);

impl<'a> Argv<'a> {
    fn len(self) -> usize {
        self.0.len() + 1
    }

    /// Whether argument `i`, counting the name as 0, is `word` in any case.
    fn is(self, i: usize, word: &str) -> bool {
        i >= 1
            && self
                .0
                .get(i - 1)
                .is_some_and(|a| a.eq_ignore_ascii_case(word.as_bytes()))
    }

    /// Argument `i`, counting the name as 0.
    fn arg(self, i: usize) -> Option<&'a [u8]> {
        if i == 0 {
            None
        } else {
            self.0.get(i - 1).copied()
        }
    }
}

fn by_specs(command: &Command, argv: Argv) -> Vec<usize> {
    let argc = argv.len() as i64;
    let mut keys = Vec::new();
    for spec in command.key_specs {
        if spec.flags.contains(KeyFlags::NOT_KEY) {
            continue;
        }
        let mut first: i64 = match spec.begin_search {
            BeginSearch::Index(pos) => pos as i64,
            BeginSearch::Keyword {
                keyword,
                start_from,
            } => {
                let start = if start_from > 0 {
                    start_from as i64
                } else {
                    argc + start_from as i64
                };
                let found = if start_from > 0 {
                    (start..argc).find(|&i| argv.is(i as usize, keyword))
                } else {
                    (1..=start)
                        .rev()
                        .find(|&i| i < argc && argv.is(i as usize, keyword))
                };
                match found {
                    Some(i) => i + 1,
                    None => continue,
                }
            }
            BeginSearch::Unknown => continue,
        };
        let (last, step) = match spec.find_keys {
            FindKeys::Range {
                last_key,
                step,
                limit,
            } => {
                let last = if last_key >= 0 {
                    first + last_key as i64
                } else if limit == 0 {
                    argc + last_key as i64
                } else {
                    first + ((argc - first) / limit as i64 + last_key as i64)
                };
                (last, step)
            }
            FindKeys::KeyNum {
                key_num_index,
                first_key,
                step,
            } => {
                let at = first + key_num_index as i64;
                let Some(count) = usize::try_from(at)
                    .ok()
                    .and_then(|at| argv.arg(at))
                    .and_then(|n| std::str::from_utf8(n).ok())
                    .and_then(|n| n.parse::<i64>().ok())
                    .filter(|&n| n >= 0)
                else {
                    continue;
                };
                first += first_key as i64;
                (first + count - 1, step)
            }
            FindKeys::Unknown => continue,
        };
        if first < 1 || step < 1 {
            continue;
        }
        let mut i = first;
        while i <= last && i < argc {
            keys.push(i as usize);
            i += step as i64;
        }
    }
    keys
}

fn by_fn(keys_fn: KeysFn, argv: Argv) -> Vec<usize> {
    let argc = argv.len();
    let first = || if argc > 1 { vec![1] } else { vec![] };
    match keys_fn {
        KeysFn::SortRo => first(),
        KeysFn::Sort => {
            let mut keys = first();
            let mut store = None;
            let mut i = 2;
            while i < argc {
                if argv.is(i, "LIMIT") {
                    i += 2;
                } else if argv.is(i, "GET") || argv.is(i, "BY") {
                    i += 1;
                } else if argv.is(i, "STORE") && i + 1 < argc {
                    store = Some(i + 1);
                    i += 1;
                }
                i += 1;
            }
            keys.extend(store);
            keys
        }
        KeysFn::Georadius => {
            let mut keys = first();
            let mut store = None;
            let mut i = 5;
            while i < argc {
                if (argv.is(i, "STORE") || argv.is(i, "STOREDIST")) && i + 1 < argc {
                    store = Some(i + 1);
                    i += 1;
                }
                i += 1;
            }
            keys.extend(store);
            keys
        }
        KeysFn::Xread => {
            let mut streams = None;
            let mut i = 1;
            while i < argc {
                if argv.is(i, "BLOCK") || argv.is(i, "COUNT") {
                    i += 1;
                } else if argv.is(i, "GROUP") {
                    i += 2;
                } else if argv.is(i, "NOACK") {
                } else if argv.is(i, "STREAMS") {
                    streams = Some(i);
                    break;
                } else {
                    break;
                }
                i += 1;
            }
            let Some(streams) = streams else {
                return vec![];
            };
            let rest = argc - streams - 1;
            if rest == 0 || !rest.is_multiple_of(2) {
                return vec![];
            }
            (streams + 1..streams + 1 + rest / 2).collect()
        }
        KeysFn::Migrate => {
            // MIGRATE host port key|"" destination-db timeout [COPY] [REPLACE]
            // [AUTH password | AUTH2 username password] [KEYS key …]
            let mut keys = if argc > 3 { vec![3] } else { vec![] };
            let mut i = 6;
            while i < argc {
                if argv.is(i, "AUTH") {
                    i += 1;
                } else if argv.is(i, "AUTH2") {
                    i += 2;
                } else if argv.is(i, "KEYS") {
                    if argv.arg(3).is_some_and(|key| !key.is_empty()) {
                        return vec![];
                    }
                    keys = (i + 1..argc).collect();
                    break;
                }
                i += 1;
            }
            keys
        }
    }
}

/// How the arguments marked as keys differ from those the command takes as
/// keys. Positions are in the arguments, without the command's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMismatch {
    /// The argument at the position is a key, but isn't marked as one.
    Unmarked(usize),
    /// The argument at the position is marked as a key, but isn't one.
    NotAKey(usize),
}

impl KeyMismatch {
    /// The argument's position, without the command's name: 0 is the first.
    pub fn position(self) -> usize {
        match self {
            KeyMismatch::Unmarked(i) | KeyMismatch::NotAKey(i) => i,
        }
    }
}

impl fmt::Display for KeyMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyMismatch::Unmarked(i) => write!(f, "argument {} is a key", i + 1),
            KeyMismatch::NotAKey(i) => write!(f, "argument {} is not a key", i + 1),
        }
    }
}

impl std::error::Error for KeyMismatch {}

/// The first argument, in order, on which `keys` (sorted) and `marked` differ.
pub(crate) fn compare(keys: &[usize], marked: &[usize]) -> Result<(), KeyMismatch> {
    let mut marked = marked.to_vec();
    marked.sort_unstable();
    marked.dedup();
    let first_unmarked = keys.iter().find(|k| marked.binary_search(k).is_err());
    let first_not_key = marked.iter().find(|m| keys.binary_search(m).is_err());
    match (first_unmarked, first_not_key) {
        (Some(&k), Some(&m)) if m < k => Err(KeyMismatch::NotAKey(m)),
        (Some(&k), _) => Err(KeyMismatch::Unmarked(k)),
        (None, Some(&m)) => Err(KeyMismatch::NotAKey(m)),
        (None, None) => Ok(()),
    }
}
