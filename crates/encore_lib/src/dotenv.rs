//! Parsing `.env` files into an environment, with variable substitution.
//!
//! # Syntax
//!
//! One `KEY=value` per line, optionally prefixed with `export`. Blank lines
//! and `#` comments are skipped, as is a trailing comment after a value.
//!
//! - **Single quotes** are literal: no substitution, no escapes.
//! - **Double quotes** substitute `$NAME` / `${NAME}` and honour `\` escapes
//!   (`\\`, `\'`, `\"`, `\$`, `\ ` and `\n`). An unrecognised escape is an
//!   error rather than a literal backslash, so a typo cannot pass silently.
//! - **Unquoted** values do both, and end at whitespace or a `#`.
//!
//! A quoted value may span lines. `\$` is how a literal `$` is written where
//! substitution is active. An undefined name substitutes to the empty string,
//! as the shell does. A value holding a NUL byte is an error: no environment
//! variable can hold one.
//!
//! A bare `$NAME` runs to the first character that is neither alphanumeric nor
//! `_`, so `$DB_HOST` is one name; `${NAME}` takes everything up to the brace.
//!
//! # Secrets
//!
//! `${secret:<name>}` is not a variable: it is where the value of the secret
//! `<name>` goes, which is no file's to know. A value is therefore a
//! [`Value`], text with secrets in it, resolved where the process it is given
//! to starts, from the secrets given to that process's service. It is written
//! where substitution is active, so `\${secret:X}` and `'${secret:X}'` are the
//! text itself, and `$NAME` of a variable whose value has a secret in it has
//! that secret in it too.
//!
//! # Substitution scope
//!
//! Substitution resolves against a [`Scope`] the caller supplies, and never
//! against this process's environment: a daemon or a build reading `std::env`
//! here would splice its own `HOME`, `PATH` and the rest into the app's
//! values. The app's files are read by the parser (`encore_parser::dotenv`),
//! which resolves a directory's two files against each other alone.

use std::collections::BTreeMap;

/// The `.env` files of a directory, **lowest precedence first**: `.env.local`
/// is the developer's machine-specific file, usually gitignored, over the
/// app's checked-in `.env`.
pub const FILES: [&str; 2] = [".env", ".env.local"];

/// What a variable's value refers to with `${secret:<name>}` instead of
/// `${<name>}`: the secret `<name>`.
pub const SECRET_PREFIX: &str = "secret:";

/// A value an `.env` file gives a variable: text, with the value of a secret
/// wherever the file writes `${secret:<name>}`. Adjacent text is one part,
/// and no part is empty text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(transparent)]
pub struct Value {
    parts: Vec<Part>,
}

/// One part of a [`Value`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    /// Text, as it is.
    Text(String),
    /// The name of a secret, whose value goes here.
    Secret(String),
}

impl Value {
    /// The value made of `parts`, joining adjacent text and dropping empty
    /// text.
    pub fn from_parts(parts: impl IntoIterator<Item = Part>) -> Self {
        let mut value = Value::default();
        for part in parts {
            match part {
                Part::Text(text) => value.push_str(&text),
                Part::Secret(name) => value.push_secret(name),
            }
        }
        value
    }

    /// Its parts, in order.
    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// The value as text, when it reads no secret.
    pub fn as_text(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [] => Some(""),
            [Part::Text(text)] => Some(text),
            _ => None,
        }
    }

    /// The names of the secrets it reads, in order.
    pub fn secrets(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().filter_map(|part| match part {
            Part::Secret(name) => Some(name.as_str()),
            Part::Text(_) => None,
        })
    }

    /// The value with each secret's value, as `secret` gives it, in place of
    /// the secret; the name of the first secret `secret` has no value for
    /// otherwise.
    pub fn resolve(
        &self,
        mut secret: impl FnMut(&str) -> Option<String>,
    ) -> Result<String, String> {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                Part::Text(text) => out.push_str(text),
                Part::Secret(name) => out.push_str(&secret(name).ok_or_else(|| name.clone())?),
            }
        }
        Ok(out)
    }

    pub fn push(&mut self, c: char) {
        match self.parts.last_mut() {
            Some(Part::Text(text)) => text.push(c),
            _ => self.parts.push(Part::Text(c.to_string())),
        }
    }

    pub fn push_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        match self.parts.last_mut() {
            Some(Part::Text(text)) => text.push_str(s),
            _ => self.parts.push(Part::Text(s.to_string())),
        }
    }

    pub fn push_secret(&mut self, name: String) {
        self.parts.push(Part::Secret(name));
    }

    /// Appends `other`'s parts.
    pub fn append(&mut self, other: &Value) {
        for part in &other.parts {
            match part {
                Part::Text(text) => self.push_str(text),
                Part::Secret(name) => self.push_secret(name.clone()),
            }
        }
    }

    fn contains_nul(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, Part::Text(text) if text.contains('\0')))
    }
}

impl Value {
    /// The value the metadata records for `var`: its template, when it has
    /// one, else its text.
    pub fn of_meta(var: &crate::metapb::DotEnvVar) -> Self {
        use crate::metapb::dot_env_var::template::part::Part as P;
        match &var.template {
            Some(template) => {
                Value::from_parts(template.parts.iter().filter_map(|p| match &p.part {
                    Some(P::Text(text)) => Some(Part::Text(text.clone())),
                    Some(P::Secret(name)) => Some(Part::Secret(name.clone())),
                    None => None,
                }))
            }
            None => Value::from(var.value.as_str()),
        }
    }

    /// How the metadata records it: as `value` when it reads no secret, else
    /// as `template`.
    pub fn to_meta(&self) -> (String, Option<crate::metapb::dot_env_var::Template>) {
        use crate::metapb::dot_env_var::template::{Part as MetaPart, part::Part as P};
        if let Some(text) = self.as_text() {
            return (text.to_string(), None);
        }
        let parts = self
            .parts
            .iter()
            .map(|part| MetaPart {
                part: Some(match part {
                    Part::Text(text) => P::Text(text.clone()),
                    Part::Secret(name) => P::Secret(name.clone()),
                }),
            })
            .collect();
        (
            String::new(),
            Some(crate::metapb::dot_env_var::Template { parts }),
        )
    }

    /// The runtime config's template of it, for an env var that reads a
    /// secret.
    pub fn to_runtime_template(&self) -> crate::runtimepb::env_var::Template {
        use crate::runtimepb::env_var::template::{Part as RuntimePart, part::Part as P};
        crate::runtimepb::env_var::Template {
            parts: self
                .parts
                .iter()
                .map(|part| RuntimePart {
                    part: Some(match part {
                        Part::Text(text) => P::Text(text.clone()),
                        Part::Secret(name) => P::Secret(name.clone()),
                    }),
                })
                .collect(),
        }
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        let mut value = Value::default();
        value.push_str(text);
        value
    }
}

impl From<String> for Value {
    fn from(text: String) -> Self {
        Value::from(text.as_str())
    }
}

impl PartialEq<&str> for Value {
    fn eq(&self, other: &&str) -> bool {
        self.as_text() == Some(*other)
    }
}

/// Whether `name` is a name `${secret:<name>}` may give: an identifier, as
/// every secret's name is, letters, digits and `_`, starting with a letter or
/// `_`. Which secrets exist is the parser's to say.
pub fn is_secret_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// What `$NAME` resolves to while parsing one file, in the precedence order
/// the resulting environment will itself use.
///
/// The file being parsed sits *between* the two maps: it overrides what lower-
/// precedence files said, and is overridden by `overrides`. That
/// keeps substitution honest — `$NAME` expands to the value `NAME` will
/// actually end up with, rather than one that loses to a later layer.
pub struct Scope<'a> {
    /// Beats anything any file says: a layer above the files, if there is one.
    pub overrides: &'a BTreeMap<String, Value>,
    /// Values from lower-precedence files already loaded.
    pub lower: &'a BTreeMap<String, Value>,
}

impl Scope<'_> {
    /// An empty scope: every `$NAME` resolves to the empty string unless the
    /// file itself defines it.
    pub const EMPTY: Scope<'static> = Scope {
        overrides: &BTreeMap::new(),
        lower: &BTreeMap::new(),
    };
}

/// Parses one `.env` file's contents into its entries, in file order.
///
/// A later entry may reference an earlier one; both may reference `scope`.
/// Errors carry the 1-based line the offending value starts on and a message.
pub fn parse(source: &str, scope: &Scope<'_>) -> Result<Vec<(String, Value)>, (usize, String)> {
    Ok(parse_entries(source, scope)?
        .into_iter()
        .map(|entry| (entry.key, entry.value))
        .collect())
}

/// One entry of an `.env` file, with where it is and what it referenced that
/// nothing defined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    pub value: Value,
    /// The 1-based line it starts on.
    pub line: usize,
    /// The 1-based line it ends on: a quoted value may span lines.
    pub end_line: usize,
    /// The `$NAME`s it referenced that nothing defined, which substituted to
    /// the empty string, in order of reference.
    pub undefined: Vec<String>,
}

/// [`parse`], keeping each entry's position and its undefined references.
pub fn parse_entries(source: &str, scope: &Scope<'_>) -> Result<Vec<Entry>, (usize, String)> {
    let mut entries: Vec<Entry> = Vec::new();
    // What this file has defined so far — between `scope.overrides` and
    // `scope.lower` in precedence.
    let mut local: BTreeMap<String, Value> = BTreeMap::new();

    for (line_no, line) in logical_lines(source)? {
        let undefined = std::cell::RefCell::new(Vec::new());
        let resolve = |name: &str| -> Option<Value> {
            let value = scope
                .overrides
                .get(name)
                .or_else(|| local.get(name))
                .or_else(|| scope.lower.get(name))
                .cloned();
            if value.is_none() {
                undefined.borrow_mut().push(name.to_string());
            }
            value
        };
        match parse_line(&line, &resolve).map_err(|message| (line_no, message))? {
            Some((key, value)) => {
                local.insert(key.clone(), value.clone());
                entries.push(Entry {
                    key,
                    value,
                    line: line_no,
                    end_line: line_no + line.matches('\n').count(),
                    undefined: undefined.into_inner(),
                });
            }
            None => continue,
        }
    }
    Ok(entries)
}

/// Splits `source` into logical lines, joining physical lines while a quote or
/// escape is still open so a value may span them. Yields `(1-based line, text)`.
fn logical_lines(source: &str) -> Result<Vec<(usize, String)>, (usize, String)> {
    // A byte-order mark would otherwise become part of the first key.
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);

    let mut out = Vec::new();
    let mut buf = String::new();
    let mut start_line = 1;
    let mut state = LineState::Complete;

    for (i, physical) in source.split_inclusive('\n').enumerate() {
        if buf.is_empty() {
            start_line = i + 1;
            // A whole-line comment can be skipped without scanning it.
            if physical.trim_start().starts_with('#') {
                continue;
            }
        }
        let from = buf.len();
        buf.push_str(physical);
        let (pos, next) = eval_end_state(state, &buf[from..]);
        state = next;

        match state {
            LineState::Complete => {
                let text = buf.trim_end_matches(['\n', '\r']).to_string();
                out.push((start_line, text));
                buf.clear();
                state = LineState::Complete;
            }
            // A trailing comment ends the logical line where it starts.
            LineState::Comment => {
                buf.truncate(from + pos);
                out.push((start_line, std::mem::take(&mut buf)));
                state = LineState::Complete;
            }
            // Still inside a quote or escape: keep reading.
            _ => {}
        }
    }

    if !buf.trim().is_empty() {
        return Err((start_line, "unterminated quote or escape".to_string()));
    }
    Ok(out)
}

/// Where the scanner is within a logical line, for deciding whether a newline
/// ends it.
#[derive(Clone, Copy)]
enum LineState {
    Complete,
    Escape,
    StrongOpen,
    StrongOpenEscape,
    WeakOpen,
    WeakOpenEscape,
    Comment,
    WhiteSpace,
}

fn eval_end_state(prev: LineState, buf: &str) -> (usize, LineState) {
    let mut state = prev;
    let mut pos = 0;

    for (i, c) in buf.char_indices() {
        pos = i;
        state = match state {
            LineState::WhiteSpace => match c {
                '#' => return (pos, LineState::Comment),
                '\\' => LineState::Escape,
                '"' => LineState::WeakOpen,
                '\'' => LineState::StrongOpen,
                _ => LineState::Complete,
            },
            LineState::Escape => LineState::Complete,
            LineState::Complete => match c {
                c if c.is_whitespace() && c != '\n' && c != '\r' => LineState::WhiteSpace,
                '\\' => LineState::Escape,
                '"' => LineState::WeakOpen,
                '\'' => LineState::StrongOpen,
                _ => LineState::Complete,
            },
            LineState::WeakOpen => match c {
                '\\' => LineState::WeakOpenEscape,
                '"' => LineState::Complete,
                _ => LineState::WeakOpen,
            },
            LineState::WeakOpenEscape => LineState::WeakOpen,
            LineState::StrongOpen => match c {
                '\\' => LineState::StrongOpenEscape,
                '\'' => LineState::Complete,
                _ => LineState::StrongOpen,
            },
            LineState::StrongOpenEscape => LineState::StrongOpen,
            LineState::Comment => unreachable!("a comment returns early"),
        };
    }
    (pos, state)
}

/// Parses one logical line into its `KEY`/value pair, or `None` for a blank or
/// comment line.
fn parse_line(
    line: &str,
    resolve: &dyn Fn(&str) -> Option<Value>,
) -> Result<Option<(String, Value)>, String> {
    let mut rest = line.trim_end();
    rest = skip_whitespace(rest);
    if rest.is_empty() || rest.starts_with('#') {
        return Ok(None);
    }

    let (mut key, mut after) = parse_key(rest)?;
    after = skip_whitespace(after);

    // `export` is either a prefix or a key in its own right.
    if key == "export" {
        match expect_equal(after) {
            Ok(next) => after = next,
            Err(_) => {
                let (k, a) = parse_key(after)?;
                key = k;
                after = expect_equal(skip_whitespace(a))?;
            }
        }
    } else {
        after = expect_equal(after)?;
    }
    after = skip_whitespace(after);

    if after.is_empty() || after.starts_with('#') {
        return Ok(Some((key, Value::default())));
    }
    Ok(Some((key, parse_value(after, resolve)?)))
}

fn parse_key(line: &str) -> Result<(String, &str), String> {
    if !line.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return Err(format!("expected a variable name, found {line:?}"));
    }
    let end = line
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
        .unwrap_or(line.len());
    Ok((line[..end].to_string(), &line[end..]))
}

fn expect_equal(line: &str) -> Result<&str, String> {
    line.strip_prefix('=')
        .ok_or_else(|| format!("expected `=` after the variable name, found {line:?}"))
}

fn skip_whitespace(line: &str) -> &str {
    line.trim_start()
}

/// How far into a `$…` reference the value scanner is.
#[derive(Eq, PartialEq)]
enum SubstitutionMode {
    None,
    /// A bare `$NAME`.
    Bare,
    /// A braced `${NAME}`.
    Braced,
}

/// Parses the value part of a line: quoting, escapes and substitution.
///
/// Single quotes are literal (no substitution, no escapes); double quotes
/// substitute and honour `\` escapes; unquoted values do both and end at
/// whitespace or a `#` comment. `\$` yields a literal `$`. `${secret:<name>}`
/// is the secret `<name>`, where substitution is.
fn parse_value(input: &str, resolve: &dyn Fn(&str) -> Option<Value>) -> Result<Value, String> {
    let mut strong_quote = false; // '
    let mut weak_quote = false; // "
    let mut escaped = false;
    let mut expecting_end = false;

    let mut output = Value::default();
    let mut mode = SubstitutionMode::None;
    let mut name = String::new();

    for c in input.chars() {
        if expecting_end {
            if c == ' ' || c == '\t' {
                continue;
            } else if c == '#' {
                break;
            }
            return Err(format!("unexpected {c:?} after the value ended"));
        } else if escaped {
            // The escapes a value may contain. An unknown one is an error
            // rather than a literal backslash, so a typo is not silently kept.
            match c {
                '\\' | '\'' | '"' | '$' | ' ' => output.push(c),
                'n' => output.push('\n'),
                _ => return Err(format!("unsupported escape `\\{c}`")),
            }
            escaped = false;
        } else if strong_quote {
            // Single quotes are literal: no escapes, no substitution.
            if c == '\'' {
                strong_quote = false;
            } else {
                output.push(c);
            }
        } else if mode != SubstitutionMode::None {
            // `_` is part of the name: `$DB_HOST` is one variable, not `$DB`
            // followed by literal `_HOST`.
            if c.is_alphanumeric() || c == '_' {
                name.push(c);
            } else {
                match mode {
                    SubstitutionMode::None => unreachable!("guarded above"),
                    SubstitutionMode::Bare => {
                        if c == '{' && name.is_empty() {
                            mode = SubstitutionMode::Braced;
                        } else {
                            substitute(resolve, &std::mem::take(&mut name), &mut output)?;
                            if c == '$' {
                                mode = SubstitutionMode::Bare;
                            } else {
                                mode = SubstitutionMode::None;
                                // Re-dispatch the terminator: it may close a
                                // quote or start an escape rather than be text.
                                if c == '"' && weak_quote {
                                    weak_quote = false;
                                } else if c == '\\' && weak_quote {
                                    escaped = true;
                                } else if !weak_quote && (c == ' ' || c == '\t') {
                                    expecting_end = true;
                                } else {
                                    output.push(c);
                                }
                            }
                        }
                    }
                    SubstitutionMode::Braced => {
                        if c == '}' {
                            mode = SubstitutionMode::None;
                            braced(resolve, &std::mem::take(&mut name), &mut output)?;
                        } else {
                            name.push(c);
                        }
                    }
                }
            }
        } else if c == '$' {
            mode = SubstitutionMode::Bare;
        } else if weak_quote {
            if c == '"' {
                weak_quote = false;
            } else if c == '\\' {
                escaped = true;
            } else {
                output.push(c);
            }
        } else if c == '\'' {
            strong_quote = true;
        } else if c == '"' {
            weak_quote = true;
        } else if c == '\\' {
            escaped = true;
        } else if c == ' ' || c == '\t' {
            expecting_end = true;
        } else {
            output.push(c);
        }
    }

    if mode == SubstitutionMode::Braced {
        return Err("unterminated `${`".to_string());
    }
    if strong_quote || weak_quote {
        return Err("unterminated quote".to_string());
    }
    substitute(resolve, &std::mem::take(&mut name), &mut output)?;
    if output.contains_nul() {
        return Err("the value holds a NUL byte, which no environment variable can".to_string());
    }
    Ok(output)
}

/// Appends what `$name` resolves to. An unknown name contributes nothing, as
/// in the shell.
fn substitute(
    resolve: &dyn Fn(&str) -> Option<Value>,
    name: &str,
    output: &mut Value,
) -> Result<(), String> {
    if name.is_empty() {
        return Ok(());
    }
    if let Some(value) = resolve(name) {
        output.append(&value);
    }
    Ok(())
}

/// Appends what `${name}` resolves to: the secret `<secret>` for
/// `secret:<secret>`, else as [`substitute`].
fn braced(
    resolve: &dyn Fn(&str) -> Option<Value>,
    name: &str,
    output: &mut Value,
) -> Result<(), String> {
    let Some(secret) = name.strip_prefix(SECRET_PREFIX) else {
        return substitute(resolve, name, output);
    };
    if !is_secret_name(secret) {
        return Err(format!(
            "`${{{name}}}` names no secret: a secret's name is letters, digits and `_`, \
             starting with a letter or `_`"
        ));
    }
    output.push_secret(secret.to_string());
    Ok(())
}

/// Whether `name` is a name an `.env` file can give a variable: letters,
/// digits, `_` and `.`, starting with a letter or `_`.
pub fn is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// `source`, an `.env` file's text, with the variable `name` set to `value`,
/// taken literally: nothing in it is substituted, `${secret:…}` included.
/// The rest of the file is kept as it was. Where the file already sets the
/// variable, the last place it does (the one that counts) is rewritten,
/// keeping an `export` before it; elsewhere a line is added at the end. Says
/// too whether the file set it already.
///
/// A file that does not parse is refused rather than edited, since where its
/// entries are is not known; the error says which line, but not what is on
/// it.
pub fn set(source: &str, name: &str, value: &str) -> Result<(String, bool), String> {
    if !is_name(name) {
        return Err(format!(
            "`{name}` is not a variable name: letters, digits, `_` and `.`, starting with a \
             letter or `_`"
        ));
    }
    if value.contains('\0') {
        return Err("the value holds a NUL byte, which no environment variable can".to_string());
    }
    let (bom, body) = match source.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", source),
    };
    // Where only, not what is wrong: the parser's message quotes the line,
    // which may hold another variable's value, and this error goes to
    // whoever asked to set this one.
    let entries = parse_entries(body, &Scope::EMPTY).map_err(|(line, _)| {
        format!("line {line} is not valid .env syntax, so the file was left as it is: fix it first")
    })?;
    let assignment = format!("{name}={}", quote(value));

    let Some(entry) = entries.iter().rev().find(|entry| entry.key == name) else {
        let mut out = source.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&assignment);
        out.push('\n');
        return Ok((out, false));
    };
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    let (first, last) = (entry.line - 1, entry.end_line - 1);
    let start = lines[first];
    let indent = &start[..start.len() - start.trim_start().len()];
    let export = match start.trim_start().strip_prefix("export") {
        Some(rest) if rest.starts_with([' ', '\t']) => "export ",
        _ => "",
    };
    let ending = match lines[last] {
        line if line.ends_with("\r\n") => "\r\n",
        line if line.ends_with('\n') => "\n",
        _ => "",
    };
    let mut out = String::from(bom);
    out.extend(lines[..first].iter().copied());
    out.push_str(&format!("{indent}{export}{assignment}{ending}"));
    out.extend(lines[last + 1..].iter().copied());
    Ok((out, true))
}

/// `value` as an `.env` file writes it to be read back as it is: bare where
/// nothing in it means anything, else in single quotes, which are literal,
/// else in double quotes with what means something there escaped.
fn quote(value: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-./:@+,=%~?&!*".contains(c);
    if value.chars().all(plain) {
        return value.to_string();
    }
    // A backslash is literal in single quotes, but would keep the line open
    // for the reader of lines, which takes it as an escape.
    if !value.contains(['\'', '\\', '\n', '\r']) {
        return format!("'{value}'");
    }
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '\\' | '"' | '$' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), Value::from(*v)))
            .collect()
    }

    fn parsed(source: &str) -> Vec<(String, Value)> {
        parse(source, &Scope::EMPTY).expect("parses")
    }

    fn value(source: &str) -> Value {
        let entries = parsed(source);
        assert_eq!(entries.len(), 1, "expected one entry: {entries:?}");
        entries[0].1.clone()
    }

    #[test]
    fn parses_keys_values_comments_and_export() {
        let entries = parsed(
            r#"
# a comment
KEY=value
export EXPORTED=1
QUOTED="a value"
LITERAL='a value'
EMPTY=
TRAILING=v # a trailing comment
"#,
        );
        assert_eq!(
            entries,
            vec![
                ("KEY".into(), "value".into()),
                ("EXPORTED".into(), "1".into()),
                ("QUOTED".into(), "a value".into()),
                ("LITERAL".into(), "a value".into()),
                ("EMPTY".into(), "".into()),
                ("TRAILING".into(), "v".into()),
            ]
        );
    }

    #[test]
    fn a_later_entry_can_reference_an_earlier_one() {
        assert_eq!(
            parsed("HOST=db.internal\nURL=postgres://$HOST/app\n"),
            vec![
                ("HOST".into(), "db.internal".into()),
                ("URL".into(), "postgres://db.internal/app".into()),
            ]
        );
    }

    #[test]
    fn a_bare_name_includes_underscores() {
        // A name runs through underscores, so this is one variable rather
        // than `$DB` followed by the literal text `_HOST`.
        assert_eq!(
            parsed("DB_HOST=db\nURL=postgres://$DB_HOST/app\n")[1].1,
            "postgres://db/app"
        );
        // Braces delimit the name explicitly, so text may follow it directly.
        assert_eq!(parsed("DB_HOST=db\nB=${DB_HOST}x\n")[1].1, "dbx");
    }

    #[test]
    fn a_dollar_can_be_escaped_and_single_quotes_are_literal() {
        let scope = Scope::EMPTY;
        // `\$` is a literal dollar, so no substitution happens.
        assert_eq!(parse("P=pa\\$$word\n", &scope).unwrap()[0].1, "pa$");
        // Single quotes suppress substitution entirely.
        assert_eq!(parse("P='pa$word'\n", &scope).unwrap()[0].1, "pa$word");
        // Double quotes substitute.
        let lower = map(&[("word", "s3cret")]);
        let scope = Scope {
            overrides: &BTreeMap::new(),
            lower: &lower,
        };
        assert_eq!(parse("P=\"pa$word\"\n", &scope).unwrap()[0].1, "pas3cret");
    }

    #[test]
    fn an_unknown_name_substitutes_to_nothing() {
        assert_eq!(value("A=[$NOPE]\n"), "[]");
    }

    #[test]
    fn a_value_may_span_lines_inside_quotes() {
        assert_eq!(value("KEY=\"line one\nline two\"\n"), "line one\nline two");
    }

    #[test]
    fn an_unterminated_quote_is_an_error() {
        let err = parse("KEY=\"unterminated\n", &Scope::EMPTY).unwrap_err();
        assert_eq!(err.0, 1, "should name the line");
        assert!(err.1.contains("unterminated"), "{err:?}");
    }

    #[test]
    fn a_nul_byte_in_a_value_is_an_error() {
        for source in ["KEY=a\0b\n", "KEY=\"a\0b\"\n", "KEY='a\0b'\n"] {
            let err = parse(source, &Scope::EMPTY).unwrap_err();
            assert!(err.1.contains("NUL"), "{source:?}: {err:?}");
        }
    }

    #[test]
    fn substitution_prefers_overrides_then_the_file_then_lower_files() {
        // The same name in all three layers: the value used is the one that
        // wins overall, so substitution never expands to a losing value.
        let overrides = map(&[("X", "from-cli")]);
        let lower = map(&[("X", "from-env")]);
        let scope = Scope {
            overrides: &overrides,
            lower: &lower,
        };
        assert_eq!(parse("Y=$X\n", &scope).unwrap()[0].1, "from-cli");

        // Without an override, the file's own definition beats the lower file.
        let scope = Scope {
            overrides: &BTreeMap::new(),
            lower: &lower,
        };
        assert_eq!(
            parse("X=from-local\nY=$X\n", &scope).unwrap()[1].1,
            "from-local"
        );

        // With neither, the lower file supplies it.
        assert_eq!(parse("Y=$X\n", &scope).unwrap()[0].1, "from-env");
    }

    fn secret(name: &str) -> Part {
        Part::Secret(name.to_string())
    }

    fn text(text: &str) -> Part {
        Part::Text(text.to_string())
    }

    #[test]
    fn a_secret_is_where_its_value_goes() {
        let url = value("URL=postgres://app:${secret:DbPassword}@db/app\n");
        assert_eq!(
            url.parts(),
            [
                text("postgres://app:"),
                secret("DbPassword"),
                text("@db/app")
            ]
        );
        assert_eq!(url.as_text(), None);
        assert_eq!(url.secrets().collect::<Vec<_>>(), ["DbPassword"]);
        assert_eq!(
            url.resolve(|name| (name == "DbPassword").then(|| "pw".to_string())),
            Ok("postgres://app:pw@db/app".to_string())
        );
        assert_eq!(url.resolve(|_| None), Err("DbPassword".to_string()));

        // Alone, quoted, and twice.
        assert_eq!(value("A=${secret:Key}\n").parts(), [secret("Key")]);
        assert_eq!(
            value("A=\"${secret:A} ${secret:B}\"\n").parts(),
            [secret("A"), text(" "), secret("B")]
        );
    }

    #[test]
    fn a_secret_is_text_where_nothing_is_substituted() {
        assert_eq!(value("A='${secret:Key}'\n"), "${secret:Key}");
        assert_eq!(value("A=\\${secret:Key}\n"), "${secret:Key}");
        // A bare `$secret` is the variable `secret`.
        assert_eq!(value("A=$secret:Key\n"), ":Key");
    }

    #[test]
    fn a_variable_reading_a_secret_brings_it_along() {
        let entries = parsed("PW=${secret:DbPassword}\nURL=postgres://app:$PW@db\n");
        assert_eq!(
            entries[1].1.parts(),
            [text("postgres://app:"), secret("DbPassword"), text("@db")]
        );
    }

    #[test]
    fn a_secret_needs_a_name() {
        for source in [
            "A=${secret:}\n",
            "A=${secret:my-key}\n",
            "A=${secret:1st}\n",
        ] {
            let err = parse(source, &Scope::EMPTY).unwrap_err();
            assert!(err.1.contains("names no secret"), "{source:?}: {err:?}");
        }
    }

    #[test]
    fn a_variable_is_set_as_it_is_read_back() {
        for written in [
            "plain",
            "",
            "https://example.com/a?b=c&d=e",
            "has space",
            "it's",
            "C:\\path\\to",
            "two\nlines",
            "$HOME and ${secret:Key}",
            "\"quoted\" # not a comment",
            "tab\there",
            "ünïcode",
            "ends with \\",
        ] {
            let (text, replaced) = set("", "A", written).unwrap();
            assert!(!replaced);
            assert_eq!(value(&text), written, "{written:?} as {text:?}");
            // And again over itself.
            let (again, replaced) = set(&text, "A", written).unwrap();
            assert!(replaced);
            assert_eq!(again, text);
        }
    }

    #[test]
    fn setting_a_variable_keeps_the_rest_of_the_file() {
        let source = "# the app's\nexport A=1 # one\n\nB=\"two\nlines\"\nC=3";
        let (text, replaced) = set(source, "B", "2").unwrap();
        assert!(replaced);
        assert_eq!(text, "# the app's\nexport A=1 # one\n\nB=2\nC=3");
        let (text, _) = set(&text, "A", "one").unwrap();
        assert_eq!(text, "# the app's\nexport A=one\n\nB=2\nC=3");
        let (text, replaced) = set(&text, "D", "4").unwrap();
        assert!(!replaced);
        assert_eq!(text, "# the app's\nexport A=one\n\nB=2\nC=3\nD=4\n");
        // The entry that counts is the last.
        let (text, _) = set("A=1\nA=2\r\n", "A", "3").unwrap();
        assert_eq!(text, "A=1\nA=3\r\n");
        let (text, _) = set("\u{feff}A=1\n", "A", "2").unwrap();
        assert_eq!(text, "\u{feff}A=2\n");
    }

    #[test]
    fn a_variable_is_not_set_where_it_cannot_be() {
        assert!(
            set("", "1A", "x")
                .unwrap_err()
                .contains("not a variable name")
        );
        assert!(
            set("", "A-B", "x")
                .unwrap_err()
                .contains("not a variable name")
        );
        assert!(set("", "A", "a\0b").unwrap_err().contains("NUL"));
        let err = set("A=ok\nB='sk_live_123\n", "C", "x").unwrap_err();
        assert!(err.starts_with("line 2 is not valid .env syntax"), "{err}");
        assert!(!err.contains("sk_live"), "{err}");
        let err = set("A=ok\nsk_live_123\n", "C", "x").unwrap_err();
        assert!(!err.contains("sk_live"), "{err}");
    }
}
