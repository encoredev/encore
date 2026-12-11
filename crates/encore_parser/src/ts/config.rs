//! A TypeScript config's schema, derived from the type it is declared with
//! (see [`crate::config`]).
//!
//! `export const checkout = config<Checkout>("checkout")` names `Checkout`;
//! this resolves it through `encore_tstypes` — imports, re-exports, aliases,
//! interface `extends`, generics and the utility types — and lowers it, and
//! every type it holds, to an [`encore_appconfig::schema::Document`].
//!
//! TypeScript has no decoder: the value the code gets is the JSON, as the
//! schema shapes it. So the schema must say exactly what the type says, and a
//! type it cannot say — a class, a `Date`, a union whose members it can't
//! tell apart — is refused, with a diagnostic, rather than described loosely.
//!
//! The SDK's own types are recognized before anything is expanded: the
//! constraint markers (`Min<1>`, `MaxLen<64>`, …), `Duration` and
//! `Secret<"Name">`, whose secret is read in the config's own scope. Installed packages are not part of the workspace, so those usually
//! arrive unresolved, by name; when the SDK is a local module they resolve,
//! and are told apart from the app's own types by the `~encore.*` brand each
//! declares.

use std::collections::{BTreeMap, HashMap};

use encore_appconfig::schema::{Document, Property, Schema, StringFormat};
use encore_tstypes::items::{DeclKey, DeclKind, Lit, TypeExpr};
use encore_tstypes::ty::{Basic, Invalid, ObjectTy, TyKind};
use encore_tstypes::{Def, Env, ModuleOrigin, TsModule, TsWorkspace, Ty};
use oxc_allocator::Allocator;
use oxc_ast::ast;
use oxc_span::{GetSpan, SourceType};
use salsa::Accumulator;
use serde_json::{Value, json};

use crate::config::{ConfigLowering, SecretSite};
use crate::db::Db;
use crate::ir::{ConfigScope, Diagnostic, ErrorCode, Resource, SecretScope, SourceRange};
use crate::queries::{Diag, Item, SourceFile, Workspace, files_by_id};

mod pubsub;

/// A topic's declared JSON wire schema, or `None` if its shape is unknown.
pub(crate) fn pubsub_schema(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: &str,
) -> Option<encore_lib::schemapb::Schema> {
    cached_pubsub_schema(db, ws, file, bind.to_owned()).clone()
}

// Backdate unchanged schemas before invalidation reaches app metadata.
#[salsa::tracked(returns(ref))]
fn cached_pubsub_schema(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: String,
) -> Option<encore_lib::schemapb::Schema> {
    pubsub::schema(db, ws, file, &bind)
}

/// Lowers the type of the config `item`, declared in `file`. Reports what it
/// cannot describe.
#[salsa::tracked(returns(ref))]
pub fn ts_config_lowering<'db>(
    db: &'db dyn Db,
    ws: Workspace,
    file: SourceFile,
    item: Item<'db>,
) -> ConfigLowering {
    let Resource::Config(config) = item.data(db) else {
        return ConfigLowering::default();
    };
    let Some(tsws) = ws.ts(db) else {
        return ConfigLowering::default();
    };
    let Some(module) = crate::ts_workspace::app_module(db, tsws, file) else {
        return ConfigLowering::default();
    };
    let Some(bind) = item.bind_name(db).clone() else {
        return ConfigLowering::default();
    };
    // The walk checked there is one type argument; read it from the text.
    let Some((expr, (lo, hi))) = declared_type(file.text(db), &bind) else {
        return ConfigLowering::default();
    };
    let declared_at = SourceRange::new(file.file_id(db), lo, hi);

    let mut l = Lowerer {
        db,
        ws,
        tsws,
        config_scope: config.scope,
        context_field: false,
        defs: BTreeMap::new(),
        keys: HashMap::new(),
        taken: HashMap::new(),
        docs: HashMap::new(),
        def_ranges: HashMap::new(),
        applying: Vec::new(),
        sites: Vec::new(),
        diagnostics: Vec::new(),
    };
    let ty = encore_tstypes::resolve_type_expr(db, tsws, module, &expr, &Env::default());
    let at = At {
        path: String::new(),
        range: declared_at,
    };
    let root = l.lower(ty, &at);
    for d in &l.diagnostics {
        Diag(d.clone()).accumulate(db);
    }
    let Some(root) = root else {
        return ConfigLowering::default();
    };
    if !l.diagnostics.is_empty() {
        return ConfigLowering::default();
    }
    if root.optional || root.nullable {
        Diag(Diagnostic::error(
            ErrorCode::UnsupportedConfigType,
            "a config value cannot be `null` or `undefined`: declare a non-nullable top-level type",
            Some(declared_at),
        ))
        .accumulate(db);
        return ConfigLowering::default();
    }
    // The runtime puts a secret's placeholder at its field, and the value
    // itself is no field.
    if matches!(root.schema, Schema::Secret { .. }) {
        Diag(Diagnostic::error(
            ErrorCode::UnsupportedConfigType,
            "a config cannot be a bare `Secret`: put it in a field of a config object, e.g. \
             `{ apiKey: Secret<\"StripeKey\"> }`",
            Some(declared_at),
        ))
        .accumulate(db);
        return ConfigLowering::default();
    }

    let root_doc = match &root.schema {
        Schema::Ref(name) => l.docs.get(name).cloned().flatten(),
        _ => None,
    };
    let mut doc = Document {
        root: root.schema,
        defs: l.defs,
        description: item.doc(db).clone().or(root_doc),
    };
    inline_root(&mut doc);
    if crate::config::refuse_secrets_in_collections(db, &doc, declared_at) {
        return ConfigLowering::default();
    }
    if crate::config::refuse_recursive_secrets(
        db,
        &doc,
        |name| l.def_ranges.get(name).copied(),
        declared_at,
    ) {
        return ConfigLowering::default();
    }
    ConfigLowering {
        schema: crate::config::lowered(&doc),
        secret_sites: l.sites,
    }
}

/// The JSON Schema of the type the Request Context field Bind `bind`, in
/// `file`, is declared with: `User` in `const user = new Field<User>("user")`
/// or `Field.named<User>("user")`. `None` when it cannot be described, which
/// is reported, or there is no such Bind.
///
/// A field's value is JSON, as a config's is, so its schema is derived by the
/// same rules, but for its root, which may be any of the types, and secrets,
/// which a field cannot hold.
#[salsa::tracked(returns(ref))]
pub fn ts_context_field_schema(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: String,
) -> Option<String> {
    let tsws = ws.ts(db)?;
    let module = crate::ts_workspace::app_module(db, tsws, file)?;
    // A declaration without a type argument is reported by the walk.
    let (expr, (lo, hi)) = bound_field_type(file.text(db), &bind)?;
    let mut l = Lowerer {
        db,
        ws,
        tsws,
        config_scope: ConfigScope::Global,
        context_field: true,
        defs: BTreeMap::new(),
        keys: HashMap::new(),
        taken: HashMap::new(),
        docs: HashMap::new(),
        def_ranges: HashMap::new(),
        applying: Vec::new(),
        sites: Vec::new(),
        diagnostics: Vec::new(),
    };
    let ty = encore_tstypes::resolve_type_expr(db, tsws, module, &expr, &Env::default());
    let at = At {
        path: String::new(),
        range: SourceRange::new(file.file_id(db), lo, hi),
    };
    let root = l.lower(ty, &at);
    for d in &l.diagnostics {
        Diag(d.clone()).accumulate(db);
    }
    let root = root?;
    if !l.diagnostics.is_empty() {
        return None;
    }
    let mut doc = Document {
        root: root.schema(),
        defs: l.defs,
        description: None,
    };
    inline_root(&mut doc);
    crate::config::lowered(&doc).json_schema
}

/// The type argument of the module-level `const <bind> = new Field<T>(…)` or
/// `= Field.named<T>(…)`, lowered to `encore_tstypes`' type expression, with
/// its byte range.
fn bound_field_type(text: &str, bind: &str) -> Option<(TypeExpr, (u32, u32))> {
    let allocator = Allocator::default();
    let parsed =
        oxc_parser::Parser::new(&allocator, text, SourceType::ts().with_module(true)).parse();
    let docs = encore_tstypes::DocComments::build(text, &parsed.program);
    for stmt in &parsed.program.body {
        let decl = match stmt {
            ast::Statement::VariableDeclaration(d) => &**d,
            ast::Statement::ExportNamedDeclaration(e) => match &e.declaration {
                Some(ast::Declaration::VariableDeclaration(d)) => &**d,
                _ => continue,
            },
            _ => continue,
        };
        for declarator in &decl.declarations {
            let ast::BindingPattern::BindingIdentifier(id) = &declarator.id else {
                continue;
            };
            if id.name != bind {
                continue;
            }
            let args = match &declarator.init {
                Some(ast::Expression::NewExpression(new)) => new.type_arguments.as_ref(),
                Some(ast::Expression::CallExpression(call)) => call.type_arguments.as_ref(),
                _ => None,
            };
            let arg = args?.params.first()?;
            let span = arg.span();
            return Some((
                encore_tstypes::lower_type(arg, &docs),
                (span.start, span.end),
            ));
        }
    }
    None
}

/// The type argument of the module-level `const <bind> = config<T>(…)`,
/// lowered to `encore_tstypes`' type expression, with its byte range.
fn declared_type(text: &str, bind: &str) -> Option<(TypeExpr, (u32, u32))> {
    let allocator = Allocator::default();
    let parsed =
        oxc_parser::Parser::new(&allocator, text, SourceType::ts().with_module(true)).parse();
    let docs = encore_tstypes::DocComments::build(text, &parsed.program);
    for stmt in &parsed.program.body {
        let decl = match stmt {
            ast::Statement::VariableDeclaration(d) => &**d,
            ast::Statement::ExportNamedDeclaration(e) => match &e.declaration {
                Some(ast::Declaration::VariableDeclaration(d)) => &**d,
                _ => continue,
            },
            _ => continue,
        };
        for declarator in &decl.declarations {
            let ast::BindingPattern::BindingIdentifier(id) = &declarator.id else {
                continue;
            };
            if id.name != bind {
                continue;
            }
            let Some(ast::Expression::CallExpression(call)) = &declarator.init else {
                continue;
            };
            let arg = call.type_arguments.as_ref()?.params.first()?;
            let span = arg.span();
            return Some((
                encore_tstypes::lower_type(arg, &docs),
                (span.start, span.end),
            ));
        }
    }
    None
}

/// The root definition, written at the root when nothing else refers to it,
/// so the schema reads as the type rather than as a reference to it.
fn inline_root(doc: &mut Document) {
    let Schema::Ref(name) = &doc.root else {
        return;
    };
    let name = name.clone();
    if doc.defs.values().any(|s| refers_to(s, &name)) {
        return;
    }
    if let Some(schema) = doc.defs.remove(&name) {
        doc.root = schema;
    }
}

fn refers_to(s: &Schema, name: &str) -> bool {
    match s {
        Schema::Ref(n) => n == name,
        Schema::Array { items, .. } => refers_to(items, name),
        Schema::Map { values } => refers_to(values, name),
        Schema::Nullable(inner) => refers_to(inner, name),
        Schema::OneOf(branches) => branches.iter().any(|b| refers_to(b, name)),
        Schema::Object(props) => props.iter().any(|p| refers_to(&p.schema, name)),
        _ => false,
    }
}

/// A lowered type: its schema, and whether `undefined` (so the property
/// holding it may be left out) or `null` is among its values.
struct Lowered {
    schema: Schema,
    optional: bool,
    nullable: bool,
}

impl Lowered {
    fn of(schema: Schema) -> Self {
        Lowered {
            schema,
            optional: false,
            nullable: false,
        }
    }

    /// The schema, `null` allowed when the type allows it.
    fn schema(self) -> Schema {
        if self.nullable {
            Schema::Nullable(Box::new(self.schema))
        } else {
            self.schema
        }
    }
}

/// Where in the config's type a type is: the path to it, for messages; the
/// range a diagnostic points at — the nearest declaration of the app's that
/// holds it, or else the config's type argument.
#[derive(Clone)]
struct At {
    path: String,
    range: SourceRange,
}

impl At {
    fn field(&self, name: &str) -> At {
        At {
            path: if self.path.is_empty() {
                name.to_string()
            } else {
                format!("{}.{name}", self.path)
            },
            ..self.clone()
        }
    }

    fn inside(&self, suffix: &str) -> At {
        At {
            path: format!("{}{suffix}", self.path),
            ..self.clone()
        }
    }

    fn at(&self, range: Option<SourceRange>) -> At {
        At {
            range: range.unwrap_or(self.range),
            ..self.clone()
        }
    }

    /// `` `promo.code`: `` before a message, or nothing at the root.
    fn prefix(&self) -> String {
        if self.path.is_empty() {
            String::new()
        } else {
            format!("`{}`: ", self.path)
        }
    }
}

/// One of the SDK's types, recognized before it is expanded.
enum Sdk<'db> {
    /// A constraint marker, with its type argument (none for `Int`).
    Marker(Marker, Option<Ty<'db>>),
    Duration,
    /// `Secret<"Name">` or `OptionalSecret<"Name">`: a field reading the secret
    /// of that name, in the config's own scope.
    Secret {
        name: Option<String>,
        optional: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Marker {
    Min,
    Max,
    Int,
    MinLen,
    MaxLen,
    Pattern,
    MinItems,
    MaxItems,
}

impl Marker {
    const ALL: [Marker; 8] = [
        Marker::Min,
        Marker::Max,
        Marker::Int,
        Marker::MinLen,
        Marker::MaxLen,
        Marker::Pattern,
        Marker::MinItems,
        Marker::MaxItems,
    ];

    fn written(self) -> &'static str {
        match self {
            Marker::Min => "Min",
            Marker::Max => "Max",
            Marker::Int => "Int",
            Marker::MinLen => "MinLen",
            Marker::MaxLen => "MaxLen",
            Marker::Pattern => "Pattern",
            Marker::MinItems => "MinItems",
            Marker::MaxItems => "MaxItems",
        }
    }

    /// The brand the SDK's declaration of the marker carries.
    fn brand(self) -> &'static str {
        match self {
            Marker::Min => "~encore.min",
            Marker::Max => "~encore.max",
            Marker::Int => "~encore.int",
            Marker::MinLen => "~encore.min_len",
            Marker::MaxLen => "~encore.max_len",
            Marker::Pattern => "~encore.pattern",
            Marker::MinItems => "~encore.min_items",
            Marker::MaxItems => "~encore.max_items",
        }
    }

    fn of_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.written() == name)
    }
}

struct Lowerer<'db> {
    db: &'db dyn Db,
    ws: Workspace,
    tsws: TsWorkspace,
    config_scope: ConfigScope,
    /// Whether the type is a Request Context field's, which holds no secret.
    context_field: bool,
    defs: BTreeMap<String, Schema>,
    /// The definition each named type has been given.
    keys: HashMap<Ty<'db>, String>,
    /// Which named type holds each definition name.
    taken: HashMap<String, Ty<'db>>,
    docs: HashMap<String, Option<String>>,
    /// Where each definition is declared.
    def_ranges: HashMap<String, SourceRange>,
    /// The members' types whose operator (`Partial<Limits>`) is being
    /// applied and lowered, outermost first.
    applying: Vec<Ty<'db>>,
    sites: Vec<SecretSite>,
    diagnostics: Vec<Diagnostic>,
}

impl<'db> Lowerer<'db> {
    fn sdb(&self) -> &'db dyn salsa::Database {
        self.db
    }

    /// The kind of `t`; of what its operator gives, for a member's type
    /// that has one yet to be applied (`Partial<Limits>`, `Limits["max"]`).
    fn kind(&self, t: Ty<'db>) -> TyKind<'db> {
        match t.kind(self.sdb()) {
            TyKind::Deferred { .. } => self.concrete(t).kind(self.sdb()),
            kind => kind,
        }
    }

    fn concrete(&self, t: Ty<'db>) -> Ty<'db> {
        encore_tstypes::concrete(self.sdb(), self.tsws, t)
    }

    fn error(&mut self, at: &At, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic::error(
            ErrorCode::UnsupportedConfigType,
            format!("{}{}", at.prefix(), message.into()),
            Some(at.range),
        ));
    }

    fn lower(&mut self, t: Ty<'db>, at: &At) -> Option<Lowered> {
        // A member's type with an operator yet to be applied: what it gives.
        if matches!(t.kind(self.sdb()), TyKind::Deferred { .. }) {
            let applied = self.concrete(t);
            if applied != t {
                if self.applying.contains(&t) {
                    self.error(
                        at,
                        "the type written out here holds itself, and would not end: give the \
                         part that repeats a name (`type Name = …`)",
                    );
                    return None;
                }
                self.applying.push(t);
                let lowered = self.lower(applied, at);
                self.applying.pop();
                return lowered;
            }
        }
        if let Some(sdk) = self.sdk(t) {
            return self.lower_sdk(sdk, at);
        }
        match self.kind(t) {
            TyKind::Basic(b) => self.basic(b, at),
            TyKind::Literal(lit) => Some(Lowered::of(Schema::Const(literal(&lit)))),
            TyKind::Array(elem) => {
                let items = self.lower(elem, &at.inside("[]"))?;
                if items.optional {
                    self.error(at, "an array element can't be `undefined` in JSON");
                    return None;
                }
                if !self.no_secret(&items.schema, "list", at) {
                    return None;
                }
                Some(Lowered::of(Schema::array(items.schema())))
            }
            TyKind::Tuple(_) => {
                self.error(
                    at,
                    "a tuple is not supported in a config's type; use an object",
                );
                None
            }
            TyKind::Object(obj) => self.object(obj, at),
            TyKind::Union(parts) => self.union(parts, at),
            TyKind::Intersection(parts) => self.intersection(t, parts, at),
            TyKind::Named { def, .. } => self.named(t, def, at),
            TyKind::Param { name, .. } => {
                self.error(at, format!("type parameter `{name}` has no type argument"));
                None
            }
            TyKind::Function => {
                self.error(at, "functions are not supported in config types");
                None
            }
            TyKind::Conditional { .. } | TyKind::Deferred { .. } | TyKind::Infer(_) => {
                self.error(
                    at,
                    "types that depend on an unresolved type parameter are not supported in \
                     config types",
                );
                None
            }
            TyKind::Unresolved { name, .. } => {
                self.error(
                    at,
                    format!(
                        "Encore cannot inspect `{name}` because it is a global or external package \
                         type; declare the type in your app instead"
                    ),
                );
                None
            }
            TyKind::Invalid(why) => {
                let why = match why {
                    Invalid::Cyclic => "it refers to itself".to_string(),
                    Invalid::Unsupported(what) => what.to_string(),
                };
                self.error(at, format!("Encore cannot describe this type: {why}"));
                None
            }
        }
    }

    fn basic(&mut self, b: Basic, at: &At) -> Option<Lowered> {
        let schema = match b {
            Basic::String => Schema::string(),
            Basic::Number => Schema::number(),
            Basic::Boolean => Schema::Bool,
            Basic::Unknown => Schema::Any,
            Basic::Null => {
                return Some(Lowered {
                    schema: Schema::Const(Value::Null),
                    optional: false,
                    nullable: false,
                });
            }
            Basic::Undefined | Basic::Void => {
                return Some(Lowered {
                    schema: Schema::Any,
                    optional: true,
                    nullable: false,
                });
            }
            Basic::Any => {
                self.error(
                    at,
                    "`any` cannot be validated in a config type: use `unknown` for an arbitrary \
                     JSON value, or specify a concrete type",
                );
                return None;
            }
            Basic::Date => {
                self.error(
                    at,
                    "`Date` is not a JSON type: store timestamps as a `string`",
                );
                return None;
            }
            Basic::BigInt => {
                self.error(at, "`bigint` is not a JSON type: use `number` instead");
                return None;
            }
            Basic::Object => {
                self.error(
                    at,
                    "`object` does not describe its fields: declare an object type with fields, \
                     or use `Record<string, unknown>`",
                );
                return None;
            }
            Basic::Symbol | Basic::Never => {
                self.error(at, "this type has no JSON representation");
                return None;
            }
        };
        Some(Lowered::of(schema))
    }

    fn object(&mut self, obj: ObjectTy<'db>, at: &At) -> Option<Lowered> {
        if let Some((key, value)) = obj.index {
            if obj.fields.iter().any(|f| !f.name.starts_with("~encore.")) {
                self.error(
                    at,
                    "an object with both fields and an index signature is not supported: use one \
                     or the other",
                );
                return None;
            }
            if !matches!(self.kind(key), TyKind::Basic(Basic::String)) {
                self.error(at, "map keys in config must be strings");
                return None;
            }
            let values = self.lower(value, &at.inside("[*]"))?;
            if !self.no_secret(&values.schema, "map", at) {
                return None;
            }
            return Some(Lowered::of(Schema::Map {
                values: Box::new(values.schema()),
            }));
        }
        let mut props = Vec::new();
        let mut ok = true;
        for field in obj.fields {
            if field.name.starts_with("~encore.") {
                continue;
            }
            let sites_before = self.sites.len();
            match self.lower(field.typ, &at.field(&field.name)) {
                Some(l) => {
                    // A secret field is never written in a file.
                    let secret = matches!(l.schema, Schema::Secret { .. });
                    let optional = field.optional || l.optional;
                    let required = !optional && !secret;
                    // An optional or nullable secret field (`key?: Secret<"K">`
                    // or `key: Secret<"K"> | null`) is left out/null by the
                    // runtime when the secret has no value, so it may reference
                    // an `optionalSecret` declaration.
                    if secret && (optional || l.nullable) {
                        for site in &mut self.sites[sites_before..] {
                            site.optional = true;
                        }
                    }
                    // An optional secret field is there only when its secret
                    // has a value; the runtime knows it for optional as it
                    // does `Secret | null`, by its allowing `null`.
                    let schema = if secret && optional && !l.nullable {
                        Schema::Nullable(Box::new(l.schema))
                    } else {
                        l.schema()
                    };
                    props.push(
                        Property::new(field.name.to_string(), schema, required)
                            .description(field.doc.as_deref().map(str::to_string)),
                    );
                }
                None => ok = false,
            }
        }
        ok.then(|| Lowered::of(Schema::Object(props)))
    }

    fn union(&mut self, parts: Vec<Ty<'db>>, at: &At) -> Option<Lowered> {
        let mut optional = false;
        let mut nullable = false;
        let mut rest = Vec::new();
        for part in parts {
            match self.kind(part) {
                TyKind::Basic(Basic::Undefined | Basic::Void) => optional = true,
                TyKind::Basic(Basic::Null) => nullable = true,
                _ => rest.push(part),
            }
        }
        let with = |schema: Schema| Lowered {
            schema,
            optional,
            nullable,
        };
        match rest.as_slice() {
            [] => {
                self.error(
                    at,
                    "a config field type cannot be only `null` or `undefined`",
                );
                return None;
            }
            [one] => {
                let l = self.lower(*one, at)?;
                return Some(Lowered {
                    schema: l.schema,
                    optional: optional || l.optional,
                    nullable: nullable || l.nullable,
                });
            }
            _ => {}
        }

        // Literals: an enum.
        let literals: Option<Vec<Value>> = rest
            .iter()
            .map(|p| match self.kind(*p) {
                TyKind::Literal(lit) => Some(literal(&lit)),
                _ => None,
            })
            .collect();
        if let Some(values) = literals {
            return Some(with(Schema::Enum(values)));
        }

        // Objects tagged by a common literal field: one of them, which the
        // tag says.
        let objects: Option<Vec<ObjectTy<'db>>> = rest
            .iter()
            .map(|p| match self.kind(self.concrete(*p)) {
                TyKind::Object(o) => Some(o),
                _ => None,
            })
            .collect();
        if objects.is_some_and(|objects| self.tagged(&objects)) {
            let mut branches = Vec::new();
            for part in &rest {
                branches.push(self.lower(*part, at)?.schema());
            }
            // A secret field has one path in the value, where the runtime
            // puts its placeholder; a member's fields are there only when a
            // value picks it.
            if branches.iter().any(|b| b.holds_secret(&self.defs)) {
                self.error(
                    at,
                    "a secret field cannot be inside a union because its presence depends on the \
                     active union member; move it to a field alongside the union",
                );
                return None;
            }
            return Some(with(Schema::OneOf(branches)));
        }
        self.error(
            at,
            "cannot distinguish the members of this union: only unions of literals, `T | null`, \
             and object types discriminated by a common literal field (e.g. `kind: \"card\"`) \
             are supported",
        );
        None
    }

    /// Checks that a list's or map's elements hold no secret field: every
    /// element would read the same secret. They may refer to a definition
    /// lowered before, which is looked into too.
    fn no_secret(&mut self, elements: &Schema, collection: &str, at: &At) -> bool {
        if elements.holds_secret(&self.defs) {
            self.error(
                at,
                format!(
                    "a secret field cannot be inside a {collection}: every element would read the \
                     same secret"
                ),
            );
            return false;
        }
        true
    }

    /// Whether some field holds a distinct string literal in every object:
    /// what tells the members of a union apart.
    fn tagged(&self, objects: &[ObjectTy<'db>]) -> bool {
        let Some(first) = objects.first() else {
            return false;
        };
        first.fields.iter().any(|field| {
            let mut seen = Vec::new();
            objects.iter().all(
                |obj| match obj.fields.iter().find(|f| f.name == field.name) {
                    Some(f) if !f.optional => match self.kind(f.typ) {
                        TyKind::Literal(Lit::Str(s)) if !seen.contains(&s) => {
                            seen.push(s);
                            true
                        }
                        _ => false,
                    },
                    _ => false,
                },
            )
        })
    }

    fn intersection(&mut self, t: Ty<'db>, parts: Vec<Ty<'db>>, at: &At) -> Option<Lowered> {
        let mut markers = Vec::new();
        let mut bases = Vec::new();
        for part in parts {
            match self.sdk(part) {
                Some(Sdk::Marker(marker, value)) => markers.push((marker, value)),
                _ => bases.push(part),
            }
        }
        if markers.is_empty() {
            // Object parts merge into one object.
            let merged = self.concrete(t);
            if merged == t {
                self.error(
                    at,
                    "unsupported intersection in config type: only intersections of object types are supported",
                );
                return None;
            }
            return self.lower(merged, at);
        }
        let [base] = bases.as_slice() else {
            self.error(
                at,
                "a constraint must be intersected with a base type, e.g. `number & Min<1>` or `string & MaxLen<64>`",
            );
            return None;
        };
        let mut l = self.lower(*base, at)?;
        for (marker, value) in markers {
            if !self.constrain(&mut l.schema, marker, value, at) {
                return None;
            }
        }
        let crossed = match &l.schema {
            Schema::Number {
                min: Some(a),
                max: Some(b),
            } => a > b,
            Schema::Integer {
                min: Some(a),
                max: Some(b),
            } => a > b,
            Schema::String {
                min_len: Some(a),
                max_len: Some(b),
                ..
            } => a > b,
            Schema::Array {
                min_items: Some(a),
                max_items: Some(b),
                ..
            } => a > b,
            _ => false,
        };
        if crossed {
            self.error(at, "lower bound exceeds upper bound");
            return None;
        }
        Some(l)
    }

    /// Applies a constraint marker to `schema`, which it must suit.
    fn constrain(
        &mut self,
        schema: &mut Schema,
        marker: Marker,
        value: Option<Ty<'db>>,
        at: &At,
    ) -> bool {
        let lit = value.and_then(|v| match self.kind(v) {
            TyKind::Literal(lit) => Some(lit),
            _ => None,
        });
        let num = match &lit {
            Some(Lit::Num(n)) => Some(*n),
            _ => None,
        };
        let count = num
            .filter(|n| *n >= 0.0 && n.fract() == 0.0)
            .map(|n| n as u64);
        let written = marker.written();
        match (marker, &mut *schema) {
            (Marker::Int, Schema::Number { min, max }) => {
                let (min, max) = (*min, *max);
                if min.is_some_and(|m| m.fract() != 0.0) || max.is_some_and(|m| m.fract() != 0.0) {
                    self.error(at, "integer bounds must be whole numbers");
                    return false;
                }
                *schema = Schema::Integer {
                    min: min.map(|m| m as i128),
                    max: max.map(|m| m as i128),
                };
            }
            (Marker::Int, Schema::Integer { .. }) => {}
            (Marker::Min | Marker::Max, Schema::Number { min, max }) => {
                let Some(n) = num else {
                    self.error(at, format!("`{written}` takes a number: `{written}<1>`"));
                    return false;
                };
                if marker == Marker::Min {
                    *min = Some(n);
                } else {
                    *max = Some(n);
                }
            }
            (Marker::Min | Marker::Max, Schema::Integer { min, max }) => {
                let Some(n) = num.filter(|n| n.fract() == 0.0) else {
                    self.error(
                        at,
                        format!("`{written}` on an integer must be a whole number"),
                    );
                    return false;
                };
                if marker == Marker::Min {
                    *min = Some(n as i128);
                } else {
                    *max = Some(n as i128);
                }
            }
            (
                Marker::MinLen | Marker::MaxLen,
                Schema::String {
                    min_len, max_len, ..
                },
            ) => {
                let Some(n) = count else {
                    self.error(
                        at,
                        format!("`{written}` takes a whole number: `{written}<3>`"),
                    );
                    return false;
                };
                if marker == Marker::MinLen {
                    *min_len = Some(n);
                } else {
                    *max_len = Some(n);
                }
            }
            (
                Marker::Pattern,
                Schema::String {
                    pattern,
                    format: None,
                    ..
                },
            ) => {
                let Some(Lit::Str(p)) = &lit else {
                    self.error(at, "`Pattern` takes a string: `Pattern<\"^[A-Z]+$\">`");
                    return false;
                };
                if let Err(e) = regex::Regex::new(p) {
                    self.error(at, format!("the pattern is not a valid regex: {e}"));
                    return false;
                }
                *pattern = Some(p.to_string());
            }
            (
                Marker::MinItems | Marker::MaxItems,
                Schema::Array {
                    min_items,
                    max_items,
                    ..
                },
            ) => {
                let Some(n) = count else {
                    self.error(
                        at,
                        format!("`{written}` takes a whole number: `{written}<1>`"),
                    );
                    return false;
                };
                if marker == Marker::MinItems {
                    *min_items = Some(n);
                } else {
                    *max_items = Some(n);
                }
            }
            (_, other) => {
                let what = match other {
                    Schema::Number { .. } | Schema::Integer { .. } => "a number",
                    Schema::String {
                        format: Some(_), ..
                    } => "a duration",
                    Schema::String { .. } => "a string",
                    Schema::Array { .. } => "an array",
                    _ => "this type",
                };
                self.error(at, format!("`{written}` does not apply to {what}"));
                return false;
            }
        }
        true
    }

    fn named(&mut self, t: Ty<'db>, def: Def<'db>, at: &At) -> Option<Lowered> {
        if let Some(name) = self.keys.get(&t) {
            return Some(Lowered::of(Schema::Ref(name.clone())));
        }
        let type_name = def.name(self.sdb()).to_string();
        let Some(decl) = def.decl(self.sdb()) else {
            self.error(at, format!("Encore cannot find `{type_name}`"));
            return None;
        };
        let (kind, doc, key) = (
            decl.kind.clone(),
            decl.doc.as_deref().map(str::to_string),
            decl.key,
        );
        let here = at.at(self.decl_range(def.module(self.sdb()), key));
        let underlying = encore_tstypes::underlying(self.sdb(), self.tsws, t);
        match kind {
            DeclKind::Class { .. } => {
                self.error(
                    at,
                    format!(
                        "`{type_name}` is a class: config types represent plain data, so declare it \
                         as an interface instead"
                    ),
                );
                None
            }
            DeclKind::Enum { .. } => self.lower(underlying, &here),
            DeclKind::Interface { .. } | DeclKind::TypeAlias { .. } => {
                // Only an object, or a union with one in it, gets a definition
                // of its own: what can refer to itself.
                let defined = match self.kind(self.concrete(underlying)) {
                    TyKind::Object(_) => true,
                    TyKind::Union(parts) => parts
                        .iter()
                        .any(|p| matches!(self.kind(self.concrete(*p)), TyKind::Object(_))),
                    _ => false,
                };
                if !defined {
                    return self.lower(underlying, &here);
                }
                let name = self.name_for(t, &type_name);
                self.keys.insert(t, name.clone());
                let lowered = self.lower(underlying, &here)?;
                if lowered.optional || lowered.nullable {
                    // `type Maybe = Promo | null`: written in place, so the
                    // property holding it says so.
                    self.keys.remove(&t);
                    self.taken.remove(&name);
                    return Some(lowered);
                }
                self.defs.insert(name.clone(), lowered.schema);
                self.docs.insert(name.clone(), doc);
                self.def_ranges.insert(name.clone(), here.range);
                Some(Lowered::of(Schema::Ref(name)))
            }
            DeclKind::Var { .. } | DeclKind::Function => {
                self.error(at, format!("`{type_name}` is a value, not a type"));
                None
            }
        }
    }

    /// A definition name for the named type `t`: its own name, numbered when
    /// another type (a generic's other instance) has it.
    fn name_for(&mut self, t: Ty<'db>, name: &str) -> String {
        let mut candidate = name.to_string();
        let mut n = 2;
        while self.taken.get(&candidate).is_some_and(|other| *other != t) {
            candidate = format!("{name}{n}");
            n += 1;
        }
        self.taken.insert(candidate.clone(), t);
        candidate
    }

    /// Where a declaration of the app's is, for a diagnostic to point at.
    fn decl_range(&self, module: TsModule<'db>, key: DeclKey) -> Option<SourceRange> {
        let ModuleOrigin::App(source) = module.origin(self.sdb()) else {
            return None;
        };
        let file_id = source.file_id(self.sdb());
        encore_tstypes::positions(self.sdb(), module)
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, r)| SourceRange::new(file_id, r.start, r.end))
    }

    /// The workspace's name for the file `range` is in.
    fn path_of(&self, range: SourceRange) -> String {
        files_by_id(self.db, self.ws)
            .get(&range.file_id)
            .map(|f| f.path(self.db).clone())
            .unwrap_or_default()
    }

    // ---- the SDK's types ----------------------------------------------

    /// What SDK type `t` is, if it is one.
    fn sdk(&self, t: Ty<'db>) -> Option<Sdk<'db>> {
        match self.kind(t) {
            TyKind::Unresolved { name, args, .. } => {
                if let Some(marker) = Marker::of_name(&name) {
                    return Some(Sdk::Marker(marker, args.first().copied()));
                }
                match &*name {
                    "Duration" => Some(Sdk::Duration),
                    "Secret" => Some(Sdk::Secret {
                        name: args.first().and_then(|a| self.string_literal(*a)),
                        optional: false,
                    }),
                    "OptionalSecret" => Some(Sdk::Secret {
                        name: args.first().and_then(|a| self.string_literal(*a)),
                        optional: true,
                    }),
                    _ => None,
                }
            }
            TyKind::Named { def, .. } => {
                // Told apart by the brand each declares: a type of the app's
                // that happens to share a name is the app's.
                let fields = match self.kind(self.concrete(t)) {
                    TyKind::Object(obj) => obj.fields,
                    _ => return None,
                };
                let field = |name: &str| fields.iter().find(|f| &*f.name == name);
                if let Some(marker) = Marker::of_name(def.name(self.sdb()))
                    && let Some(f) = field(marker.brand())
                {
                    let value = (marker != Marker::Int).then_some(f.typ);
                    return Some(Sdk::Marker(marker, value));
                }
                if field("~encore.duration").is_some() {
                    return Some(Sdk::Duration);
                }
                field("~encore.secret")?;
                let name = field("name").and_then(|f| self.string_literal(f.typ));
                let optional = field("~encore.optionalSecret").is_some();
                Some(Sdk::Secret { name, optional })
            }
            _ => None,
        }
    }

    fn string_literal(&self, t: Ty<'db>) -> Option<String> {
        match self.kind(t) {
            TyKind::Literal(Lit::Str(s)) => Some(s.to_string()),
            _ => None,
        }
    }

    fn lower_sdk(&mut self, sdk: Sdk<'db>, at: &At) -> Option<Lowered> {
        match sdk {
            Sdk::Marker(marker, _) => {
                let w = marker.written();
                self.error(
                    at,
                    format!("`{w}` is a constraint and must be combined with a type, e.g. `number & {w}<1>`"),
                );
                None
            }
            Sdk::Duration => Some(Lowered::of(Schema::String {
                min_len: None,
                max_len: None,
                pattern: None,
                format: Some(StringFormat::Duration),
            })),
            Sdk::Secret { .. } if self.context_field => {
                self.error(
                    at,
                    "a context field cannot read a secret: its value travels with the request, \
                     so a secret in it would be sent to every service the request reaches",
                );
                None
            }
            Sdk::Secret { name, optional } => {
                let Some(name) = name else {
                    self.error(
                        at,
                        "secret fields must specify a secret name, e.g. `Secret<\"StripeKey\">`",
                    );
                    return None;
                };
                if !crate::secrets::is_secret_name(&name) {
                    self.error(
                        at,
                        format!(
                            "invalid secret name '{name}': must be an identifier — a letter or \
                             underscore, then letters, digits and underscores"
                        ),
                    );
                    return None;
                }
                // The config's own scope: a service config reads the
                // service's secret, a shared or global one the app's.
                let scope = match self.config_scope {
                    ConfigScope::Service => SecretScope::Service,
                    ConfigScope::Shared => SecretScope::Shared,
                    ConfigScope::Global => SecretScope::Global,
                };
                self.sites.push(SecretSite {
                    name: name.clone(),
                    scope,
                    optional,
                    path: self.path_of(at.range),
                    range: at.range,
                });
                Some(Lowered::of(Schema::Secret { name, optional }))
            }
        }
    }
}

/// A literal type's JSON value: a whole number as an integer.
fn literal(lit: &Lit) -> Value {
    match lit {
        Lit::Str(s) => json!(s.as_ref()),
        Lit::Bool(b) => json!(b),
        Lit::Num(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => json!(*n as i64),
        Lit::Num(n) => json!(n),
    }
}
