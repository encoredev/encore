//! Lower Pub/Sub types to JSON wire schemas for trace capture.

use std::collections::HashSet;

use encore_lib::schemapb::{self, Schema, schema::Schema as Kind};
use ruff_python_ast::comparable::ComparableExpr;
use ruff_python_ast::visitor::{Visitor, walk_except_handler, walk_expr, walk_pattern, walk_stmt};
use ruff_python_ast::{
    Arguments, ExceptHandler, Expr, ExprContext, Number, Operator, Pattern, Stmt, UnaryOp,
};
use serde_json::Value;

use super::{Known, MAX_DEPTH, Resolver, SourceFile, Target, flatten_union, known, literal};
use crate::schema_redaction::{array, field, map, object, scalar};

pub(super) fn schema(resolver: Resolver<'_>, file: SourceFile, bind: &str) -> Option<Schema> {
    let module = resolver.body(file)?;
    if !unambiguous(module.body(), bind) {
        return None;
    }
    let (value, annotation) = module.body().iter().find_map(|stmt| match stmt {
        Stmt::Assign(a) if matches!(a.targets.as_slice(), [Expr::Name(n)] if n.id.as_str() == bind) => {
            Some((a.value.as_ref(), None))
        }
        Stmt::AnnAssign(a) if matches!(a.target.as_ref(), Expr::Name(n) if n.id.as_str() == bind) => {
            Some((a.value.as_deref()?, Some(a.annotation.as_ref())))
        }
        _ => None,
    })?;
    let Expr::Call(call) = value else { return None };
    let mut l = Lowerer {
        resolver,
        budget: 4096,
    };
    let (ctor, type_arg) = subscript(&call.func);
    let no_locals = HashSet::new();
    let ctor = l.external(file, ctor, &no_locals)?;
    if !matches!(
        ctor.as_str(),
        "encore.pubsub.Topic" | "encore.pubsub.OrderedTopic"
    ) {
        return None;
    }
    let declared_arg = match annotation {
        None => None,
        Some(ann) => {
            let (ann_ctor, arg) = subscript(ann);
            if l.external(file, ann_ctor, &no_locals)? != ctor {
                return None;
            }
            arg
        }
    };
    let tp = match (type_arg, declared_arg) {
        (Some(a), Some(b)) if ComparableExpr::from(a) != ComparableExpr::from(b) => return None,
        (Some(a), _) | (_, Some(a)) => a,
        (None, None) => return None,
    };
    if matches!(tp, Expr::StringLiteral(_)) {
        return None;
    }
    Some(l.lower(file, tp, Context::Root, &no_locals, 0)?.schema)
}

fn subscript(expr: &Expr) -> (&Expr, Option<&Expr>) {
    match expr {
        Expr::Subscript(s) => (&s.value, Some(&s.slice)),
        _ => (expr, None),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Context {
    Root,
    Json,
    Model,
}

impl Context {
    fn nested(self) -> Self {
        match self {
            Self::Root => Self::Json,
            other => other,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Object {
    TypedDict,
    Model,
}

#[derive(Default)]
struct Fields {
    names: HashSet<String>,
    wire: Vec<schemapb::Field>,
}

struct Lowered {
    schema: Schema,
    // A TypedDict field's presence override, independent of nullability.
    required: Option<bool>,
    // A model field's aliases from `Field` in its `Annotated` metadata.
    aliases: Vec<String>,
}

impl From<Schema> for Lowered {
    fn from(schema: Schema) -> Self {
        Self {
            schema,
            required: None,
            aliases: Vec::new(),
        }
    }
}

struct Lowerer<'db> {
    resolver: Resolver<'db>,
    budget: usize,
}

impl Lowerer<'_> {
    fn step(&mut self, depth: u32) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.budget = self.budget.checked_sub(1)?;
        Some(())
    }

    fn target(&self, file: SourceFile, expr: &Expr, locals: &HashSet<String>) -> Option<Target> {
        let segs = Resolver::segments(expr)?;
        if locals.contains(&segs[0]) {
            return None;
        }
        Some(self.resolver.resolve(file, &segs, 0))
    }

    fn external(
        &self,
        mut file: SourceFile,
        expr: &Expr,
        locals: &HashSet<String>,
    ) -> Option<String> {
        let mut target = self.target(file, expr, locals)?;
        for _ in 0..MAX_DEPTH {
            match target {
                Target::External(path) => return Some(path),
                Target::Alias(f, e) => {
                    file = f;
                    target = self.target(file, &e, &HashSet::new())?;
                }
                _ => return None,
            }
        }
        None
    }

    fn lower(
        &mut self,
        file: SourceFile,
        expr: &Expr,
        ctx: Context,
        locals: &HashSet<String>,
        depth: u32,
    ) -> Option<Lowered> {
        self.step(depth)?;
        match expr {
            Expr::NoneLiteral(_) => return Some(scalar(Kind::Null(schemapb::Null {})).into()),
            Expr::StringLiteral(s) => {
                let parsed = ruff_python_parser::parse_expression(s.value.to_str()).ok()?;
                return self.lower(file, &parsed.syntax().body, ctx, locals, depth + 1);
            }
            Expr::BinOp(b) if matches!(b.op, Operator::BitOr) => {
                let mut members = Vec::new();
                flatten_union(expr, &mut members);
                return self.nullable(file, &members, ctx, locals, depth);
            }
            _ => {}
        }
        let (base, args) = subscript(expr);
        let path = match self.target(file, base, locals)? {
            Target::Alias(f, e) if args.is_none() => {
                return self.lower(f, &e, ctx, &HashSet::new(), depth + 1);
            }
            Target::Class(f, i) if args.is_none() => {
                let mut fields = Fields::default();
                self.object(f, i, ctx, &mut fields, depth + 1)?;
                return Some(object(fields.wire).into());
            }
            Target::External(path) => path,
            _ => return None,
        };
        let schema = match (known(&path)?, args) {
            (Known::Str, None) => scalar(Kind::String(schemapb::String::default())),
            (Known::Int, None) => scalar(Kind::Int(schemapb::Int::default())),
            (Known::Float, None) => scalar(Kind::Float(schemapb::Float::default())),
            (Known::Bool, None) => scalar(Kind::Bool(schemapb::Bool {})),
            (Known::Literal, Some(args)) => {
                let args = args_list(args);
                self.budget = self.budget.checked_sub(args.len())?;
                literal_schema(&args)?
            }
            (Known::List, Some(item)) => array(
                self.lower(file, item, ctx.nested(), locals, depth + 1)?
                    .schema,
            ),
            (Known::Dict, Some(Expr::Tuple(t))) => {
                let [key, value] = t.elts.as_slice() else {
                    return None;
                };
                if self.external(file, key, locals).as_deref() != Some("builtins.str") {
                    return None;
                }
                map(self
                    .lower(file, value, ctx.nested(), locals, depth + 1)?
                    .schema)
            }
            (Known::Optional, Some(inner)) => {
                let mut value = self.lower(file, inner, ctx, locals, depth + 1)?;
                value.schema.nullable = true;
                return Some(value);
            }
            (Known::Union, Some(args)) => {
                return self.nullable(file, &args_list(args), ctx, locals, depth);
            }
            (kind @ (Known::NotRequired | Known::Required), Some(inner))
                if ctx == Context::Json =>
            {
                let mut value = self.lower(file, inner, ctx, locals, depth + 1)?;
                value.required = Some(kind == Known::Required);
                return Some(value);
            }
            (Known::Annotated, Some(Expr::Tuple(t))) => {
                let (inner, metadata) = t.elts.split_first()?;
                if metadata.is_empty() {
                    return None;
                }
                let mut sensitive = false;
                let mut aliases = Vec::new();
                for m in metadata {
                    if literal(m).is_some() {
                        continue;
                    }
                    let Expr::Call(call) = m else { return None };
                    match self.external(file, &call.func, locals)?.as_str() {
                        "encore.Sensitive"
                            if call.arguments.args.is_empty()
                                && call.arguments.keywords.is_empty() =>
                        {
                            sensitive = true;
                        }
                        "pydantic.Field" | "pydantic.fields.Field" if ctx == Context::Model => {
                            aliases.extend(field_options(&call.arguments)?);
                        }
                        _ => return None,
                    }
                }
                // Marking a value does not establish its wire shape.
                let mut value = self.lower(file, inner, ctx, locals, depth + 1)?;
                value.schema.sensitive |= sensitive;
                value.aliases.extend(aliases);
                return Some(value);
            }
            _ => return None,
        };
        Some(schema.into())
    }

    fn nullable(
        &mut self,
        file: SourceFile,
        members: &[&Expr],
        ctx: Context,
        locals: &HashSet<String>,
        depth: u32,
    ) -> Option<Lowered> {
        let [a, b] = members else { return None };
        let inner = match (a, b) {
            (Expr::NoneLiteral(_), inner) | (inner, Expr::NoneLiteral(_)) => inner,
            _ => return None,
        };
        let mut value = self.lower(file, inner, ctx, locals, depth + 1)?;
        value.schema.nullable = true;
        Some(value)
    }

    fn object(
        &mut self,
        file: SourceFile,
        index: usize,
        ctx: Context,
        fields: &mut Fields,
        depth: u32,
    ) -> Option<Object> {
        self.step(depth)?;
        let class = self.resolver.class(file, index)?;
        if !class.decorator_list.is_empty() || class.type_params.is_some() {
            return None;
        }
        let arguments = class.arguments.as_deref()?;
        let [base] = arguments.args.as_ref() else {
            return None;
        };
        let kind = self.object_base(file, base, ctx, fields, depth)?;
        let field_ctx = match kind {
            Object::TypedDict if ctx != Context::Model => Context::Json,
            Object::Model if ctx != Context::Json => Context::Model,
            _ => return None,
        };
        // TypedDict totality applies only to fields declared in this class.
        let required = match arguments.keywords.as_ref() {
            [] => true,
            [kw] if kind == Object::TypedDict && kw.arg.as_deref() == Some("total") => {
                let Expr::BooleanLiteral(total) = &kw.value else {
                    return None;
                };
                total.value
            }
            _ => return None,
        };
        let locals: HashSet<String> = class
            .body
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::AnnAssign(a) if a.value.is_some() => match a.target.as_ref() {
                    Expr::Name(n) => Some(n.id.to_string()),
                    _ => None,
                },
                Stmt::Assign(a) => match a.targets.as_slice() {
                    [Expr::Name(n)] => Some(n.id.to_string()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        for stmt in &class.body {
            match stmt {
                Stmt::Pass(_) => {}
                Stmt::Expr(e) if matches!(e.value.as_ref(), Expr::StringLiteral(_)) => {}
                Stmt::Assign(a)
                    if kind == Object::Model
                        && matches!(a.targets.as_slice(), [Expr::Name(n)] if n.id.as_str() == "model_config") =>
                {
                    self.model_config(file, &a.value, &locals)?;
                }
                Stmt::AnnAssign(a) => {
                    let Expr::Name(name) = a.target.as_ref() else {
                        return None;
                    };
                    let name = name.id.as_str();
                    if (kind == Object::Model
                        && (name.starts_with('_') || name.starts_with("model_")))
                        || !fields.names.insert(name.to_string())
                    {
                        return None;
                    }
                    let mut aliases = Vec::new();
                    if let Some(value) = a.value.as_deref() {
                        if kind == Object::TypedDict {
                            return None;
                        }
                        aliases = self.field_default(file, value, &locals)?;
                    }
                    let value = self.lower(file, &a.annotation, field_ctx, &locals, depth + 1)?;
                    // model_dump_json includes fields with defaults and uses attribute names.
                    fields.wire.push(field(
                        name,
                        value.schema.clone(),
                        !value.required.unwrap_or(required),
                    ));
                    // Validation reads the field under its aliases, so a
                    // message from another publisher may name it so.
                    aliases.extend(value.aliases);
                    let mut seen = HashSet::from([name.to_string()]);
                    for alias in aliases {
                        if seen.insert(alias.clone()) {
                            fields.wire.push(field(alias, value.schema.clone(), true));
                        }
                    }
                }
                // Includes computed fields, custom serialization and class hooks.
                _ => return None,
            }
        }
        Some(kind)
    }

    fn object_base(
        &mut self,
        mut file: SourceFile,
        base: &Expr,
        ctx: Context,
        fields: &mut Fields,
        mut depth: u32,
    ) -> Option<Object> {
        let no_locals = HashSet::new();
        let mut base = self.target(file, base, &no_locals)?;
        loop {
            match base {
                Target::External(path) if known(&path) == Some(Known::TypedDict) => {
                    return Some(Object::TypedDict);
                }
                Target::External(path)
                    if matches!(
                        path.as_str(),
                        "pydantic.BaseModel" | "pydantic.main.BaseModel"
                    ) =>
                {
                    return Some(Object::Model);
                }
                Target::Class(f, i) => return self.object(f, i, ctx, fields, depth + 1),
                Target::Alias(f, e) => {
                    depth += 1;
                    self.step(depth)?;
                    file = f;
                    base = self.target(file, &e, &no_locals)?;
                }
                _ => return None,
            }
        }
    }

    fn model_config(&self, file: SourceFile, value: &Expr, locals: &HashSet<String>) -> Option<()> {
        let setting = |name: &str, value: &Expr| match (name, literal(value)) {
            // serialize_by_alias=True would be ignored on Pydantic <2.11.
            ("serialize_by_alias", Some(Value::Bool(false))) => Some(()),
            ("extra", Some(Value::String(s))) if matches!(s.as_str(), "ignore" | "forbid") => {
                Some(())
            }
            (
                "populate_by_name" | "validate_by_name" | "validate_by_alias",
                Some(Value::Bool(_)),
            ) => Some(()),
            _ => None,
        };
        match value {
            Expr::Dict(d) => {
                for item in &d.items {
                    let Value::String(key) = literal(item.key.as_ref()?)? else {
                        return None;
                    };
                    setting(&key, &item.value)?;
                }
            }
            Expr::Call(c)
                if matches!(
                    self.external(file, &c.func, locals)?.as_str(),
                    "pydantic.ConfigDict" | "pydantic.config.ConfigDict"
                ) && c.arguments.args.is_empty() =>
            {
                for kw in &c.arguments.keywords {
                    setting(kw.arg.as_ref()?.as_str(), &kw.value)?;
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn field_default(
        &self,
        file: SourceFile,
        value: &Expr,
        locals: &HashSet<String>,
    ) -> Option<Vec<String>> {
        if literal(value).is_some() {
            return Some(Vec::new());
        }
        let Expr::Call(c) = value else { return None };
        match self.external(file, &c.func, locals)?.as_str() {
            "pydantic.Field" | "pydantic.fields.Field" => field_options(&c.arguments),
            _ => None,
        }
    }
}

fn args_list(args: &Expr) -> Vec<&Expr> {
    match args {
        Expr::Tuple(t) => t.elts.iter().collect(),
        other => vec![other],
    }
}

fn literal_schema(args: &[&Expr]) -> Option<Schema> {
    use schemapb::literal::Value as Lit;

    fn member(expr: &Expr) -> Option<Schema> {
        let value = match expr {
            // Preserve exact signed integers, including i64::MIN.
            Expr::UnaryOp(u) if u.op == UnaryOp::USub => {
                let Expr::NumberLiteral(n) = u.operand.as_ref() else {
                    return None;
                };
                match &n.value {
                    Number::Int(i) => Lit::Int(i64::try_from(-i128::from(i.as_u64()?)).ok()?),
                    Number::Float(f) if f.is_finite() => Lit::Float(-*f),
                    _ => return None,
                }
            }
            _ => match literal(expr)? {
                Value::String(s) => Lit::Str(s),
                Value::Bool(b) => Lit::Boolean(b),
                Value::Number(n) if n.is_f64() => Lit::Float(n.as_f64()?),
                Value::Number(n) => Lit::Int(n.as_i64()?),
                Value::Null => return Some(scalar(Kind::Null(schemapb::Null {}))),
                _ => return None,
            },
        };
        Some(scalar(Kind::Literal(schemapb::Literal {
            value: Some(value),
        })))
    }

    match args {
        [] => None,
        [one] => member(one),
        many => Some(scalar(Kind::AnyOf(schemapb::AnyOf {
            schemas: many
                .iter()
                .map(|expr| member(expr))
                .collect::<Option<_>>()?,
        }))),
    }
}

/// A `Field`'s aliases a model reads the field under: its `alias` and
/// `validation_alias`.
fn field_options(arguments: &Arguments) -> Option<Vec<String>> {
    // With model_dump_json() and default alias settings, even a literal
    // serialization_alias does not affect the wire name.
    match arguments.args.as_ref() {
        [] => {}
        [value] if literal(value).is_some() || matches!(value, Expr::EllipsisLiteral(_)) => {}
        _ => return None,
    }
    let mut aliases = Vec::new();
    for kw in &arguments.keywords {
        match (kw.arg.as_ref()?.as_str(), literal(&kw.value)) {
            ("alias" | "validation_alias", Some(Value::String(alias))) => aliases.push(alias),
            (
                "alias" | "serialization_alias" | "validation_alias",
                Some(Value::String(_) | Value::Null),
            ) => {}
            ("description" | "title", Some(Value::String(_))) => {}
            ("default", Some(_)) => {}
            _ => return None,
        }
    }
    Some(aliases)
}

/// The shared resolver uses the last binding. For traces, avoid guessing which
/// definition was in scope if the relevant name is rebound or conditional.
pub(super) fn unambiguous(body: &[Stmt], name: &str) -> bool {
    let mut seen = false;
    for stmt in body {
        let mut scopes = Writes { name, writes: 0 };
        scopes.visit_stmt(stmt);
        if scopes.writes == 0 {
            continue;
        }
        let supported = match stmt {
            Stmt::Import(_) | Stmt::ImportFrom(_) | Stmt::ClassDef(_) | Stmt::TypeAlias(_) => true,
            Stmt::Assign(a) => {
                matches!(a.targets.as_slice(), [Expr::Name(n)] if n.id.as_str() == name)
            }
            Stmt::AnnAssign(a) => {
                matches!(a.target.as_ref(), Expr::Name(n) if n.id.as_str() == name)
                    && a.value.is_some()
            }
            _ => false,
        };
        if seen || scopes.writes > 1 || !supported {
            return false;
        }
        seen = true;
    }
    true
}

struct Writes<'a> {
    name: &'a str,
    writes: u32,
}

impl Writes<'_> {
    fn record(&mut self, name: &str) {
        self.writes += u32::from(name == self.name);
    }
}

impl<'ast> Visitor<'ast> for Writes<'_> {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match stmt {
            Stmt::ClassDef(c) => self.record(c.name.as_str()),
            Stmt::FunctionDef(f) => self.record(f.name.as_str()),
            Stmt::Import(imp) => {
                for a in &imp.names {
                    let name = a.asname.as_ref().map_or_else(
                        || a.name.split('.').next().unwrap_or_default(),
                        |n| n.as_str(),
                    );
                    self.record(name);
                }
            }
            Stmt::ImportFrom(imp) => {
                for a in &imp.names {
                    if a.name.as_str() == "*" {
                        self.writes += 2;
                    } else {
                        self.record(a.asname.as_ref().unwrap_or(&a.name).as_str());
                    }
                }
            }
            _ => walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match expr {
            Expr::Name(n) if n.ctx != ExprContext::Load => self.record(n.id.as_str()),
            Expr::Attribute(a) if a.ctx != ExprContext::Load => {
                if let Some(segs) = Resolver::segments(&a.value) {
                    self.record(&segs[0]);
                }
            }
            Expr::Subscript(s) if s.ctx != ExprContext::Load => {
                if let Some(segs) = Resolver::segments(&s.value) {
                    self.record(&segs[0]);
                }
            }
            _ => walk_expr(self, expr),
        }
    }

    fn visit_except_handler(&mut self, handler: &'ast ExceptHandler) {
        let ExceptHandler::ExceptHandler(h) = handler;
        if let Some(name) = &h.name {
            self.record(name.as_str());
        }
        walk_except_handler(self, handler);
    }

    fn visit_pattern(&mut self, pattern: &'ast Pattern) {
        let name = match pattern {
            Pattern::MatchAs(a) => a.name.as_ref(),
            Pattern::MatchStar(s) => s.name.as_ref(),
            Pattern::MatchMapping(m) => m.rest.as_ref(),
            _ => None,
        };
        if let Some(name) = name {
            self.record(name.as_str());
        }
        walk_pattern(self, pattern);
    }
}

#[cfg(test)]
mod tests {
    use encore_lib::runtimepb::ScrubPath;
    use encore_runtimecfg::scrub;

    use super::*;
    use crate::db::Database;
    use crate::py::config::pubsub_schema;
    use crate::queries::{FileRole, Workspace};
    use crate::schema_redaction::json_rules;

    fn topic_schema(main: &str, bind: &str, models: &str) -> Option<Schema> {
        let db = Database::new();
        let file = SourceFile::new(&db, "main.py".into(), main.into(), FileRole::Python, 0);
        let models = SourceFile::new(&db, "models.py".into(), models.into(), FileRole::Python, 1);
        let app = SourceFile::new(
            &db,
            "encore.app.json".into(),
            "{}".into(),
            FileRole::AppManifest,
            2,
        );
        let ws = Workspace::new(&db, vec![file, models, app], None);
        pubsub_schema(&db, ws, file, bind)
    }

    fn rules(main: &str, bind: &str, models: &str) -> Option<Vec<ScrubPath>> {
        Some(json_rules(&topic_schema(main, bind, models)?)?.paths)
    }

    fn object_fields(schema: &Schema) -> &[schemapb::Field] {
        match schema.schema.as_ref() {
            Some(Kind::Struct(object)) => &object.fields,
            other => panic!("expected struct, got {other:?}"),
        }
    }

    #[test]
    fn pydantic_uses_model_dump_json_names_through_maps_and_arrays() {
        let main = r#"
from encore import pubsub as ps
from models import Envelope as Message
messages: ps.OrderedTopic[Message] = ps.OrderedTopic("messages")
        "#;
        let models = r#"
from pydantic import BaseModel, Field, ConfigDict
from typing import Annotated, Optional
from encore import Sensitive as Private

Token = Annotated[str, Private()]
class Inner(BaseModel):
    password: Token = Field(alias="from-client", serialization_alias="not-on-wire")
    card: Annotated[str, Field(alias="also-not-on-wire"), Private()]
    public: int

class Base(BaseModel):
    credential: Annotated[str, Private()]

class Envelope(Base):
    model_config = ConfigDict(populate_by_name=True)
    entries: dict[str, list[Optional["Inner"]]]
        "#;
        assert_eq!(
            rules(main, "messages", models),
            Some(vec![
                scrub::fields(&["credential"]),
                ScrubPath {
                    entries: vec![
                        scrub::field("entries"),
                        scrub::map_value(),
                        scrub::field("password")
                    ]
                },
                ScrubPath {
                    entries: vec![
                        scrub::field("entries"),
                        scrub::map_value(),
                        scrub::field("from-client")
                    ]
                },
                ScrubPath {
                    entries: vec![
                        scrub::field("entries"),
                        scrub::map_value(),
                        scrub::field("card")
                    ]
                },
                ScrubPath {
                    entries: vec![
                        scrub::field("entries"),
                        scrub::map_value(),
                        scrub::field("also-not-on-wire")
                    ]
                },
            ])
        );
        let schema = topic_schema(main, "messages", models).unwrap();
        let [credential, entries] = object_fields(&schema) else {
            panic!("unexpected fields")
        };
        assert_eq!(credential.name, "credential");
        assert!(credential.schema.as_ref().unwrap().sensitive);
        assert_eq!(entries.name, "entries");
        let Some(Kind::Map(map)) = &entries.schema.as_ref().unwrap().schema else {
            panic!("expected map")
        };
        assert!(matches!(
            map.key.as_ref().unwrap().schema,
            Some(Kind::String(_))
        ));
        let Some(Kind::Array(array)) = &map.value.as_ref().unwrap().schema else {
            panic!("expected array")
        };
        let item = array.items.as_ref().unwrap();
        assert!(item.nullable);
        let [password, _, card, _, public] = object_fields(item) else {
            panic!("unexpected fields")
        };
        assert_eq!(password.name, "password");
        assert!(!password.optional);
        assert_eq!(card.name, "card");
        assert_eq!(public.name, "public");
        let public = public.schema.as_ref().unwrap();
        assert!(!public.sensitive);
        assert!(matches!(public.schema, Some(Kind::Int(_))));
    }

    #[test]
    fn a_models_field_is_redacted_under_each_name_pydantic_reads_it_by() {
        let main = r#"
from encore.pubsub import Topic
from models import Signup
signups = Topic[Signup]("signups")
        "#;
        let models = r#"
from pydantic import BaseModel, Field
from typing import Annotated
from encore import Sensitive

Token = Annotated[str, Sensitive()]
class Signup(BaseModel):
    password: Token = Field(alias="from-client")
    card: Annotated[str, Field(validation_alias="cardNumber"), Sensitive()]
    pin: Token = Field(alias="p", validation_alias="pin_code", serialization_alias="out")
    email: Annotated[str, Sensitive()] = Field(alias="email")
    public: int = Field(alias="visible")
        "#;
        assert_eq!(
            rules(main, "signups", models),
            Some(
                [
                    "password",
                    "from-client",
                    "card",
                    "cardNumber",
                    "pin",
                    "p",
                    "pin_code",
                    "email"
                ]
                .map(|name| scrub::fields(&[name]))
                .to_vec()
            )
        );
        // The published message names each field as model_dump_json does:
        // an alias may be absent.
        let schema = topic_schema(main, "signups", models).unwrap();
        let wire: Vec<_> = object_fields(&schema)
            .iter()
            .map(|f| (f.name.as_str(), f.optional))
            .collect();
        assert_eq!(
            wire,
            [
                ("password", false),
                ("from-client", true),
                ("card", false),
                ("cardNumber", true),
                ("pin", false),
                ("p", true),
                ("pin_code", true),
                ("email", false),
                ("public", false),
                ("visible", true),
            ]
        );
    }

    #[test]
    fn dict_shapes_keep_literal_keys_and_can_mark_a_whole_value() {
        let main = r#"
from encore import Sensitive
from encore.pubsub import Topic
from typing_extensions import Annotated, NotRequired, Required, TypedDict

class Base(TypedDict, total=False):
    inherited_optional: bool
    inherited_required: Required[float]

class Entry(Base):
    Secret: NotRequired[Annotated[str, Sensitive()] | None]
    info: str

mapped = Topic[dict[str, list[Entry]]]("mapped")
whole = Topic[Annotated[list[Entry], Sensitive()]]("whole")
empty = Topic[dict[str, list[int]]]("empty")
untyped = Topic("untyped")
        "#;
        assert_eq!(
            rules(main, "mapped", ""),
            Some(vec![ScrubPath {
                entries: vec![scrub::map_value(), scrub::field("Secret")],
            }])
        );
        assert_eq!(rules(main, "whole", ""), Some(vec![scrub::fields(&[])]));
        assert_eq!(rules(main, "empty", ""), Some(vec![]));
        assert_eq!(rules(main, "untyped", ""), None);

        let whole = topic_schema(main, "whole", "").unwrap();
        assert!(whole.sensitive);
        let Some(Kind::Array(arr)) = whole.schema else {
            panic!("expected array")
        };
        let [inherited_optional, inherited_required, secret, info] =
            object_fields(arr.items.as_deref().unwrap())
        else {
            panic!("unexpected fields")
        };
        assert_eq!(secret.name, "Secret");
        assert!(secret.optional);
        let secret = secret.schema.as_ref().unwrap();
        assert!(secret.nullable && secret.sensitive);
        assert!(matches!(secret.schema, Some(Kind::String(_))));
        assert!(inherited_optional.optional);
        assert!(!inherited_required.optional);
        assert!(!info.optional);
    }

    #[test]
    fn literal_types_keep_values_and_null() {
        let main = r#"
from encore.pubsub import Topic
from typing import Literal
values = Topic[Literal["label", -9223372036854775808, None, True, 1.5]]("values")
        "#;
        let schema = topic_schema(main, "values", "").unwrap();
        let Some(Kind::AnyOf(values)) = &schema.schema else {
            panic!("expected literal alternatives")
        };
        use schemapb::literal::Value as Lit;
        let values: Vec<_> = values
            .schemas
            .iter()
            .map(|member| match member.schema.as_ref() {
                Some(Kind::Literal(literal)) => literal.value.clone(),
                Some(Kind::Null(_)) => None,
                other => panic!("expected literal or null, got {other:?}"),
            })
            .collect();
        assert_eq!(
            values,
            vec![
                Some(Lit::Str("label".into())),
                Some(Lit::Int(i64::MIN)),
                None,
                Some(Lit::Boolean(true)),
                Some(Lit::Float(1.5)),
            ]
        );
        assert!(json_rules(&schema).unwrap().paths.is_empty());
    }

    #[test]
    fn unknown_or_ambiguous_shapes_withhold_payloads() {
        let main = r#"
from encore import Sensitive
from encore.pubsub import Topic
from typing import Annotated, Any, Literal
from pydantic import BaseModel, ConfigDict, Field, PlainSerializer, computed_field
Secret = Annotated[str, Sensitive()]
class Unknown(BaseModel):
    expose: MissingType
    secret: Secret
class AliasMode(BaseModel):
    model_config = ConfigDict(serialize_by_alias=True)
    secret: Secret = Field(serialization_alias="wire-name")
class Custom(BaseModel):
    secret: Secret
    @computed_field
    @property
    def duplicated(self) -> str:
        return self.secret
class Inline(BaseModel):
    secret: Annotated[Secret, PlainSerializer(lambda x: [x])]
class Recursive(BaseModel):
    child: "Recursive | None"
    secret: Secret
class Rebound(BaseModel):
    secret: Secret
unresolved = Topic[Unknown]("unresolved")
alias_mode = Topic[AliasMode]("aliases")
custom = Topic[Custom]("custom")
inline = Topic[Inline]("inline")
recursive = Topic[Recursive]("recursive")
arbitrary = Topic[dict[str, Any]]("arbitrary")
nested_model = Topic[list[Custom]]("nested-model")
rebound = Topic[Rebound]("rebound")
whole_unknown = Topic[Annotated[Unknown, Sensitive()]]("whole-unknown")
whole_union = Topic[Annotated[str | list[int], Sensitive()]]("whole-union")
large_literal = Topic[Literal[9223372036854775808]]("large-literal")
if True:
    Rebound = Inline
        "#;
        for name in [
            "unresolved",
            "alias_mode",
            "custom",
            "inline",
            "recursive",
            "arbitrary",
            "nested_model",
            "rebound",
            "whole_unknown",
            "whole_union",
            "large_literal",
        ] {
            assert!(topic_schema(main, name, "").is_none(), "{name}");
            assert_eq!(rules(main, name, ""), None, "{name}");
        }
    }
}
