//! Why a subject breaks a policy: which fields its expressions read, and what
//! they were, that made `require` false (and `match` true).
//!
//! The expression is walked the way it decided: through `&&`, `||`, `!`,
//! `?:`, and the `all` and `exists` macros, evaluating each part again in the
//! subject's scope, down to the parts that decided it. Each field those read
//! is a reason, with its value and the part of the app it belongs to: a
//! [`Source`] the caller can map to where in the code it comes from.

use std::collections::{BTreeMap, HashMap};

use cel::common::ast::{ComprehensionExpr, Expr, LiteralValue, operators};
use cel::{Context, Value};

use super::{Expression, TAG, map_get, write};
use crate::check::Checked;
use crate::schema::{Schema, Ty, short_name};

/// At most this many reasons for one violation, and elements of one list.
const MAX_REASONS: usize = 6;
const MAX_ELEMENTS: usize = 3;

/// What a reason explains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    /// Why `require` is false: what breaks the policy.
    Breaks,
    /// Why `match` is true: why the policy applies.
    Applies,
}

/// One field an expression read that decided it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    pub side: Side,
    /// The field, as an expression: `self.resource.effective_tags.data`,
    /// `self.operations[1]`.
    pub path: String,
    /// Where the expression reads it: the range of characters, in the
    /// expression's text, of what reads it. `op.kind` for a field of an
    /// element `op` of `self.operations`, so not always [`Reason::path`].
    pub span: Option<(u32, u32)>,
    /// What it was, in words: `WRITE`, `"pci"`, `no domain`, `domain
    /// billing`, `no "data" tag`, `not set`.
    pub value: String,
    /// The part of the app it belongs to, if any: where it comes from.
    pub source: Option<Source>,
}

/// A field of one part of the app: what a reason read, to trace to the code.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Source {
    pub entity: EntityRef,
    /// The field within it, dotted: `effective_tags.data`, `access`,
    /// `operations.1`. Empty for the whole of it.
    pub field: String,
}

/// A part of the app, as a reason's value names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EntityRef {
    Domain(String),
    Service(String),
    Frontend(String),
    Gateway(String),
    Resource(String),
    Endpoint {
        service: String,
        name: String,
    },
    ResourceLink {
        service: String,
        resource: String,
    },
    ServiceLink {
        caller: String,
        callee: String,
    },
    SubscriptionLink {
        service: String,
        topic: String,
    },
    ExposureLink {
        gateway: String,
        service: String,
        endpoint: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Var(String),
    Field(String),
    Key(String),
    Index(usize),
}

/// An expression of a policy: what runs, what the checker made of it, and
/// its text.
pub(super) struct Part<'a> {
    pub expression: &'a Expression,
    pub checked: &'a Checked,
    pub source: &'a str,
}

/// Why `part` came out `value` for the subject `ctx` binds as `self`, whose
/// message is `self_ty`. `vars` are the variables' types.
pub(super) fn explain(
    ctx: &Context,
    side: Side,
    part: Part,
    value: bool,
    vars: &BTreeMap<String, Ty>,
    self_ty: Ty,
) -> Vec<Reason> {
    let mut explainer = Explainer {
        types: &part.checked.types,
        offsets: &part.checked.offsets,
        source: part.source.chars().collect(),
        vars,
        self_ty,
        side,
        bindings: Vec::new(),
        reasons: Vec::new(),
    };
    explainer.why(part.expression, ctx, value);
    explainer.reasons
}

struct Explainer<'a> {
    types: &'a HashMap<u64, Ty>,
    offsets: &'a HashMap<u64, u32>,
    /// The expression's text, by character.
    source: Vec<char>,
    vars: &'a BTreeMap<String, Ty>,
    self_ty: Ty,
    side: Side,
    /// Each comprehension variable in scope: the field its element is, if
    /// the list it goes through is one, and its type.
    bindings: Vec<(String, Option<Vec<Step>>, Ty)>,
    reasons: Vec<Reason>,
}

fn eval_bool(e: &Expression, ctx: &Context) -> Option<bool> {
    match ctx.resolve(e) {
        Ok(Value::Bool(b)) => Some(b),
        _ => None,
    }
}

impl Explainer<'_> {
    /// Why `e` came out `value`.
    fn why(&mut self, e: &Expression, ctx: &Context, value: bool) {
        if self.reasons.len() >= MAX_REASONS {
            return;
        }
        match &e.expr {
            Expr::Call(call) if call.target.is_none() => {
                match (call.func_name.as_str(), call.args.as_slice()) {
                    (operators::LOGICAL_AND, [a, b]) => {
                        // False: whichever part is false. True: both.
                        for part in [a, b] {
                            if value || eval_bool(part, ctx) == Some(false) {
                                self.why(part, ctx, value);
                            }
                        }
                        return;
                    }
                    (operators::LOGICAL_OR, [a, b]) => {
                        // False: both. True: the first part that is.
                        for part in [a, b] {
                            if !value {
                                self.why(part, ctx, false);
                            } else if eval_bool(part, ctx) == Some(true) {
                                self.why(part, ctx, true);
                                break;
                            }
                        }
                        return;
                    }
                    (operators::LOGICAL_NOT, [a]) => return self.why(a, ctx, !value),
                    (operators::NOT_STRICTLY_FALSE, [a]) => return self.why(a, ctx, value),
                    (operators::CONDITIONAL, [cond, then, otherwise]) => {
                        self.leaf(cond, ctx);
                        let taken = if eval_bool(cond, ctx) == Some(true) {
                            then
                        } else {
                            otherwise
                        };
                        return self.why(taken, ctx, value);
                    }
                    _ => {}
                }
            }
            Expr::Comprehension(c) if self.comprehension(c, ctx, value) => return,
            _ => {}
        }
        self.leaf(e, ctx);
    }

    /// An `all` or `exists`: the elements that decided it. False when `c` is
    /// another comprehension, for the caller to take as a whole.
    fn comprehension(&mut self, c: &ComprehensionExpr, ctx: &Context, value: bool) -> bool {
        let Expr::Literal(LiteralValue::Boolean(init)) = &c.accu_init.expr else {
            return false;
        };
        let Expr::Call(step) = &c.loop_step.expr else {
            return false;
        };
        let pred = match (step.func_name.as_str(), step.args.as_slice()) {
            (operators::LOGICAL_AND | operators::LOGICAL_OR, [acc, pred]) if matches!(&acc.expr, Expr::Ident(n) if *n == c.accu_var) => {
                pred
            }
            _ => return false,
        };
        let all = *init.inner() && step.func_name == operators::LOGICAL_AND;
        let exists = !*init.inner() && step.func_name == operators::LOGICAL_OR;
        if !(all || exists) || c.iter_var2.is_some() {
            return false;
        }
        let Ok(range) = ctx.resolve(&c.iter_range) else {
            return false;
        };
        let range_path = self.chain(&c.iter_range);
        let range_ty = self.types.get(&c.iter_range.id).cloned().unwrap_or(Ty::Dyn);
        let (items, elem_ty): (Vec<(Value, Step)>, Ty) = match (&range, &range_ty) {
            (Value::List(items), _) => (
                items
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (v.clone(), Step::Index(i)))
                    .collect(),
                match &range_ty {
                    Ty::List(elem) => (**elem).clone(),
                    _ => Ty::Dyn,
                },
            ),
            (Value::Map(map), _) => {
                let mut keys: Vec<(Value, Step)> = map
                    .map
                    .keys()
                    .map(|k| {
                        let text = match k {
                            cel::objects::Key::String(s) => s.to_string(),
                            other => format!("{other:?}"),
                        };
                        (Value::from(text.clone()), Step::Key(text))
                    })
                    .collect();
                keys.sort_by(|a, b| format!("{:?}", a.1).cmp(&format!("{:?}", b.1)));
                let key_ty = match &range_ty {
                    Ty::Map(key, _) => (**key).clone(),
                    _ => Ty::Dyn,
                };
                (keys, key_ty)
            }
            _ => return false,
        };
        if items.is_empty() {
            // Nothing to go through: the list itself decided it.
            self.leaf(&c.iter_range, ctx);
            return true;
        }
        let mut shown = 0;
        for (item, step) in items {
            let mut scope = ctx.new_inner_scope();
            scope.add_variable_from_value(c.iter_var.clone(), item);
            if eval_bool(pred, &scope) != Some(value) {
                continue;
            }
            let origin = range_path.clone().map(|mut p| {
                p.push(step);
                p
            });
            self.bindings
                .push((c.iter_var.clone(), origin, elem_ty.clone()));
            self.why(pred, &scope, value);
            self.bindings.pop();
            shown += 1;
            // One element decides an `exists` that holds; otherwise each
            // element that does is a reason, of which a few say it.
            if (exists && value) || shown >= MAX_ELEMENTS {
                break;
            }
        }
        true
    }

    /// A part that decided by itself, a comparison or a call: each field it
    /// reads.
    fn leaf(&mut self, e: &Expression, ctx: &Context) {
        if self.reasons.len() >= MAX_REASONS {
            return;
        }
        if let Some(path) = self.chain(e) {
            self.record(e, path, ctx);
            return;
        }
        match &e.expr {
            Expr::Call(call) => {
                if let Some(target) = &call.target {
                    self.leaf(target, ctx);
                }
                for arg in &call.args {
                    self.leaf(arg, ctx);
                }
            }
            Expr::Select(select) => self.leaf(&select.operand, ctx),
            Expr::List(list) => {
                for element in &list.elements {
                    self.leaf(element, ctx);
                }
            }
            Expr::Comprehension(c) => self.leaf(&c.iter_range, ctx),
            _ => {}
        }
    }

    /// The field `e` reads, when it is one: a variable, and the fields, keys
    /// and indexes read on it.
    fn chain(&self, e: &Expression) -> Option<Vec<Step>> {
        match &e.expr {
            Expr::Ident(name) => {
                if let Some((_, origin, _)) = self.bindings.iter().rev().find(|(v, ..)| v == name) {
                    return Some(
                        origin
                            .clone()
                            .unwrap_or_else(|| vec![Step::Var(name.clone())]),
                    );
                }
                // Enum constants are bound too, but are no variable a policy
                // reads of the app.
                self.vars
                    .contains_key(name)
                    .then(|| vec![Step::Var(name.clone())])
            }
            Expr::Select(select) => {
                let mut path = self.chain(&select.operand)?;
                path.push(Step::Field(select.field.clone()));
                Some(path)
            }
            Expr::Call(call) if call.func_name == TAG || call.func_name == operators::INDEX => {
                let [container, key] = call.args.as_slice() else {
                    return None;
                };
                let mut path = self.chain(container)?;
                path.push(match &key.expr {
                    Expr::Literal(LiteralValue::String(s)) => Step::Key(s.inner().to_string()),
                    Expr::Literal(LiteralValue::Int(i)) => Step::Index(*i.inner() as usize),
                    _ => return None,
                });
                Some(path)
            }
            _ => None,
        }
    }

    fn record(&mut self, e: &Expression, path: Vec<Step>, ctx: &Context) {
        let presence = matches!(&e.expr, Expr::Select(s) if s.test);
        let ty = self.types.get(&e.id).cloned().unwrap_or(Ty::Dyn);
        let value = match ctx.resolve(e) {
            Ok(v) => v,
            Err(_) => return,
        };
        let shown = if presence {
            match value {
                Value::Bool(true) => "set".to_string(),
                _ => "not set".to_string(),
            }
        } else if let Some(key) = self.missing_tag(e, ctx) {
            format!("no {key:?} tag")
        } else {
            display(&value, &ty)
        };
        let text = path_text(&path);
        if self
            .reasons
            .iter()
            .any(|r| r.side == self.side && r.path == text)
        {
            return;
        }
        let source = self.source(&path, ctx);
        let span = self.span(e);
        self.reasons.push(Reason {
            side: self.side,
            path: text,
            span,
            value: shown,
            source,
        });
    }

    /// The key `e` reads, when it reads a tag the subject lacks.
    fn missing_tag(&self, e: &Expression, ctx: &Context) -> Option<String> {
        let Expr::Call(call) = &e.expr else {
            return None;
        };
        let (TAG, [tags, key]) = (call.func_name.as_str(), call.args.as_slice()) else {
            return None;
        };
        let Expr::Literal(LiteralValue::String(key)) = &key.expr else {
            return None;
        };
        let tags = ctx.resolve(tags).ok()?;
        map_get(&tags, key.inner())
            .is_none()
            .then(|| key.inner().to_string())
    }

    /// Where in the expression's text `e`, a field it reads, is written:
    /// from the variable it starts at, through as many fields, keys and
    /// indexes as `e` reads on it.
    fn span(&self, e: &Expression) -> Option<(u32, u32)> {
        let (root, steps) = written_chain(e)?;
        let start = *self.offsets.get(&root)?;
        let end = chain_end(&self.source, start as usize, steps)?;
        Some((start, end as u32))
    }

    /// The part of the app the field `path` belongs to: the last part the
    /// path enters before its last step, and the field in it.
    fn source(&self, path: &[Step], ctx: &Context) -> Option<Source> {
        let Some(Step::Var(root)) = path.first() else {
            return None;
        };
        let mut value = ctx
            .resolve(&Expression {
                id: 0,
                expr: Expr::Ident(root.clone()),
            })
            .ok()?;
        let mut ty = if root == "self" {
            self.self_ty.clone()
        } else if let Some((_, _, ty)) = self.bindings.iter().rev().find(|(v, ..)| v == root) {
            ty.clone()
        } else {
            self.vars.get(root).cloned().unwrap_or(Ty::Dyn)
        };
        let mut entity = entity_of(&ty, &value);
        let mut field: Vec<String> = Vec::new();
        let steps = &path[1..];
        for (i, step) in steps.iter().enumerate() {
            let schema = Schema::policy();
            let (next, next_ty, name) = match step {
                Step::Field(f) => {
                    let next_ty = match &ty {
                        Ty::Message(m) => schema
                            .messages
                            .get(m)
                            .and_then(|m| m.fields.get(f))
                            .cloned()
                            .unwrap_or(Ty::Dyn),
                        Ty::Map(_, v) => (**v).clone(),
                        _ => Ty::Dyn,
                    };
                    (map_get(&value, f).cloned(), next_ty, f.clone())
                }
                Step::Key(k) => {
                    let next_ty = match &ty {
                        Ty::Map(_, v) => (**v).clone(),
                        _ => Ty::Dyn,
                    };
                    (map_get(&value, k).cloned(), next_ty, k.clone())
                }
                Step::Index(n) => {
                    let next = match &value {
                        Value::List(items) => items.get(*n).cloned(),
                        _ => None,
                    };
                    let next_ty = match &ty {
                        Ty::List(elem) => (**elem).clone(),
                        _ => Ty::Dyn,
                    };
                    (next, next_ty, n.to_string())
                }
                Step::Var(_) => return None,
            };
            field.push(name);
            let Some(next) = next else {
                // A tag the subject lacks: still its field.
                break;
            };
            let last = i + 1 == steps.len();
            if !last && let Some(e) = entity_of(&next_ty, &next) {
                entity = Some(e);
                field.clear();
            }
            value = next;
            ty = next_ty;
        }
        Some(Source {
            entity: entity?,
            field: field.join("."),
        })
    }
}

/// The variable a chain of fields starts at, by node id, and how many fields,
/// keys and indexes are read on it, as the expression writes it.
fn written_chain(e: &Expression) -> Option<(u64, usize)> {
    match &e.expr {
        Expr::Ident(_) => Some((e.id, 0)),
        Expr::Select(select) => {
            let (root, n) = written_chain(&select.operand)?;
            Some((root, n + 1))
        }
        Expr::Call(call) if call.func_name == TAG || call.func_name == operators::INDEX => {
            let (root, n) = written_chain(call.args.first()?)?;
            Some((root, n + 1))
        }
        _ => None,
    }
}

/// Where a chain of `steps` fields, keys and indexes, starting with the
/// variable at `start`, ends in `text`.
fn chain_end(text: &[char], start: usize, steps: usize) -> Option<usize> {
    let ident = |mut i: usize| {
        while i < text.len() && (text[i].is_alphanumeric() || text[i] == '_') {
            i += 1;
        }
        i
    };
    let space = |mut i: usize| {
        while i < text.len() && text[i].is_whitespace() {
            i += 1;
        }
        i
    };
    let mut i = ident(start);
    if i == start {
        return None;
    }
    for _ in 0..steps {
        let at = space(i);
        match text.get(at)? {
            '.' => {
                let name = space(at + 1);
                i = ident(name);
                if i == name {
                    return None;
                }
            }
            '[' => {
                // To the bracket closing it, past any in a string.
                let mut depth = 0;
                let mut quote: Option<char> = None;
                let mut j = at;
                loop {
                    let c = *text.get(j)?;
                    match quote {
                        Some(_) if c == '\\' => j += 1,
                        Some(q) if c == q => quote = None,
                        Some(_) => {}
                        None if c == '\'' || c == '"' => quote = Some(c),
                        None if c == '[' => depth += 1,
                        None if c == ']' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        None => {}
                    }
                    j += 1;
                }
                i = j + 1;
            }
            _ => return None,
        }
    }
    Some(i)
}

/// The part of the app a value of type `ty` is, if it is one.
fn entity_of(ty: &Ty, value: &Value) -> Option<EntityRef> {
    let Ty::Message(name) = ty else {
        return None;
    };
    let text = |v: &Value, key: &str| match map_get(v, key) {
        Some(Value::String(s)) => s.to_string(),
        _ => String::new(),
    };
    let inner = |key: &str, field: &str| {
        map_get(value, key)
            .map(|v| text(v, field))
            .unwrap_or_default()
    };
    Some(match short_name(name) {
        "Domain" => EntityRef::Domain(text(value, "id")),
        "Service" => EntityRef::Service(text(value, "name")),
        "Frontend" => EntityRef::Frontend(text(value, "name")),
        "Gateway" => EntityRef::Gateway(text(value, "name")),
        "Resource" => EntityRef::Resource(text(value, "id")),
        "Endpoint" => EntityRef::Endpoint {
            service: inner("service", "name"),
            name: text(value, "name"),
        },
        "ResourceLink" => EntityRef::ResourceLink {
            service: inner("service", "name"),
            resource: inner("resource", "id"),
        },
        "ServiceLink" => EntityRef::ServiceLink {
            caller: inner("caller", "name"),
            callee: inner("callee", "name"),
        },
        "SubscriptionLink" => EntityRef::SubscriptionLink {
            service: inner("service", "name"),
            topic: inner("topic", "id"),
        },
        "ExposureLink" => EntityRef::ExposureLink {
            gateway: inner("gateway", "name"),
            service: map_get(value, "endpoint")
                .map(|e| {
                    map_get(e, "service")
                        .map(|s| text(s, "name"))
                        .unwrap_or_default()
                })
                .unwrap_or_default(),
            endpoint: inner("endpoint", "name"),
        },
        _ => return None,
    })
}

/// A value for a reason: a part of the app by what names it, a string
/// quoted, an enum by its value's name.
fn display(value: &Value, ty: &Ty) -> String {
    if let Some(entity) = entity_of(ty, value) {
        return match entity {
            EntityRef::Domain(id) if id.is_empty() => "no domain".to_string(),
            EntityRef::Domain(id) => format!("domain {id}"),
            EntityRef::Service(name) => format!("service {name}"),
            EntityRef::Frontend(name) => format!("frontend {name}"),
            EntityRef::Gateway(name) => format!("gateway {name}"),
            EntityRef::Resource(id) => match (map_get(value, "kind"), map_get(value, "name")) {
                (Some(Value::Int(kind)), Some(Value::String(name))) => {
                    let kind = encore_lib::policypb::resource::Kind::try_from(*kind as i32)
                        .unwrap_or_default();
                    format!("{} {name}", super::kind_word(kind))
                }
                _ => id,
            },
            other => format!("{other:?}"),
        };
    }
    match (value, ty) {
        (Value::String(s), _) => format!("{:?}", s.as_str()),
        (Value::List(items), _) => {
            let elem = match ty {
                Ty::List(elem) => (**elem).clone(),
                _ => Ty::Dyn,
            };
            let items: Vec<String> = items.iter().map(|i| display(i, &elem)).collect();
            format!("[{}]", items.join(", "))
        }
        (Value::Map(_), _) => {
            let json = super::to_json(value, ty);
            serde_json::to_string(&json).unwrap_or_default()
        }
        _ => write(value, ty),
    }
}

/// A field's path, as an expression writes it.
fn path_text(path: &[Step]) -> String {
    let mut out = String::new();
    for step in path {
        match step {
            Step::Var(v) => out.push_str(v),
            Step::Field(f) => {
                out.push('.');
                out.push_str(f);
            }
            Step::Key(k)
                if !k.is_empty()
                    && k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') =>
            {
                out.push('.');
                out.push_str(k);
            }
            Step::Key(k) => out.push_str(&format!("[{k:?}]")),
            Step::Index(i) => out.push_str(&format!("[{i}]")),
        }
    }
    out
}
