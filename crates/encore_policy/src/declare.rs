//! Reading policies as an app declares them: the `policies` list of its
//! `encore.app.json`, and of an `encore.domain.json`.
//!
//! ```json
//! {
//!   "id": "shop",
//!   "policies": [
//!     {
//!       "name": "pci-writes",
//!       "subjects": ["resource_link"],
//!       "match": "self.resource.effective_tags.data == 'pci'",
//!       "require": "within('billing/payments', self.service.domain)",
//!       "effect": "deny",
//!       "message": "{self.service.name} writes PCI data"
//!     }
//!   ]
//! }
//! ```
//!
//! The caller finds the list in its file, and hands over the file's text as
//! JSON: `encore.app.json` is HuJSON, which `encore_lib` standardizes without
//! moving a byte. Every problem is reported where it is written, as a byte
//! range of that text, and a policy with any problem is left out.

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::check::check;
use crate::schema::{Subject, Ty, variables};
use crate::template::check_message;

/// What happens when a subject breaks a policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Breaking it is an error, which stops a deploy. It never fails the
    /// parse: what policies find is reported beside it.
    Deny,
    /// Breaking it is reported, and nothing stops.
    Warn,
}

/// A policy that was read and checked.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
pub struct Policy {
    pub name: String,
    pub subjects: Vec<Subject>,
    /// Which of its subjects it applies to: all, without one.
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub matches: Option<String>,
    /// What each subject it applies to must make true.
    pub require: String,
    pub effect: Effect,
    /// What a subject that breaks it is told, placeholders and all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Where it is declared: the byte range of its object in the file's text.
    #[serde(skip)]
    pub at: (u32, u32),
    /// Where its `match` is written: the byte range of its JSON string,
    /// quotes included.
    #[serde(skip)]
    pub matches_at: Option<(u32, u32)>,
    /// Where its `require` is written, likewise.
    #[serde(skip)]
    pub require_at: (u32, u32),
}

/// What is wrong with a declaration, at a byte range of the file's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub message: String,
    pub at: (u32, u32),
}

/// The longest a policy's name may be.
pub const MAX_NAME_LEN: usize = 63;

/// Reads the list of policies at `at` in `text`.
pub fn read_policies(text: &str, at: (u32, u32)) -> (Vec<Policy>, Vec<Problem>) {
    let mut problems = Vec::new();
    let list = &text[at.0 as usize..at.1 as usize];
    let items: Vec<&RawValue> = match serde_json::from_str(list) {
        Ok(items) => items,
        Err(_) => {
            problems.push(Problem {
                message: "`policies` must be a list".into(),
                at,
            });
            return (Vec::new(), problems);
        }
    };
    let mut policies = Vec::new();
    let mut names: Vec<(String, (u32, u32))> = Vec::new();
    for item in items {
        let before = problems.len();
        let Some(policy) = read_policy(text, item, &mut problems) else {
            continue;
        };
        let name_at = names_range(text, item).unwrap_or(range(text, item));
        if names.iter().any(|(n, _)| *n == policy.name) {
            problems.push(Problem {
                message: format!("policy `{}` is already declared", policy.name),
                at: name_at,
            });
            continue;
        }
        names.push((policy.name.clone(), name_at));
        if problems.len() == before {
            policies.push(policy);
        }
    }
    (policies, problems)
}

/// The fields of a policy, each as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy<'a> {
    #[serde(borrow, default)]
    name: Option<&'a RawValue>,
    #[serde(borrow, default)]
    subjects: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "match")]
    matches: Option<&'a RawValue>,
    #[serde(borrow, default)]
    require: Option<&'a RawValue>,
    #[serde(borrow, default)]
    effect: Option<&'a RawValue>,
    #[serde(borrow, default)]
    message: Option<&'a RawValue>,
}

/// One policy, checked: `None` when it has problems, which are added to
/// `problems`. Its name is read even then, so a duplicate is still found.
fn read_policy(text: &str, item: &RawValue, problems: &mut Vec<Problem>) -> Option<Policy> {
    let whole = range(text, item);
    let raw: RawPolicy = match serde_json::from_str(item.get()) {
        Ok(raw) => raw,
        Err(e) => {
            problems.push(Problem {
                message: format!("invalid policy: {}", without_position(&e)),
                at: whole,
            });
            return None;
        }
    };
    let mut problem = |message: String, at: (u32, u32)| problems.push(Problem { message, at });

    let name = match raw.name {
        None => {
            problem("policy is missing required \"name\"".into(), whole);
            None
        }
        Some(value) => match string(value) {
            Some(name) if is_valid_name(&name) => Some(name),
            Some(name) => {
                problem(
                    format!(
                        "invalid policy name {name:?}: must start with a lowercase letter, \
                         contain only lowercase letters, digits, and `-`, not end with `-`, and \
                         be at most {MAX_NAME_LEN} characters"
                    ),
                    range(text, value),
                );
                None
            }
            None => {
                problem(
                    "policy \"name\" must be a string".into(),
                    range(text, value),
                );
                None
            }
        },
    };

    let subjects = match raw.subjects {
        None => {
            problem(
                format!(
                    "policy is missing required \"subjects\"; specify one or more of {}",
                    subject_names()
                ),
                whole,
            );
            None
        }
        Some(value) => {
            let at = range(text, value);
            match serde_json::from_str::<Vec<String>>(value.get()) {
                Ok(written) if written.is_empty() => {
                    problem("\"subjects\" must list at least one subject".into(), at);
                    None
                }
                Ok(written) => {
                    let mut subjects = Vec::new();
                    let mut ok = true;
                    for w in &written {
                        match Subject::named(w) {
                            Some(s) if subjects.contains(&s) => {
                                problem(format!("duplicate subject \"{w}\""), at);
                                ok = false;
                            }
                            Some(s) => subjects.push(s),
                            None => {
                                problem(
                                    format!(
                                        "unknown subject \"{w}\"; valid subjects are {}",
                                        subject_names()
                                    ),
                                    at,
                                );
                                ok = false;
                            }
                        }
                    }
                    ok.then_some(subjects)
                }
                Err(_) => {
                    problem("\"subjects\" must be a list of strings".into(), at);
                    None
                }
            }
        }
    };

    let effect = match raw.effect {
        None => Some(Effect::Deny),
        Some(value) => match string(value).as_deref() {
            Some("deny") => Some(Effect::Deny),
            Some("warn") => Some(Effect::Warn),
            _ => {
                problem(
                    "\"effect\" must be \"deny\" or \"warn\"".into(),
                    range(text, value),
                );
                None
            }
        },
    };

    // The expressions: each a string, checked once the subjects are known,
    // since they decide what the expressions can read.
    let mut expression = |key: &str, value: Option<&RawValue>, required: bool| match value {
        None if required => {
            problem(format!("policy is missing required \"{key}\""), whole);
            None
        }
        None => None,
        Some(value) => match string(value) {
            Some(s) if !s.trim().is_empty() => Some((s, range(text, value))),
            _ => {
                problem(
                    format!("\"{key}\" must be a non-empty string"),
                    range(text, value),
                );
                None
            }
        },
    };
    let matches = expression("match", raw.matches, false);
    let require = expression("require", raw.require, true);
    let message = expression("message", raw.message, false);

    if let Some(subjects) = &subjects {
        let vars = variables(subjects);
        for (key, written) in [("match", &matches), ("require", &require)] {
            let Some((source, at)) = written else {
                continue;
            };
            match check(source, &vars) {
                Ok(Ty::Bool | Ty::Dyn) => {}
                Ok(ty) => problem(
                    format!(
                        "\"{key}\" must evaluate to a bool, got {}",
                        crate::check::an(&ty)
                    ),
                    *at,
                ),
                Err(errors) => {
                    for e in errors {
                        problem(
                            format!("in \"{key}\"{}: {}", column(e.offset), e.message),
                            *at,
                        );
                    }
                }
            }
        }
        if let Some((source, at)) = &message
            && let Err(errors) = check_message(source, &vars)
        {
            for e in errors {
                problem(
                    format!("in \"message\"{}: {}", column(Some(e.offset)), e.message),
                    *at,
                );
            }
        }
    }

    let name = name?;
    let matches_at = matches.as_ref().map(|(_, at)| *at);
    let require_at = require.as_ref().map_or(whole, |(_, at)| *at);
    let policy = Policy {
        name,
        subjects: subjects.unwrap_or_default(),
        matches: matches.map(|(s, _)| s),
        require: require.map(|(s, _)| s).unwrap_or_default(),
        effect: effect.unwrap_or(Effect::Deny),
        message: message.map(|(s, _)| s),
        at: whole,
        matches_at,
        require_at,
    };
    // A policy with problems is still returned, so a duplicate of its name
    // is found; the caller drops it, seeing the problems it added.
    Some(policy)
}

/// Where a policy's name is written, for a duplicate.
fn names_range(text: &str, item: &RawValue) -> Option<(u32, u32)> {
    let raw: RawPolicy = serde_json::from_str(item.get()).ok()?;
    raw.name.map(|n| range(text, n))
}

fn string(value: &RawValue) -> Option<String> {
    serde_json::from_str(value.get()).ok()
}

/// The byte range of `value` in `text`, which it borrows from.
fn range(text: &str, value: &RawValue) -> (u32, u32) {
    let start = (value.get().as_ptr() as usize).saturating_sub(text.as_ptr() as usize);
    (start as u32, (start + value.get().len()) as u32)
}

/// A serde error's message, without the position: it counts within one
/// policy, not the file.
fn without_position(e: &serde_json::Error) -> String {
    let text = e.to_string();
    match text.rfind(" at line ") {
        Some(i) => text[..i].to_string(),
        None => text,
    }
}

fn column(offset: Option<u32>) -> String {
    offset.map_or(String::new(), |o| format!(" at column {}", o + 1))
}

fn subject_names() -> String {
    Subject::ALL
        .iter()
        .map(|s| format!("\"{}\"", s.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether `name` can name a policy: lowercase letters, digits and `-`,
/// starting with a letter, not ending with `-`, at most [`MAX_NAME_LEN`].
pub fn is_valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_LEN
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The policies of a file whose only key is `policies`.
    fn read(text: &str) -> (Vec<Policy>, Vec<Problem>) {
        #[derive(Deserialize)]
        struct File<'a> {
            #[serde(borrow)]
            policies: &'a RawValue,
        }
        let file: File = serde_json::from_str(text).unwrap();
        read_policies(text, range(text, file.policies))
    }

    const FILE: &str = r#"{
  "policies": [
    {
      "name": "pci-writes",
      "subjects": ["resource_link"],
      "match": "self.resource.effective_tags.data == 'pci' && self.access >= Access.WRITE",
      "require": "within('billing/payments', self.service.domain)",
      "message": "{self.service.name} writes PCI data in {self.resource.id}"
    },
    {
      "name": "no-sealed-crossings",
      "subjects": ["resource_link", "service_link", "subscription_link", "exposure_link"],
      "require": "!self.crossing.enters.exists(d, d.tags.sealed == 'true')",
      "effect": "warn"
    }
  ]
}"#;

    #[test]
    fn reads_a_policy_file() {
        let (policies, problems) = read(FILE);
        assert!(problems.is_empty(), "{problems:#?}");
        assert_eq!(policies.len(), 2);
        assert_eq!(policies[0].name, "pci-writes");
        assert_eq!(policies[0].subjects, [Subject::ResourceLink]);
        assert_eq!(policies[0].effect, Effect::Deny);
        assert!(policies[0].message.is_some());
        assert_eq!(policies[1].effect, Effect::Warn);
        assert_eq!(policies[1].subjects.len(), 4);
    }

    /// The text at a problem's range.
    fn at<'a>(text: &'a str, p: &Problem) -> &'a str {
        &text[p.at.0 as usize..p.at.1 as usize]
    }

    #[test]
    fn reports_each_problem_where_it_is_written() {
        let text = r#"{ "policies": [
  { "name": "Bad Name", "subjects": ["service"], "require": "true" },
  { "name": "unknown-subject", "subjects": ["services"], "require": "true" },
  { "name": "typo", "subjects": ["service"], "require": "self.nmae == 'x'" },
  { "name": "not-bool", "subjects": ["service"], "require": "self.name" },
  { "name": "bad-message", "subjects": ["service"], "require": "true", "message": "{self}" },
  { "name": "typo", "subjects": ["service"], "require": "true" },
  { "name": "extra", "subjects": ["service"], "require": "true", "deny": "x" },
  { "name": "no-require", "subjects": ["domain"] },
  { "name": "fine", "subjects": ["domain"], "require": "self.depth < 4" }
] }"#;
        let (policies, problems) = read(text);
        let names: Vec<&str> = policies.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["fine"]);
        let found: Vec<(String, &str)> = problems
            .iter()
            .map(|p| (p.message.clone(), at(text, p)))
            .collect();
        let has = |message: &str, written: &str| {
            assert!(
                found
                    .iter()
                    .any(|(m, w)| m.contains(message) && w.contains(written)),
                "no problem {message:?} at {written:?} in {found:#?}"
            );
        };
        has("invalid policy name \"Bad Name\"", "\"Bad Name\"");
        has("unknown subject \"services\"", "[\"services\"]");
        has(
            "in \"require\" at column 6: Service has no field `nmae`; did you mean `name`?",
            "self.nmae",
        );
        has(
            "\"require\" must evaluate to a bool, got a string",
            "self.name",
        );
        has("in \"message\"", "{self}");
        has("policy `typo` is already declared", "\"typo\"");
        has("unknown field `deny`", "\"extra\"");
        has("policy is missing required \"require\"", "\"no-require\"");
        assert_eq!(problems.len(), 8, "{found:#?}");
    }

    #[test]
    fn a_policy_reads_its_domain() {
        let text = r#"[{ "name": "local", "subjects": ["service"], "require": "within(domain.id, self.domain)" }]"#;
        let (policies, problems) = read_policies(text, (0, text.len() as u32));
        assert!(problems.is_empty(), "{problems:#?}");
        assert_eq!(policies.len(), 1);
    }

    #[test]
    fn a_list_is_a_list_of_policies() {
        let (_, problems) = read(r#"{ "policies": {} }"#);
        assert!(problems[0].message.contains("must be a list"));
        let (policies, problems) = read(r#"{ "policies": [] }"#);
        assert!(policies.is_empty() && problems.is_empty());
    }
}

/// Where characters `span` of an expression are written in `text`, the file
/// the expression is a JSON string of, at the byte range `string_at`
/// (quotes included): the bytes, escapes and all, that decode to them.
pub fn written_range(text: &str, string_at: (u32, u32), span: (u32, u32)) -> Option<(u32, u32)> {
    let (lo, hi) = (string_at.0 as usize, string_at.1 as usize);
    let literal = text.get(lo..hi)?;
    let body = literal.strip_prefix('"')?.strip_suffix('"')?;
    let base = lo + 1;
    // The byte each decoded character starts at, then where the body ends.
    let mut starts: Vec<usize> = Vec::new();
    let mut chars = body.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        starts.push(base + at);
        if c != '\\' {
            continue;
        }
        match chars.next() {
            Some((_, 'u')) => {
                let mut units = 1;
                for _ in 0..4 {
                    chars.next();
                }
                // A surrogate pair is two escapes, one character.
                let high = body
                    .get(at + 2..at + 6)
                    .and_then(|h| u16::from_str_radix(h, 16).ok())
                    .is_some_and(|u| (0xD800..0xDC00).contains(&u));
                if high && body.get(at + 6..at + 8) == Some("\\u") {
                    units += 1;
                }
                for _ in 1..units {
                    for _ in 0..6 {
                        chars.next();
                    }
                }
            }
            Some(_) => {}
            None => return None,
        }
    }
    starts.push(base + body.len());
    let start = *starts.get(span.0 as usize)?;
    let end = *starts.get(span.1 as usize)?;
    Some((start as u32, end as u32))
}

#[cfg(test)]
mod written_range_tests {
    use super::written_range;

    #[test]
    fn maps_characters_to_the_bytes_that_write_them() {
        let text = r#"{"require": "self.tags[\"data\"] == 'é' && x"}"#;
        let lo = text.find("\"self").unwrap() as u32;
        let at = (lo, text.len() as u32 - 1);
        let read = |span| {
            let (s, e) = written_range(text, at, span).unwrap();
            &text[s as usize..e as usize]
        };
        // `self.tags["data"]` is characters 0..17 of the expression.
        assert_eq!(read((0, 17)), r#"self.tags[\"data\"]"#);
        // `x`, after the two-byte é.
        assert_eq!(read((28, 29)), "x");
    }
}
