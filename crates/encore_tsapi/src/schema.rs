//! TypeScript types as JSON carries them: the schemas of an endpoint's
//! bodies and parameters, and the named types they refer to.
//!
//! Encore's own types are recognized *by where they are declared*
//! (`encore_tstypes` ADR 0002): the wire markers (`Header<…>`, `Query<…>`,
//! `Cookie<…>`) and the validation markers (`MinLen<…>`, `IsEmail`, …) are
//! named declarations of the `@encore.dev/framework` package. The parser's
//! workspace does not resolve installed packages, though, so there they
//! arrive unresolved, by name — and are taken by name, as TypeScript config
//! takes the SDK's markers. A wire marker is reported to the caller, which
//! places the field; a validation marker becomes a [`Rule`] on the schema it
//! constrains.
//!
//! As in Go, a schema documents and validates the endpoint, so a type the
//! layer cannot see — one imported from an installed package — is described
//! as any value. A name nothing declares or imports is reported, as is what
//! JSON cannot carry: functions, symbols.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use encore_apimodel::{
    Literal, Rule, Schema, SchemaKind, StringFormat, StructField, TypeDecl, TypeRef,
};
use encore_tstypes::{
    Basic, DeclKind, Def, Lit, ObjectTy, TsWorkspace, Ty, TyKind, concrete, type_of_def, underlying,
};

use crate::walk::API_PACKAGE;

/// The names of `@encore.dev/framework`'s types that mean something to a schema:
/// its wire markers and its validation markers.
const API_TYPES: [&str; 13] = [
    "Header",
    "Query",
    "Cookie",
    "HttpStatus",
    "Min",
    "Max",
    "MinLen",
    "MaxLen",
    "StartsWith",
    "EndsWith",
    "MatchesRegexp",
    "IsEmail",
    "IsURL",
];

/// How deep types with no name are written out within one another before
/// one is taken to hold itself: each level a type of its own, as a generic
/// type applied to itself is (`Loop<Partial<V>>`).
const MAX_WRITTEN_OUT: usize = 24;

/// Where a marker places a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireMarker {
    Header,
    Query,
    Cookie,
    /// `HttpStatus`: a response's status code.
    Status,
}

/// A field's type with its wire marker peeled off.
pub(crate) struct FieldType<'db> {
    pub schema: Schema,
    /// The type the schema is of: the field's, or the one its marker carries.
    pub typ: Ty<'db>,
    /// The marker, and the name it gives the field on the wire, if any.
    pub marker: Option<(WireMarker, Option<String>)>,
}

/// Lowers types to schemas, collecting the named types they refer to.
pub(crate) struct Lowerer<'db> {
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    /// The directory `@encore.dev/framework` is resolved from: the service's.
    from: Arc<str>,
    /// The directory of `@encore.dev/framework`'s entry module, once resolved, whose
    /// declarations are Encore's.
    api_dir: Option<Option<Arc<str>>>,
    pending: Vec<Def<'db>>,
    referred: HashMap<Def<'db>, TypeRef>,
    declared: BTreeMap<TypeRef, TypeDecl>,
    /// Whether a generic declaration is what only its arguments decide
    /// ([`Lowerer::decided_by_arguments`]); `None` while it is being found out.
    open: HashMap<Def<'db>, Option<bool>>,
    /// The uses of such declarations being written out, outermost first.
    inlining: Vec<Ty<'db>>,
    /// What JSON cannot carry, as messages.
    pub problems: Vec<String>,
}

impl<'db> Lowerer<'db> {
    /// A lowerer for the service rooted at `from`, where its imports of
    /// `@encore.dev/framework` resolve.
    pub fn new(db: &'db dyn salsa::Database, ws: TsWorkspace, from: &str) -> Self {
        Lowerer {
            db,
            ws,
            from: Arc::from(from),
            api_dir: None,
            pending: Vec::new(),
            referred: HashMap::new(),
            declared: BTreeMap::new(),
            open: HashMap::new(),
            inlining: Vec::new(),
            problems: Vec::new(),
        }
    }

    /// Declares the named types referred to and not yet declared, so that
    /// what they hold is reported against the endpoint that referred to them.
    pub fn flush(&mut self) {
        while let Some(def) = self.pending.pop() {
            let decl = self.declare(def);
            self.declared.insert(decl.ty.clone(), decl);
        }
    }

    pub fn declarations(mut self) -> Vec<TypeDecl> {
        self.flush();
        self.declared.into_values().collect()
    }

    /// Whether `def` is declared by the `@encore.dev/framework` package.
    fn is_api(&mut self, def: Def<'db>) -> bool {
        let db = self.db;
        let ws = self.ws;
        let from = self.from.clone();
        let dir = self.api_dir.get_or_insert_with(|| {
            let api = Arc::<str>::from(API_PACKAGE);
            let entry =
                encore_tstypes::resolve_specifier(db, ws, from, api.clone()).or_else(|| {
                    ws.roots(db).iter().find_map(|root| {
                        encore_tstypes::resolve_specifier(db, ws, root.clone(), api.clone())
                    })
                })?;
            let dir = entry.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            Some(Arc::from(dir))
        });
        let Some(dir) = dir else {
            return false;
        };
        let path = def.module(db).path(db);
        path.strip_prefix(&**dir)
            .is_some_and(|rest| rest.starts_with('/'))
    }

    /// A field's type, its wire marker peeled off the top level (also out of
    /// an intersection with validation markers: `Query<number> & Min<1>`).
    pub fn field_type(&mut self, t: Ty<'db>, context: &str) -> FieldType<'db> {
        let t = self.marked_alias(t);
        if let Some((marker, name, inner)) = self.wire_marker(t) {
            return FieldType {
                schema: self.lower(inner, context),
                typ: inner,
                marker: Some((marker, name)),
            };
        }
        if let TyKind::Intersection(parts) = t.kind(self.db) {
            let (rules, rest) = self.split_rules(parts);
            if let [only] = rest.as_slice()
                && let Some((marker, name, inner)) = self.wire_marker(*only)
            {
                let mut schema = self.lower(inner, context);
                self.constrain(&mut schema, rules, context);
                return FieldType {
                    schema,
                    typ: inner,
                    marker: Some((marker, name)),
                };
            }
        }
        FieldType {
            schema: self.lower(t, context),
            typ: t,
            marker: None,
        }
    }

    /// What `t` stands for, when it is an alias of a wire marker with
    /// validation markers (`type Page = Query<number> & Min<1>`), which
    /// places a field as written out would; `t` otherwise.
    fn marked_alias(&mut self, t: Ty<'db>) -> Ty<'db> {
        let mut at = t;
        for _ in 0..8 {
            match at.kind(self.db) {
                TyKind::Named { def, .. }
                    if def
                        .decl(self.db)
                        .is_some_and(|d| matches!(d.kind, DeclKind::TypeAlias { .. })) =>
                {
                    at = underlying(self.db, self.ws, at);
                }
                TyKind::Intersection(parts) => {
                    let marked = parts.iter().any(|p| self.wire_marker(*p).is_some());
                    return if marked { at } else { t };
                }
                _ => return t,
            }
        }
        t
    }

    /// `t` as one of `@encore.dev/framework`'s types — its name and type arguments
    /// — if it is one: a declaration of the package, or an unresolved name
    /// one of its types has.
    ///
    /// An alias of one is one (`type RequestId = Header<"X-Request-Id">`,
    /// `encore_tstypes` ADR 0002): what the alias stands for decides.
    fn api_type(&mut self, t: Ty<'db>) -> Option<(Arc<str>, Vec<Ty<'db>>)> {
        let mut t = t;
        for _ in 0..8 {
            match t.kind(self.db) {
                // The package's markers; its other types (`CookieWithOptions`)
                // are types like any.
                TyKind::Named { def, args }
                    if API_TYPES.contains(&&**def.name(self.db)) && self.is_api(def) =>
                {
                    return Some((def.name(self.db).clone(), args));
                }
                TyKind::Unresolved { name, args, .. } if API_TYPES.contains(&&*name) => {
                    return Some((name, args));
                }
                TyKind::Named { def, .. }
                    if def
                        .decl(self.db)
                        .is_some_and(|d| matches!(d.kind, DeclKind::TypeAlias { .. })) =>
                {
                    t = underlying(self.db, self.ws, t);
                }
                _ => return None,
            }
        }
        None
    }

    /// A top-level wire marker: `Marker<"name">`, `Marker<T, "name">`,
    /// `Marker<T>` or `Marker`, and the type it carries.
    fn wire_marker(&mut self, t: Ty<'db>) -> Option<(WireMarker, Option<String>, Ty<'db>)> {
        let (name, args) = self.api_type(t)?;
        let marker = match &*name {
            "Header" => WireMarker::Header,
            "Query" => WireMarker::Query,
            "Cookie" => WireMarker::Cookie,
            "HttpStatus" => {
                let number = Ty::new(self.db, TyKind::Basic(Basic::Number));
                return Some((WireMarker::Status, None, number));
            }
            _ => return None,
        };
        // The second argument's default, `""`, is no name: resolved, the
        // marker carries it as written or not, `Header<"X">` alike.
        let db = self.db;
        let mut args = args;
        if args.len() == 2
            && matches!(args[1].kind(db), TyKind::Literal(Lit::Str(ref s)) if s.is_empty())
        {
            args.pop();
        }
        let mut typ: Option<Ty<'db>> = None;
        let mut name: Option<String> = None;
        for (i, arg) in args.iter().enumerate() {
            match arg.kind(self.db) {
                // `Header<"Name">`: a string field named so, as in v1.
                TyKind::Literal(Lit::Str(s)) if i == 0 && args.len() == 1 => {
                    name = Some(s.to_string());
                }
                TyKind::Literal(Lit::Str(s)) if i == 1 => {
                    if !s.is_empty() {
                        name = Some(s.to_string());
                    }
                }
                _ if i == 0 => typ = Some(*arg),
                _ => {}
            }
        }
        let inner = typ.unwrap_or_else(|| Ty::new(self.db, TyKind::Basic(Basic::String)));
        Some((marker, name, inner))
    }

    /// The schema of `t`. `context` names where it was found, for problems.
    pub fn lower(&mut self, t: Ty<'db>, context: &str) -> Schema {
        let db = self.db;
        // One of Encore's types where a type goes: a bare validation marker
        // constrains any value; a wire marker here (in a nested object) was
        // reported where it was found, and carries its type.
        if self.api_type(t).is_some() {
            if let Some((_, _, inner)) = self.wire_marker(t) {
                return self.lower(inner, context);
            }
            let mut schema = Schema::any();
            schema.rules = self.validation(t).unwrap_or_default();
            return schema;
        }
        match t.kind(db) {
            TyKind::Basic(b) => self.basic(b, context),
            TyKind::Literal(lit) => Schema::new(SchemaKind::Literal(match lit {
                Lit::Str(s) => Literal::Str(s.to_string()),
                Lit::Bool(b) => Literal::Bool(b),
                Lit::Num(n) => Literal::Number(number(n)),
            })),
            TyKind::Array(elem) => Schema::new(SchemaKind::array(self.lower(elem, context))),
            // A tuple is an array of its elements: of exactly its length when
            // none is optional or a rest. The schema says which values may be
            // elements, not which may be where.
            TyKind::Tuple(els) => {
                let fixed = els.iter().all(|e| !e.optional);
                let mut items: Vec<Schema> = Vec::new();
                for el in &els {
                    let schema = self.lower(el.typ, context);
                    if !items.contains(&schema) {
                        items.push(schema);
                    }
                }
                let items = match items.len() {
                    0 => Schema::any(),
                    1 => items.pop().unwrap(),
                    _ => Schema::new(SchemaKind::Union(items)),
                };
                Schema::new(SchemaKind::Array {
                    items: Box::new(items),
                    len: fixed.then_some(els.len() as u64),
                })
            }
            TyKind::Object(obj) => self.object(&obj, context),
            TyKind::Union(parts) => {
                let mut members = Vec::with_capacity(parts.len());
                let mut nullable = false;
                for part in parts {
                    match part.kind(db) {
                        TyKind::Basic(Basic::Null | Basic::Undefined) => nullable = true,
                        _ => members.push(self.lower(part, context)),
                    }
                }
                let mut schema = match members.len() {
                    0 => Schema::any(),
                    1 => members.pop().unwrap(),
                    _ => Schema::new(SchemaKind::Union(members)),
                };
                schema.nullable |= nullable;
                schema
            }
            TyKind::Intersection(parts) => self.intersection(parts, context),
            TyKind::Named { def, args } => {
                // An enum's members are its values.
                if let Some(decl) = def.decl(db)
                    && matches!(decl.kind, DeclKind::Enum { .. })
                {
                    return self.lower(concrete(db, self.ws, t), context);
                }
                // A generic type whose definition its arguments decide — a
                // condition on them, `Omit<T, "id">`, a mapped type over
                // them — has no one schema: each use is written out.
                if !args.is_empty() && self.decided_by_arguments(def) {
                    return self.inline(t, context);
                }
                let ty = self.refer(def);
                let args = args.iter().map(|a| self.lower(*a, context)).collect();
                Schema::new(SchemaKind::Ref { ty, args })
            }
            TyKind::Param { index, .. } => Schema::new(SchemaKind::TypeParam(index)),
            // A member's type, its operator (`Partial<User>`, `User["id"]`)
            // yet to be applied.
            TyKind::Deferred { .. } if !mentions_param(db, t) => self.inline(t, context),
            TyKind::Conditional { .. } | TyKind::Deferred { .. } | TyKind::Infer(_) => {
                self.problems.push(format!(
                    "{context}: a type that depends on a type parameter has no schema until \
                     its arguments decide it"
                ));
                Schema::any()
            }
            TyKind::Function => {
                self.problems
                    .push(format!("{context}: a function cannot be encoded as JSON"));
                Schema::any()
            }
            // An import the layer cannot see: an installed package's type.
            TyKind::Unresolved { imported: true, .. } => Schema::any(),
            // A name nothing declares: a global (lib.dom, lib.es) JSON has no
            // form for, or a misspelling.
            TyKind::Unresolved { name, .. } => {
                self.problems.push(format!(
                    "{context}: unknown type `{name}`: nothing in the app declares or imports \
                     it, and it is not a type Encore knows"
                ));
                Schema::any()
            }
            TyKind::Invalid(why) => {
                self.problems
                    .push(format!("{context}: unsupported type: {why:?}"));
                Schema::any()
            }
        }
    }

    fn basic(&mut self, b: Basic, context: &str) -> Schema {
        match b {
            Basic::String => Schema::new(SchemaKind::String(StringFormat::Plain)),
            Basic::Date => Schema::new(SchemaKind::String(StringFormat::DateTime)),
            Basic::Boolean => Schema::new(SchemaKind::Bool),
            Basic::Number => Schema::new(SchemaKind::Float {
                bits: 64,
                stringified: false,
            }),
            // Arbitrary precision travels as a decimal string.
            Basic::BigInt => Schema::new(SchemaKind::String(StringFormat::Plain)),
            Basic::Any | Basic::Unknown | Basic::Object => Schema::any(),
            Basic::Null | Basic::Undefined | Basic::Void => Schema::any().nullable(),
            Basic::Never | Basic::Symbol => {
                self.problems
                    .push(format!("{context}: `{b:?}` cannot be encoded as JSON"));
                Schema::any()
            }
        }
    }

    /// An object type: a map when it has only an index signature, else a
    /// struct of its fields.
    pub fn object(&mut self, obj: &ObjectTy<'db>, context: &str) -> Schema {
        if obj.fields.is_empty()
            && let Some((key, value)) = obj.index
        {
            return Schema::new(SchemaKind::Map {
                key: Box::new(self.lower(key, context)),
                value: Box::new(self.lower(value, context)),
            });
        }
        // Named fields beside an index signature: the signature's value is
        // the schema of every other member.
        let additional = obj.index.map(|(_, value)| {
            Box::new(self.lower(value, &format!("{context}, its index signature")))
        });
        let mut fields = Vec::with_capacity(obj.fields.len());
        for field in &obj.fields {
            let field_context = format!("{context}, field {}", field.name);
            let (ft, undefined) = self.member(field.typ, &field_context);
            if ft.marker.is_some() {
                self.problems.push(format!(
                    "{field_context}: `Header`, `Query`, and `Cookie` are only valid on \
                     top-level request or response fields, not nested objects"
                ));
            }
            fields.push(StructField {
                name: field.name.to_string(),
                field: field.name.to_string(),
                schema: ft.schema.with_sensitivity(field.sensitive),
                optional: field.optional || undefined,
                doc: field.doc.as_deref().map(str::to_string),
            });
        }
        Schema::new(SchemaKind::Struct { fields, additional })
    }

    /// The type of a member of an object, and whether it may be `undefined`
    /// (which makes the member optional, as `?:` does). An operator in it
    /// (`User["name"]`) is applied first: it may be what says `undefined`.
    pub fn member(&mut self, t: Ty<'db>, context: &str) -> (FieldType<'db>, bool) {
        let waiting =
            matches!(t.kind(self.db), TyKind::Deferred { .. }) && !mentions_param(self.db, t);
        if !waiting {
            let (typ, undefined) = self.split_undefined(t);
            return (self.field_type(typ, context), undefined);
        }
        if !self.enter(t, context) {
            return (
                FieldType {
                    schema: Schema::any(),
                    typ: t,
                    marker: None,
                },
                false,
            );
        }
        let applied = concrete(self.db, self.ws, t);
        let (typ, undefined) = self.split_undefined(applied);
        let ft = self.field_type(typ, context);
        self.inlining.pop();
        (ft, undefined)
    }

    /// `T | undefined` is `T`, with the field optional, as `?:` makes it.
    fn split_undefined(&self, t: Ty<'db>) -> (Ty<'db>, bool) {
        let TyKind::Union(parts) = t.kind(self.db) else {
            return (t, false);
        };
        let kept: Vec<Ty<'db>> = parts
            .iter()
            .copied()
            .filter(|p| !matches!(p.kind(self.db), TyKind::Basic(Basic::Undefined)))
            .collect();
        if kept.len() == parts.len() {
            return (t, false);
        }
        let t = match kept.len() {
            0 => Ty::new(self.db, TyKind::Basic(Basic::Undefined)),
            1 => kept[0],
            _ => Ty::new(self.db, TyKind::Union(kept)),
        };
        (t, true)
    }

    /// An intersection's validation markers, as rules, and the rest.
    fn split_rules(&mut self, parts: Vec<Ty<'db>>) -> (Vec<Rule>, Vec<Ty<'db>>) {
        let mut rules = Vec::new();
        let mut rest = Vec::new();
        for part in parts {
            match self.validation(part) {
                Some(found) => rules.extend(found),
                None => rest.push(part),
            }
        }
        (rules, rest)
    }

    /// `t` as validation, every rule of it, if that is all it is: a
    /// validation marker, markers joined with `&` (every one of them) or
    /// with `|` (any one), in parentheses or behind an alias as they may be
    /// (`number & (Min<1> & Max<10>)`, `string & (IsEmail | IsURL)`).
    fn validation(&mut self, t: Ty<'db>) -> Option<Vec<Rule>> {
        self.validation_at(t, 0)
    }

    fn validation_at(&mut self, t: Ty<'db>, depth: u32) -> Option<Vec<Rule>> {
        if depth > 8 {
            return None;
        }
        if let Some((name, args)) = self.api_type(t) {
            if matches!(&*name, "Header" | "Query" | "Cookie" | "HttpStatus") {
                return None;
            }
            return Some(
                self.rule(&name, &args, "a validation marker")
                    .into_iter()
                    .collect(),
            );
        }
        match t.kind(self.db) {
            TyKind::Intersection(parts) if !parts.is_empty() => {
                let mut rules = Vec::new();
                for part in parts {
                    rules.extend(self.validation_at(part, depth + 1)?);
                }
                Some(rules)
            }
            TyKind::Union(parts) if !parts.is_empty() => {
                let mut alternatives = Vec::with_capacity(parts.len());
                for part in parts {
                    alternatives.push(self.validation_at(part, depth + 1)?);
                }
                Some(vec![Rule::AnyOf(alternatives)])
            }
            // An alias of markers: `type Port = Min<1> & Max<65535>`.
            TyKind::Named { def, .. }
                if def
                    .decl(self.db)
                    .is_some_and(|d| matches!(d.kind, DeclKind::TypeAlias { .. })) =>
            {
                let expanded = underlying(self.db, self.ws, t);
                self.validation_at(expanded, depth + 1)
            }
            _ => None,
        }
    }

    fn intersection(&mut self, parts: Vec<Ty<'db>>, context: &str) -> Schema {
        let (rules, rest) = self.split_rules(parts);
        let mut schema = match rest.as_slice() {
            [] => Schema::any(),
            [one] => self.lower(*one, context),
            _ => {
                let merged = concrete(
                    self.db,
                    self.ws,
                    Ty::new(self.db, TyKind::Intersection(rest)),
                );
                match merged.kind(self.db) {
                    TyKind::Object(obj) => self.object(&obj, context),
                    TyKind::Intersection(_) => {
                        self.problems
                            .push(format!("{context}: unsupported intersection type"));
                        Schema::any()
                    }
                    _ => self.lower(merged, context),
                }
            }
        };
        self.constrain(&mut schema, rules, context);
        schema
    }

    /// Adds `rules` to `schema`, reporting those that are not about a value
    /// of its type: a length of a number, a bound of a string.
    fn constrain(&mut self, schema: &mut Schema, rules: Vec<Rule>, context: &str) {
        /// What a rule constrains.
        #[derive(Clone, Copy, PartialEq)]
        enum Of {
            Number,
            Text,
            Length,
        }
        fn of(rule: &Rule) -> Vec<(Of, &'static str)> {
            match rule {
                Rule::Min(_) => vec![(Of::Number, "Min")],
                Rule::Max(_) => vec![(Of::Number, "Max")],
                Rule::MinLen(_) => vec![(Of::Length, "MinLen")],
                Rule::MaxLen(_) => vec![(Of::Length, "MaxLen")],
                Rule::StartsWith(_) => vec![(Of::Text, "StartsWith")],
                Rule::EndsWith(_) => vec![(Of::Text, "EndsWith")],
                Rule::MatchesRegexp(_) => vec![(Of::Text, "MatchesRegexp")],
                Rule::IsEmail => vec![(Of::Text, "IsEmail")],
                Rule::IsUrl => vec![(Of::Text, "IsURL")],
                Rule::AnyOf(alternatives) => alternatives.iter().flatten().flat_map(of).collect(),
            }
        }
        /// Whether a value of `kind` may be what a rule constrains; `None`
        /// where the schema does not say (a named type, any value).
        fn holds(kind: &SchemaKind, what: Of) -> Option<bool> {
            Some(match kind {
                SchemaKind::String(_) => matches!(what, Of::Text | Of::Length),
                SchemaKind::Int { .. } | SchemaKind::Float { .. } => what == Of::Number,
                SchemaKind::Array { .. } => what == Of::Length,
                SchemaKind::Bool
                | SchemaKind::Bytes { .. }
                | SchemaKind::Struct { .. }
                | SchemaKind::Map { .. } => false,
                SchemaKind::Literal(Literal::Str(_)) => matches!(what, Of::Text | Of::Length),
                SchemaKind::Literal(Literal::Number(_)) => what == Of::Number,
                SchemaKind::Literal(Literal::Bool(_)) => false,
                SchemaKind::Union(members) => {
                    let mut any = Some(false);
                    for m in members {
                        match holds(&m.kind, what) {
                            Some(true) => return Some(true),
                            None => any = None,
                            Some(false) => {}
                        }
                    }
                    return any;
                }
                SchemaKind::Any | SchemaKind::Ref { .. } | SchemaKind::TypeParam(_) => return None,
            })
        }
        for rule in &rules {
            for (what, name) in of(rule) {
                if holds(&schema.kind, what) == Some(false) {
                    let takes = match what {
                        Of::Number => "a number",
                        Of::Text => "a string",
                        Of::Length => "a string or an array",
                    };
                    self.problems.push(format!(
                        "{context}: {name} constrains {takes}, which this is not"
                    ));
                }
            }
        }
        schema.rules.extend(rules);
    }

    /// A validation marker's rule: `MinLen<3>`, `IsEmail`, ….
    fn rule(&mut self, name: &str, args: &[Ty<'db>], context: &str) -> Option<Rule> {
        let db = self.db;
        let num = |i: usize| -> Option<f64> {
            args.get(i).and_then(|a| match a.kind(db) {
                TyKind::Literal(Lit::Num(n)) => Some(n),
                _ => None,
            })
        };
        let s = |i: usize| -> Option<String> {
            args.get(i).and_then(|a| match a.kind(db) {
                TyKind::Literal(Lit::Str(v)) => Some(v.to_string()),
                _ => None,
            })
        };
        let rule = match name {
            "Min" => Rule::Min(number(num(0)?)),
            "Max" => Rule::Max(number(num(0)?)),
            "MinLen" => Rule::MinLen(num(0)? as u64),
            "MaxLen" => Rule::MaxLen(num(0)? as u64),
            "StartsWith" => Rule::StartsWith(s(0)?),
            "EndsWith" => Rule::EndsWith(s(0)?),
            "MatchesRegexp" => Rule::MatchesRegexp(s(0)?),
            "IsEmail" => Rule::IsEmail,
            "IsURL" => Rule::IsUrl,
            other => {
                self.problems
                    .push(format!("{context}: {other} is not a validation marker"));
                return None;
            }
        };
        Some(rule)
    }

    /// Whether the generic declaration `def` is what only its arguments
    /// decide: its definition holds a type that waits for a parameter (a
    /// conditional type on one, `keyof T`, `Omit<T, K>`, a mapped type over
    /// one), itself or through another such declaration it passes a
    /// parameter to. It cannot be declared once, with parameters.
    fn decided_by_arguments(&mut self, def: Def<'db>) -> bool {
        match self.open.get(&def) {
            Some(Some(known)) => return *known,
            // Within its own definition: decided by the rest of it.
            Some(None) => return false,
            None => {}
        }
        self.open.insert(def, None);
        let body = type_of_def(self.db, self.ws, def);
        let open = self.waits(body, 0);
        self.open.insert(def, Some(open));
        open
    }

    /// Whether `t`, within a generic declaration, waits for a parameter.
    fn waits(&mut self, t: Ty<'db>, depth: u32) -> bool {
        if depth > 32 {
            return false;
        }
        let db = self.db;
        let within: Vec<Ty<'db>> = match t.kind(db) {
            TyKind::Conditional { .. } => return true,
            // One a member's type left unapplied is not up to a parameter.
            TyKind::Deferred { .. } => return mentions_param(db, t),
            TyKind::Array(e) => vec![e],
            TyKind::Tuple(els) => els.iter().map(|e| e.typ).collect(),
            TyKind::Object(o) => o
                .fields
                .iter()
                .map(|f| f.typ)
                .chain(o.index.iter().flat_map(|(k, v)| [*k, *v]))
                .collect(),
            TyKind::Union(p) | TyKind::Intersection(p) => p,
            // A parameter passed on to a declaration its arguments decide.
            TyKind::Named { def, args } => {
                let passes = args.iter().any(|a| mentions_param(db, *a));
                if passes && self.decided_by_arguments(def) {
                    return true;
                }
                args
            }
            _ => return false,
        };
        within.into_iter().any(|t| self.waits(t, depth + 1))
    }

    /// The schema of `t` written out where it is used: a use of a generic
    /// declaration its arguments decide, or an operator's result.
    fn inline(&mut self, t: Ty<'db>, context: &str) -> Schema {
        if !self.enter(t, context) {
            return Schema::any();
        }
        let expanded = concrete(self.db, self.ws, t);
        let schema = if expanded == t {
            // An operator that is its own operand.
            self.problems.push(format!(
                "{context}: a type that refers to itself without end has no schema"
            ));
            Schema::any()
        } else {
            self.lower(expanded, context)
        };
        self.inlining.pop();
        schema
    }

    /// Begins writing out `t`, a type with no name a schema could refer to.
    /// `false`, reported, when it is being written out already: it holds
    /// itself, and written out would not end.
    fn enter(&mut self, t: Ty<'db>, context: &str) -> bool {
        if self.inlining.contains(&t) || self.inlining.len() >= MAX_WRITTEN_OUT {
            // Where it began to repeat, not every level since.
            let mut at: String = context.chars().take(120).collect();
            if at.len() < context.len() {
                at.push('…');
            }
            self.problems.push(format!(
                "{at}: the type written out here holds itself, and its schema would not end: \
                 give the part that repeats a name (`type Name = …`) to refer to"
            ));
            return false;
        }
        self.inlining.push(t);
        true
    }

    /// Refers to the named type `def`, declaring it later.
    fn refer(&mut self, def: Def<'db>) -> TypeRef {
        if let Some(ty) = self.referred.get(&def) {
            return ty.clone();
        }
        let ty = TypeRef {
            package: def.module(self.db).path(self.db).to_string(),
            name: def.name(self.db).to_string(),
        };
        self.referred.insert(def, ty.clone());
        self.pending.push(def);
        ty
    }

    fn declare(&mut self, def: Def<'db>) -> TypeDecl {
        let db = self.db;
        let ty = self.referred[&def].clone();
        let (type_params, doc) = match def.decl(db) {
            Some(decl) => (
                match &decl.kind {
                    DeclKind::Interface { type_params, .. }
                    | DeclKind::TypeAlias { type_params, .. }
                    | DeclKind::Class { type_params, .. } => {
                        type_params.iter().map(|p| p.name.to_string()).collect()
                    }
                    _ => Vec::new(),
                },
                decl.doc.as_ref().map(|d| d.to_string()),
            ),
            None => (Vec::new(), None),
        };
        let body = encore_tstypes::type_of_def(db, self.ws, def);
        let context = format!("type {}", ty.name);
        let schema = match body.kind(db) {
            TyKind::Object(obj) => self.object(&obj, &context),
            _ => self.lower(body, &context),
        };
        TypeDecl {
            enum_values: Vec::new(),
            ty,
            doc,
            type_params,
            schema,
        }
    }
}

/// A number as written: `1`, not `1.0`.
fn number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// Whether `t` mentions a type parameter of the declaration it is in.
fn mentions_param<'db>(db: &'db dyn salsa::Database, t: Ty<'db>) -> bool {
    match t.kind(db) {
        TyKind::Param { .. } | TyKind::Conditional { .. } => true,
        TyKind::Deferred { env, .. } => env.iter().any(|b| mentions_param(db, b.typ)),
        TyKind::Array(e) => mentions_param(db, e),
        TyKind::Tuple(els) => els.iter().any(|e| mentions_param(db, e.typ)),
        TyKind::Object(o) => {
            o.fields.iter().any(|f| mentions_param(db, f.typ))
                || o.index
                    .is_some_and(|(k, v)| mentions_param(db, k) || mentions_param(db, v))
        }
        TyKind::Union(p) | TyKind::Intersection(p) => p.iter().any(|t| mentions_param(db, *t)),
        TyKind::Named { args, .. } | TyKind::Unresolved { args, .. } => {
            args.iter().any(|t| mentions_param(db, *t))
        }
        _ => false,
    }
}
