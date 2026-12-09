//! Checking an expression against the policy model.
//!
//! The `cel` crate parses CEL, and evaluates it, but checks no types: a
//! misspelled field is found only when an expression runs, and only on a
//! subject that reaches it. This walks the parsed expression instead, working
//! out what each part of it is from the policy model, and reports what cannot
//! work on any subject: a name nothing binds, a field a message does not have,
//! a function there is not, an enum compared with a string, a condition that
//! is not true or false. What it cannot know until the expression runs
//! (`dyn`) it lets pass.

use std::collections::{BTreeMap, HashMap, HashSet};

use cel::common::ast::{CallExpr, Expr, IdedExpr, LiteralValue, SelectExpr, operators};

use crate::schema::{Schema, Subject, Ty, short_name};

/// What is wrong with an expression, and where: the character offset in it
/// of the part that is wrong, when the parser recorded one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExprProblem {
    pub message: String,
    pub offset: Option<u32>,
}

/// Parses `source` and works out what it is, given what `vars` binds. The
/// problems found, if any.
pub fn check(source: &str, vars: &BTreeMap<String, Ty>) -> Result<Ty, Vec<ExprProblem>> {
    let program = compile(source)?;
    check_program(&program, vars).map(|checked| checked.ty)
}

/// Parses `source`, as the checker and the evaluator both do.
pub fn compile(source: &str) -> Result<cel::Program, Vec<ExprProblem>> {
    crate::eval::env().compile(source).map_err(|errors| {
        errors
            .errors
            .iter()
            .map(|e| ExprProblem {
                message: e.msg.clone(),
                offset: column_offset(source, e.pos),
            })
            .collect()
    })
}

/// What a checked expression is, and which of its parts read a tag.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub ty: Ty,
    /// The ids of the parts that read a tag (`self.tags.data`,
    /// `self.tags['data']`): a tag a subject lacks reads as the empty string,
    /// not as CEL's missing-key error, so the evaluator reads these itself.
    pub tag_reads: HashSet<u64>,
    /// What each part of the expression is, by its id.
    pub types: HashMap<u64, Ty>,
    /// Where each part starts in the expression, as a character offset, by
    /// its id. A field selection starts at its `.`.
    pub offsets: HashMap<u64, u32>,
}

/// Works out what `program` is, given what `vars` binds.
pub fn check_program(
    program: &cel::Program,
    vars: &BTreeMap<String, Ty>,
) -> Result<Checked, Vec<ExprProblem>> {
    let mut checker = Checker {
        schema: Schema::policy(),
        vars,
        locals: Vec::new(),
        problems: Vec::new(),
        info: program.source_info(),
        tag_reads: HashSet::new(),
        types: HashMap::new(),
        offsets: HashMap::new(),
    };
    let ty = checker.ty(program.expression());
    if checker.problems.is_empty() {
        Ok(Checked {
            ty,
            tag_reads: checker.tag_reads,
            types: checker.types,
            offsets: checker.offsets,
        })
    } else {
        Err(checker.problems)
    }
}

/// The character offset of a parser's (line, column), both from 1.
fn column_offset(source: &str, (line, column): (isize, isize)) -> Option<u32> {
    if line < 1 || column < 1 {
        return None;
    }
    let before: usize = source
        .split_inclusive('\n')
        .take(line as usize - 1)
        .map(|l| l.chars().count())
        .sum();
    Some((before + column as usize - 1) as u32)
}

struct Checker<'a> {
    schema: &'a Schema,
    vars: &'a BTreeMap<String, Ty>,
    /// The variables comprehensions bind, innermost last.
    locals: Vec<(String, Ty)>,
    problems: Vec<ExprProblem>,
    info: &'a cel::common::ast::SourceInfo,
    /// See [`Checked::tag_reads`].
    tag_reads: HashSet<u64>,
    /// See [`Checked::types`].
    types: HashMap<u64, Ty>,
    /// See [`Checked::offsets`].
    offsets: HashMap<u64, u32>,
}

impl Checker<'_> {
    fn problem(&mut self, at: &IdedExpr, message: String) -> Ty {
        // A field selection is recorded at its `.`: point at the field.
        let after_dot = u32::from(matches!(at.expr, Expr::Select(_)));
        self.problems.push(ExprProblem {
            message,
            offset: self
                .info
                .offset_for(at.id)
                .map(|(start, _)| start + after_dot),
        });
        Ty::Dyn
    }

    fn ty(&mut self, e: &IdedExpr) -> Ty {
        let ty = self.ty_of(e);
        self.types.insert(e.id, ty.clone());
        if let Some((start, _)) = self.info.offset_for(e.id) {
            self.offsets.insert(e.id, start);
        }
        ty
    }

    fn ty_of(&mut self, e: &IdedExpr) -> Ty {
        match &e.expr {
            Expr::Unspecified => Ty::Dyn,
            Expr::Literal(lit) => match lit {
                LiteralValue::Boolean(_) => Ty::Bool,
                LiteralValue::Bytes(_) => Ty::Bytes,
                LiteralValue::Double(_) => Ty::Double,
                LiteralValue::Int(_) => Ty::Int,
                LiteralValue::Null => Ty::Null,
                LiteralValue::String(_) => Ty::String,
                LiteralValue::UInt(_) => Ty::Uint,
            },
            Expr::Ident(name) => self.ident(e, name),
            Expr::Select(select) => self.select(e, select),
            Expr::Call(call) => self.call(e, call),
            Expr::List(list) => {
                let mut elem: Option<Ty> = None;
                for element in &list.elements {
                    let ty = self.ty(element);
                    elem = Some(match elem {
                        None => ty,
                        Some(prev) => Ty::join(prev, ty),
                    });
                }
                Ty::List(Box::new(elem.unwrap_or(Ty::Dyn)))
            }
            Expr::Map(map) => {
                let (mut key, mut value): (Option<Ty>, Option<Ty>) = (None, None);
                for entry in &map.entries {
                    if let cel::common::ast::EntryExpr::MapEntry(entry) = &entry.expr {
                        let k = self.ty(&entry.key);
                        let v = self.ty(&entry.value);
                        key = Some(key.map_or(k.clone(), |prev| Ty::join(prev, k)));
                        value = Some(value.map_or(v.clone(), |prev| Ty::join(prev, v)));
                    }
                }
                Ty::Map(
                    Box::new(key.unwrap_or(Ty::Dyn)),
                    Box::new(value.unwrap_or(Ty::Dyn)),
                )
            }
            Expr::Struct(s) => self.problem(
                e,
                format!(
                    "cannot construct message `{} {{…}}` in a policy",
                    s.type_name
                ),
            ),
            Expr::Comprehension(c) => {
                let range = self.ty(&c.iter_range);
                let (first, second) = match &range {
                    Ty::List(elem) => (Ty::Int, (**elem).clone()),
                    Ty::Map(key, value) => ((**key).clone(), (**value).clone()),
                    Ty::Dyn => (Ty::Dyn, Ty::Dyn),
                    other => {
                        let message =
                            format!("cannot iterate over {}; expected a list or map", an(other));
                        self.problem(&c.iter_range, message);
                        (Ty::Dyn, Ty::Dyn)
                    }
                };
                // With one variable, a list binds its elements, a map its
                // keys; with two, the index or key, then the value.
                let iter = match (&c.iter_var2, &range) {
                    (None, Ty::List(_)) => second.clone(),
                    _ => first,
                };
                let accu = self.ty(&c.accu_init);
                let depth = self.locals.len();
                self.locals.push((c.iter_var.clone(), iter));
                if let Some(var2) = &c.iter_var2 {
                    self.locals.push((var2.clone(), second));
                }
                self.locals.push((c.accu_var.clone(), accu));
                self.ty(&c.loop_cond);
                self.ty(&c.loop_step);
                let result = self.ty(&c.result);
                self.locals.truncate(depth);
                result
            }
        }
    }

    fn ident(&mut self, e: &IdedExpr, name: &str) -> Ty {
        if let Some((_, ty)) = self.locals.iter().rev().find(|(n, _)| n == name) {
            return ty.clone();
        }
        if let Some(ty) = self.vars.get(name) {
            return ty.clone();
        }
        if let Some(full) = self.schema.resolve_type(name) {
            return Ty::TypeName(full);
        }
        let known: Vec<&str> = self.vars.keys().map(String::as_str).collect();
        // A kind of subject's name, as a policy might write for its subject.
        if Subject::named(name).is_some() {
            return self.problem(
                e,
                format!(
                    "unknown name `{name}`; use `self` to refer to the policy subject \
                     (e.g. `self.{}` instead of `{name}.…`)",
                    match name {
                        "resource_link" => "resource",
                        "service_link" => "caller",
                        "subscription_link" => "topic",
                        "exposure_link" => "gateway",
                        _ => "name",
                    }
                ),
            );
        }
        let mut message = format!("unknown name `{name}`");
        if let Some(close) = closest(name, known.iter().copied()) {
            message.push_str(&format!("; did you mean `{close}`?"));
        } else {
            message.push_str(&format!(
                "; available variables are {}",
                known
                    .iter()
                    .map(|k| format!("`{k}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        self.problem(e, message)
    }

    fn select(&mut self, e: &IdedExpr, select: &SelectExpr) -> Ty {
        let operand = self.ty(&select.operand);
        let field = select.field.as_str();
        let ty = match &operand {
            Ty::Message(name) => {
                let message = &self.schema.messages[name];
                match message.fields.get(field) {
                    Some(ty) => ty.clone(),
                    None => {
                        let mut text = format!("{} has no field `{field}`", short_name(name));
                        if let Some(close) =
                            closest(field, message.fields.keys().map(String::as_str))
                        {
                            text.push_str(&format!("; did you mean `{close}`?"));
                        }
                        return self.problem(e, text);
                    }
                }
            }
            Ty::Subject(subjects) => match self.subject_field(e, subjects, field) {
                Some(ty) => ty,
                None => return Ty::Dyn,
            },
            // `tags.data`: a map's key, written as a field. The model's maps
            // of strings to strings are its tags.
            Ty::Map(key, value) if **key == Ty::String || **key == Ty::Dyn => {
                if !select.test && is_tags(&operand) {
                    self.tag_reads.insert(e.id);
                }
                (**value).clone()
            }
            Ty::TypeName(name) => {
                if let Some(values) = self.schema.enums.get(name) {
                    if values.iter().any(|v| v == field) {
                        return if select.test {
                            self.problem(e, "`has()` takes a field, not an enum value".into())
                        } else {
                            Ty::Enum(name.clone())
                        };
                    }
                    let mut text = format!("{} has no value `{field}`", short_name(name));
                    if let Some(close) = closest(field, values.iter().map(String::as_str)) {
                        text.push_str(&format!("; did you mean `{close}`?"));
                    }
                    return self.problem(e, text);
                }
                let nested = format!("{name}.{field}");
                if self.schema.messages.contains_key(&nested)
                    || self.schema.enums.contains_key(&nested)
                {
                    return Ty::TypeName(nested);
                }
                return self.problem(e, format!("{} has no type `{field}`", short_name(name)));
            }
            Ty::Dyn => Ty::Dyn,
            other => {
                return self.problem(
                    e,
                    format!("{} has no fields (cannot access `{field}`)", an(other)),
                );
            }
        };
        if select.test { Ty::Bool } else { ty }
    }

    /// A field of the subject of a policy naming several kinds of subject:
    /// one they all have, of the same type. `None` when it is not, which is
    /// reported, saying which kinds have it.
    fn subject_field(&mut self, e: &IdedExpr, subjects: &[Subject], field: &str) -> Option<Ty> {
        let mut by_kind: Vec<(Subject, Option<&Ty>)> = Vec::new();
        for s in subjects {
            by_kind.push((*s, self.schema.messages[&s.message()].fields.get(field)));
        }
        let shared = self.schema.shared_fields(subjects);
        let have: Vec<Subject> = by_kind
            .iter()
            .filter(|(_, t)| t.is_some())
            .map(|(s, _)| *s)
            .collect();
        let lack: Vec<Subject> = by_kind
            .iter()
            .filter(|(_, t)| t.is_none())
            .map(|(s, _)| *s)
            .collect();
        let shared_list = if shared.is_empty() {
            "they share no fields".to_string()
        } else {
            format!(
                "shared fields are {}",
                and_list(shared.keys().map(|k| format!("`{k}`")))
            )
        };
        if have.is_empty() {
            let mut message = format!("none of this policy's subjects have a field `{field}`");
            if let Some(close) = closest(field, shared.keys().map(String::as_str)) {
                message.push_str(&format!("; did you mean `{close}`?"));
            } else {
                message.push_str(&format!("; {shared_list}"));
            }
            self.problem(e, message);
            return None;
        }
        if !lack.is_empty() {
            self.problem(
                e,
                format!(
                    "`{field}` is not present on all subjects ({} {} it, {} {}); {shared_list}. \
                     To access `{field}`, target only {}",
                    and_list(have.iter().map(|s| s.name().to_string())),
                    if have.len() == 1 { "has" } else { "have" },
                    and_list(lack.iter().map(|s| s.name().to_string())),
                    if lack.len() == 1 { "doesn't" } else { "don't" },
                    and_list(have.iter().map(|s| s.name().to_string())),
                ),
            );
            return None;
        }
        let first = by_kind[0].1.cloned().unwrap_or(Ty::Dyn);
        if by_kind.iter().all(|(_, t)| *t == Some(&first)) {
            return Some(first);
        }
        // The same name, of different types.
        let mut kinds: Vec<(String, Vec<Subject>)> = Vec::new();
        for (s, t) in &by_kind {
            let ty = an(t.expect("every kind has it"));
            match kinds.iter_mut().find(|(k, _)| *k == ty) {
                Some((_, subjects)) => subjects.push(*s),
                None => kinds.push((ty, vec![*s])),
            }
        }
        self.problem(
            e,
            format!(
                "`{field}` has different types across subjects ({}); {shared_list}",
                and_list(kinds.iter().map(|(ty, subjects)| format!(
                    "{ty} for {}",
                    and_list(subjects.iter().map(|s| s.name().to_string()))
                )))
            ),
        );
        None
    }

    fn call(&mut self, e: &IdedExpr, call: &CallExpr) -> Ty {
        let target = call.target.as_deref().map(|t| self.ty(t));
        let args: Vec<Ty> = call.args.iter().map(|a| self.ty(a)).collect();
        let name = call.func_name.as_str();
        match (name, target.as_ref(), args.as_slice()) {
            (operators::LOGICAL_AND | operators::LOGICAL_OR, None, [a, b]) => {
                self.require_bool(&call.args[0], a, name);
                self.require_bool(&call.args[1], b, name);
                Ty::Bool
            }
            (operators::LOGICAL_NOT, None, [a]) => {
                self.require_bool(&call.args[0], a, "!");
                Ty::Bool
            }
            (operators::NOT_STRICTLY_FALSE, None, [_]) => Ty::Bool,
            (operators::CONDITIONAL, None, [cond, a, b]) => {
                self.require_bool(&call.args[0], cond, "?:");
                Ty::join(a.clone(), b.clone())
            }
            (operators::EQUALS | operators::NOT_EQUALS, None, [a, b]) => {
                self.comparable(e, call, a, b);
                Ty::Bool
            }
            (
                operators::LESS
                | operators::LESS_EQUALS
                | operators::GREATER
                | operators::GREATER_EQUALS,
                None,
                [a, b],
            ) => {
                let ordered = |t: &Ty| {
                    t.is_numeric()
                        || matches!(
                            t,
                            Ty::String | Ty::Bytes | Ty::Duration | Ty::Timestamp | Ty::Dyn
                        )
                        || matches!(t, Ty::Enum(_))
                };
                let same_family =
                    a == b || (a.is_numeric() && b.is_numeric()) || *a == Ty::Dyn || *b == Ty::Dyn;
                if !ordered(a) || !ordered(b) || !same_family {
                    self.problem(
                        e,
                        format!("cannot compare {} and {} for ordering", an(a), an(b)),
                    );
                }
                Ty::Bool
            }
            (operators::IN, None, [elem, container]) => {
                match container {
                    Ty::List(inner) | Ty::Map(inner, _) => {
                        if !compatible(elem, inner) {
                            self.problem(
                                e,
                                format!(
                                    "cannot search for {} in a collection of {inner}",
                                    an(elem)
                                ),
                            );
                        }
                    }
                    Ty::Dyn => {}
                    other => {
                        self.problem(e, format!("`in` requires a list or map, not {}", an(other)));
                    }
                }
                Ty::Bool
            }
            (operators::INDEX, None, [container, index]) => match container {
                Ty::List(elem) => {
                    if !matches!(index, Ty::Int | Ty::Uint | Ty::Dyn) {
                        self.problem(e, format!("list index must be an int, not {}", an(index)));
                    }
                    (**elem).clone()
                }
                Ty::Map(_, value) => {
                    if is_tags(container) {
                        self.tag_reads.insert(e.id);
                    }
                    (**value).clone()
                }
                Ty::Dyn => Ty::Dyn,
                other => self.problem(e, format!("cannot index into {}", an(other))),
            },
            (operators::ADD, None, [a, b]) if a == b => match a {
                Ty::List(_) => a.clone(),
                Ty::Int | Ty::Uint | Ty::Double | Ty::String | Ty::Bytes | Ty::Duration => {
                    a.clone()
                }
                _ => Ty::Dyn,
            },
            (operators::ADD, None, [Ty::List(_), Ty::List(_)]) => Ty::List(Box::new(Ty::Dyn)),
            (
                operators::ADD
                | operators::SUBSTRACT
                | operators::MULTIPLY
                | operators::DIVIDE
                | operators::MODULO,
                None,
                [a, b],
            ) => {
                if a == b && a.is_numeric() {
                    a.clone()
                } else {
                    Ty::Dyn
                }
            }
            (operators::NEGATE, None, [a]) => a.clone(),
            (operators::OPT_INDEX | operators::OPT_SELECT, _, _) => Ty::Dyn,
            _ => self.function(e, name, target, &args),
        }
    }

    /// A function call, by its name and whether it is called on a value.
    fn function(&mut self, e: &IdedExpr, name: &str, target: Option<Ty>, args: &[Ty]) -> Ty {
        let ty = match (name, target.is_some()) {
            // CEL's standard functions.
            ("size", _) => Some(Ty::Int),
            ("contains" | "startsWith" | "endsWith" | "matches", _) => Some(Ty::Bool),
            ("int", false) => Some(Ty::Int),
            ("uint", false) => Some(Ty::Uint),
            ("double", false) => Some(Ty::Double),
            ("string", false) => Some(Ty::String),
            ("bool", false) => Some(Ty::Bool),
            ("bytes", false) => Some(Ty::Bytes),
            ("duration", false) => Some(Ty::Duration),
            ("timestamp", false) => Some(Ty::Timestamp),
            ("dyn" | "type", false) => Some(Ty::Dyn),
            // The strings extension's.
            ("lowerAscii" | "upperAscii" | "trim" | "replace" | "substring" | "charAt", true) => {
                Some(Ty::String)
            }
            ("indexOf" | "lastIndexOf", true) => Some(Ty::Int),
            ("split", true) => Some(Ty::List(Box::new(Ty::String))),
            ("join", true) => Some(Ty::String),
            // The host's: see `encore.policy.v1`.
            ("within", false) => {
                self.arguments(e, name, args, &[Ty::String, message("Domain")]);
                Some(Ty::Bool)
            }
            ("glob", false) => {
                self.arguments(e, name, args, &[Ty::String, Ty::String]);
                Some(Ty::Bool)
            }
            ("reaches", false) => {
                self.arguments(e, name, args, &[message("Service")]);
                Some(Ty::List(Box::new(message("Resource"))))
            }
            _ => None,
        };
        match ty {
            Some(ty) => ty,
            None => {
                let how = if target.is_some() {
                    "method"
                } else {
                    "function"
                };
                self.problem(e, format!("unknown {how} `{name}`"))
            }
        }
    }

    fn arguments(&mut self, e: &IdedExpr, name: &str, got: &[Ty], want: &[Ty]) {
        if got.len() != want.len() {
            self.problem(
                e,
                format!(
                    "`{name}` expects {} arguments, got {}",
                    want.len(),
                    got.len()
                ),
            );
            return;
        }
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            if !compatible(g, w) {
                self.problem(
                    e,
                    format!(
                        "argument {} of `{name}` must be {}, not {}",
                        i + 1,
                        an(w),
                        an(g)
                    ),
                );
            }
        }
    }

    fn require_bool(&mut self, at: &IdedExpr, ty: &Ty, op: &str) {
        if !matches!(ty, Ty::Bool | Ty::Dyn) {
            let op = op.trim_matches('_');
            self.problem(at, format!("`{op}` requires a bool, not {}", an(ty)));
        }
    }

    fn comparable(&mut self, e: &IdedExpr, call: &CallExpr, a: &Ty, b: &Ty) {
        if compatible(a, b) {
            return;
        }
        // The likeliest mistake: an enum compared with its value's name.
        for (enum_ty, other) in [(a, &call.args[1]), (b, &call.args[0])] {
            if let (Ty::Enum(name), Expr::Literal(LiteralValue::String(s))) = (enum_ty, &other.expr)
            {
                let written = s.inner();
                let short = short_name(name);
                let values = self.schema.enums.get(name);
                let hint = if values.is_some_and(|v| v.iter().any(|v| v == written)) {
                    format!("write {short}.{written}")
                } else {
                    // The first value is the unspecified one.
                    let example = values.and_then(|v| v.get(1)).map_or("…", String::as_str);
                    format!("write one of its values, like {short}.{example}")
                };
                self.problem(
                    e,
                    format!(
                        "cannot compare {} with string \"{written}\"; {hint}",
                        an(enum_ty)
                    ),
                );
                return;
            }
        }
        self.problem(
            e,
            format!(
                "cannot compare {} with {}; values of these types are never equal",
                an(a),
                an(b)
            ),
        );
    }
}

/// Whether a map is tags: the model's only maps of strings to strings.
fn is_tags(ty: &Ty) -> bool {
    matches!(ty, Ty::Map(key, value) if **key == Ty::String && **value == Ty::String)
}

/// A type with its article: "an int", "a Resource".
pub(crate) fn an(ty: &Ty) -> String {
    let text = ty.to_string();
    let vowel = text.starts_with(['a', 'e', 'i', 'o', 'A', 'E', 'I', 'O']);
    format!("{} {text}", if vowel { "an" } else { "a" })
}

fn message(name: &str) -> Ty {
    Ty::Message(format!("{}.{name}", crate::schema::PACKAGE))
}

/// Whether values of these types can be equal.
fn compatible(a: &Ty, b: &Ty) -> bool {
    match (a, b) {
        (Ty::Dyn, _) | (_, Ty::Dyn) => true,
        (a, b) if a.is_numeric() && b.is_numeric() => true,
        (Ty::Null, Ty::Message(_) | Ty::Duration | Ty::Timestamp)
        | (Ty::Message(_) | Ty::Duration | Ty::Timestamp, Ty::Null) => true,
        (Ty::List(a), Ty::List(b)) => compatible(a, b),
        (Ty::Map(ak, av), Ty::Map(bk, bv)) => compatible(ak, bk) && compatible(av, bv),
        (a, b) => a == b,
    }
}

/// `a`, `a and b`, `a, b and c`.
fn and_list(items: impl Iterator<Item = String>) -> String {
    let items: Vec<String> = items.collect();
    match items.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// The candidate nearest `name` by edit distance, if it is near enough to
/// have been meant.
fn closest<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    candidates
        .map(|c| (distance(name, c), c))
        .filter(|(d, c)| *d <= (c.len().max(name.len()) / 3).max(1))
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

/// The edits turning `a` into `b`: inserting, removing or changing a
/// character, or swapping two beside each other.
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j - 1] + cost)
                .min(d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Subject, variables};

    fn ok(source: &str, subjects: &[Subject]) -> Ty {
        check(source, &variables(subjects)).unwrap_or_else(|p| panic!("{source}: {p:#?}"))
    }

    fn fails(source: &str, subjects: &[Subject]) -> String {
        match check(source, &variables(subjects)) {
            Ok(ty) => panic!("{source} checked as {ty}"),
            Err(problems) => problems[0].message.clone(),
        }
    }

    #[test]
    fn checks_what_policies_write() {
        let link = &[Subject::ResourceLink];
        for source in [
            "self.resource.effective_tags.data == 'pci'",
            "'billing/payments' in self.service.domain.ancestry",
            "self.access >= Access.WRITE",
            "self.resource.kind == Resource.Kind.POSTGRES_DATABASE",
            "self.operations.all(op, op == Operation.POSTGRES_READ)",
            "has(self.resource.pubsub_subscription) && \
             self.resource.pubsub_subscription.message_retention <= duration('72h')",
            "!self.crossing.enters.exists(d, d.tags.sealed == 'true')",
            "within(domain.id, self.service.domain)",
            "reaches(self.service).exists(r, has(r.tags.data))",
            "size(app.services) > 0 && app.services['billing'].serves_traffic",
        ] {
            assert_eq!(ok(source, link), Ty::Bool, "{source}");
        }
        assert_eq!(
            ok(
                "self.crossing.common.id",
                &[Subject::ResourceLink, Subject::ServiceLink]
            ),
            Ty::String
        );
    }

    #[test]
    fn reports_what_cannot_work() {
        let link = &[Subject::ResourceLink];
        let cases = [
            (
                "self.resource.domian.id == 'billing'",
                "Resource has no field `domian`; did you mean `domain`?",
            ),
            (
                "self.resource.lables.data == 'pci'",
                "Resource has no field `lables`",
            ),
            (
                "slef.access == Access.READ",
                "unknown name `slef`; did you mean `self`?",
            ),
            (
                "resource_link.access == Access.READ",
                "unknown name `resource_link`; use `self` to refer to the policy subject (e.g. `self.resource` instead of `resource_link.…`)",
            ),
            (
                "self.resource.kind == 'POSTGRES_DATABASE'",
                "cannot compare a Resource.Kind with string \"POSTGRES_DATABASE\"; write Resource.Kind.POSTGRES_DATABASE",
            ),
            (
                "self.access == Access.WRTE",
                "Access has no value `WRTE`; did you mean `WRITE`?",
            ),
            (
                "self.service.name == 1",
                "cannot compare a string with an int; values of these types are never equal",
            ),
            (
                "self.service.name && true",
                "`&&` requires a bool, not a string",
            ),
            ("shout(self.service.name)", "unknown function `shout`"),
            (
                "self.service.name.id == ''",
                "a string has no fields (cannot access `id`)",
            ),
            (
                "within(self.service.domain)",
                "`within` expects 2 arguments, got 1",
            ),
        ];
        for (source, want) in cases {
            let got = fails(source, link);
            assert!(got.contains(want), "{source}:\n  got  {got}\n  want {want}");
        }
        assert!(check("self.service.name ==", &variables(link)).is_err());

        // Several kinds of subject share what they all have.
        let things = &[Subject::Service, Subject::Frontend, Subject::Resource];
        assert_eq!(ok("self.effective_tags.data == 'pci'", things), Ty::Bool);
        let got = fails("self.kind == Resource.Kind.BUCKET", things);
        assert_eq!(
            got,
            "`kind` is not present on all subjects (resource has it, service and frontend \
             don't); shared fields are `doc`, `domain`, `effective_tags`, `location`, `name` and \
             `tags`. To access `kind`, target only resource"
        );
        let got = fails("self.domian.id == ''", things);
        assert_eq!(
            got,
            "none of this policy's subjects have a field `domian`; did you mean `domain`?"
        );
        // `service` is a Service on an endpoint, a string on a frontend.
        let got = fails("has(self.service)", &[Subject::Endpoint, Subject::Frontend]);
        assert!(
            got.starts_with(
                "`service` has different types across subjects (a Service for endpoint and a \
                 string for frontend)"
            ),
            "{got}"
        );
        let links = &[Subject::ResourceLink, Subject::ServiceLink];
        let got = fails("self.resource.id == ''", links);
        assert!(
            got.contains("shared fields are `crossing` and `locations`"),
            "{got}"
        );
    }

    #[test]
    fn a_problem_points_into_the_expression() {
        let problems = check(
            "self.resource.lables == {}",
            &variables(&[Subject::ResourceLink]),
        )
        .unwrap_err();
        let offset = problems[0].offset.expect("an offset");
        assert_eq!(offset, 14, "the `l` of `lables`");
    }
}
