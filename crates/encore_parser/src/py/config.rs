//! A Python config's schema, derived from the type it is declared with.
//!
//! `CHECKOUT = Config[Checkout]("checkout")` names `Checkout`; this resolves
//! it — through the module's own definitions, its imports and the app's
//! modules — and lowers it, and every type it holds, to an
//! [`encore_appconfig::schema::Document`].
//!
//! The SDK builds the value from JSON by the same type hints, so the schema
//! must say exactly what it accepts: a type is lowered only when Encore knows
//! how the SDK reads it — dataclasses, `TypedDict`s, `Enum`s, `Literal`s,
//! `Optional`, `list[...]`, `dict[str, ...]`, the scalars, `timedelta` — and
//! refused otherwise, with a diagnostic at the part of the type that is the
//! problem (`ENC0040`).
//!
//! Python has no type layer here: the module's statements (which the parse
//! keeps) are read directly, and names are resolved as Python would bind
//! them at module scope.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use encore_appconfig::schema::{Document, Property, Schema, StringFormat};
use encore_lib::schemapb;
use ruff_python_ast::{Expr, Number, Operator, Stmt, StmtAnnAssign, StmtClassDef, UnaryOp};
use ruff_text_size::{Ranged, TextRange};
use salsa::Accumulator;
use serde_json::Value;

use crate::config::{ConfigLowering, SecretSite};
use crate::db::Db;
use crate::ir::{ConfigScope, Diagnostic, ErrorCode, Resource, SecretScope, SourceRange};
use crate::queries::{
    Diag, Item, ParsedModule, SourceFile, StructuralModule, Workspace, parse, structure,
};

use super::ParsedPyModule;
use super::deps::resolve_import;

mod pubsub;

/// Why a context field's type can't hold a secret.
const SECRET_IN_CONTEXT_FIELD: &str = "a context field cannot read a secret: its value travels \
    with the request, so a secret in it would be sent to every service the request reaches";

/// Why a config's secret field's default takes no `scope`.
const SECRET_FIELD_SCOPE: &str = "a config's secret field cannot specify `scope`: it inherits the config's scope \
     (service, shared, or global)";

/// Lowers the type of the config `item`, declared in `file`. Reports what it
/// cannot describe. Reads modules through `parse`, so it re-runs on any edit
/// to a module whose types it read; [`crate::config::config_schema`] is the
/// backdating view.
#[salsa::tracked(returns(ref))]
pub fn py_config_lowering<'db>(
    db: &'db dyn Db,
    ws: Workspace,
    file: SourceFile,
    item: Item<'db>,
) -> ConfigLowering {
    let Resource::Config(config) = item.data(db) else {
        return ConfigLowering::default();
    };
    let Some(module) = module(db, file) else {
        return ConfigLowering::default();
    };
    let context = item.context_range(db);
    // A declaration without a type argument is reported by the walk.
    let Some(type_arg) = declared_type(module.body(), context.lo, context.hi) else {
        return ConfigLowering::default();
    };
    let mut l = Lowerer {
        resolver: Resolver {
            db,
            ws,
            strict: false,
        },
        config_scope: config.scope,
        context_field: false,
        defs: BTreeMap::new(),
        keys: HashMap::new(),
        names: HashMap::new(),
        docs: HashMap::new(),
        def_ranges: HashMap::new(),
        sites: Vec::new(),
        diagnostics: Vec::new(),
        anchor: None,
        depth: 0,
    };
    let root = l.lower(file, &type_arg, &Env::default());
    for d in &l.diagnostics {
        Diag(d.clone()).accumulate(db);
    }
    let Some(root) = root else {
        return ConfigLowering::default();
    };
    if !l.diagnostics.is_empty() {
        return ConfigLowering::default();
    }
    let refuse = |message: &str| {
        Diag(Diagnostic::error(
            ErrorCode::UnsupportedConfigType,
            message.to_string(),
            Some(context),
        ))
        .accumulate(db);
        ConfigLowering::default()
    };
    if root.nullable {
        return refuse(
            "a config value cannot be `Optional`: declare it with the inner type directly",
        );
    }
    if root.secret || root.none {
        return refuse(
            "a config cannot be a bare secret or `None`: declare a dataclass or `TypedDict` with fields",
        );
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
    if crate::config::refuse_secrets_in_collections(db, &doc, context) {
        return ConfigLowering::default();
    }
    if crate::config::refuse_recursive_secrets(
        db,
        &doc,
        |name| l.def_ranges.get(name).copied(),
        context,
    ) {
        return ConfigLowering::default();
    }
    ConfigLowering {
        schema: crate::config::lowered(&doc),
        secret_sites: l.sites,
    }
}

/// The JSON Schema of the type the Request Context field Bind `bind`, in
/// `file`, is declared with: `User` in `user = Field[User]("user")` or in
/// `user = Field[User].named("user")`. `None` when it cannot be described,
/// which is reported, or there is no such Bind.
///
/// A field's value is JSON, read and written by the type hints as a config's
/// is, so its schema is derived by the same rules, but for its root, which
/// may be any of the types, and secrets, which a field cannot hold.
#[salsa::tracked(returns(ref))]
pub fn py_context_field_schema(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: String,
) -> Option<String> {
    let module = module(db, file)?;
    // A declaration without a type argument is reported by the walk.
    let type_arg = bound_field_type(module.body(), &bind)?;
    let mut l = Lowerer {
        resolver: Resolver {
            db,
            ws,
            strict: false,
        },
        config_scope: ConfigScope::Global,
        context_field: true,
        defs: BTreeMap::new(),
        keys: HashMap::new(),
        names: HashMap::new(),
        docs: HashMap::new(),
        def_ranges: HashMap::new(),
        sites: Vec::new(),
        diagnostics: Vec::new(),
        anchor: None,
        depth: 0,
    };
    let root = l.lower(file, &type_arg, &Env::default());
    for d in &l.diagnostics {
        Diag(d.clone()).accumulate(db);
    }
    let root = root?;
    if !l.diagnostics.is_empty() {
        return None;
    }
    let mut doc = Document {
        root: root.schema,
        defs: l.defs,
        description: None,
    };
    inline_root(&mut doc);
    crate::config::lowered(&doc).json_schema
}

/// The topic's JSON wire schema, with sensitive values marked. Unknown shapes
/// withhold the payload.
pub(crate) fn pubsub_schema(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: &str,
) -> Option<schemapb::Schema> {
    cached_pubsub_schema(db, ws, file, bind.to_owned()).clone()
}

// Backdate unchanged schemas before invalidation reaches app metadata.
#[salsa::tracked(returns(ref))]
fn cached_pubsub_schema(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: String,
) -> Option<schemapb::Schema> {
    pubsub::schema(
        Resolver {
            db,
            ws,
            strict: true,
        },
        file,
        &bind,
    )
}

/// The subscript of the module-level `Field[T](…)` or `Field[T].named(…)`
/// assigned to `bind`.
fn bound_field_type(body: &[Stmt], bind: &str) -> Option<Expr> {
    body.iter().find_map(|stmt| {
        let (targets, value): (Vec<&Expr>, &Expr) = match stmt {
            Stmt::Assign(a) => (a.targets.iter().collect(), a.value.as_ref()),
            Stmt::AnnAssign(a) => (vec![a.target.as_ref()], a.value.as_deref()?),
            _ => return None,
        };
        if !targets
            .iter()
            .any(|t| matches!(t, Expr::Name(n) if n.id.as_str() == bind))
        {
            return None;
        }
        let Expr::Call(call) = value else {
            return None;
        };
        let callee = match call.func.as_ref() {
            Expr::Attribute(a) if a.attr.as_str() == "named" => a.value.as_ref(),
            other => other,
        };
        match callee {
            Expr::Subscript(s) => Some((*s.slice).clone()),
            _ => None,
        }
    })
}

fn module(db: &dyn Db, file: SourceFile) -> Option<Arc<ParsedPyModule>> {
    match parse(db, file) {
        Some(ParsedModule::Py(m)) => Some(m),
        _ => None,
    }
}

/// The type argument of the module-level declaration whose constructor call
/// spans `lo..hi`: `Checkout` in `Config[Checkout]("checkout")`.
fn declared_type(body: &[Stmt], lo: u32, hi: u32) -> Option<Expr> {
    body.iter().find_map(|stmt| {
        let value = match stmt {
            Stmt::Assign(a) => a.value.as_ref(),
            Stmt::AnnAssign(a) => a.value.as_deref()?,
            _ => return None,
        };
        let Expr::Call(call) = value else {
            return None;
        };
        if call.range.start().to_u32() != lo || call.range.end().to_u32() != hi {
            return None;
        }
        match call.func.as_ref() {
            Expr::Subscript(s) => Some((*s.slice).clone()),
            _ => None,
        }
    })
}

/// The root definition, written at the root when nothing else refers to it,
/// so the schema reads as the type rather than as a reference to it.
fn inline_root(doc: &mut Document) {
    let Schema::Ref(name) = &doc.root else {
        return;
    };
    let name = name.clone();
    let reference = Value::String(format!("#/$defs/{name}")).to_string();
    let referred = doc
        .defs
        .iter()
        .any(|(_, s)| s.to_json().to_string().contains(&reference));
    if !referred && let Some(schema) = doc.defs.remove(&name) {
        doc.root = schema;
    }
}

/// What a name means where it is written.
#[derive(Clone)]
enum Target {
    /// A class definition: the module, and its statement's index.
    Class(SourceFile, usize),
    /// A type alias, read where it is defined.
    Alias(SourceFile, Expr),
    /// A type variable: `T = TypeVar("T")`, or a class's type parameter.
    TypeVar(String),
    /// A module of the app.
    Module(SourceFile),
    /// A module of the app that `import a.b` reaches from `a`, having used
    /// this many segments of the attribute chain after `a`.
    ModuleChain(SourceFile, usize),
    /// Something outside the app, by its canonical dotted path:
    /// `typing.Optional`, `datetime.timedelta`, `builtins.int`.
    External(String),
    NotFound,
}

/// What Encore knows without a definition: the builtins, `typing`, and the
/// SDK's own types.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Known {
    Int,
    Float,
    Str,
    Bytes,
    Bool,
    Any,
    List,
    Dict,
    Optional,
    Union,
    Literal,
    Annotated,
    NotRequired,
    Required,
    ClassVar,
    InitVar,
    KwOnly,
    TypedDict,
    Generic,
    TypeAlias,
    TypeVar,
    Dataclass,
    Field,
    Enum,
    Flag,
    Duration,
    Constraint(Constraint),
    Secret,
    OptionalSecret,
    Pydantic,
    /// A type that exists but a config can't hold, with why.
    Refused(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Constraint {
    Min,
    Max,
    MinLen,
    MaxLen,
    Pattern,
    MinItems,
    MaxItems,
}

impl Constraint {
    fn name(self) -> &'static str {
        match self {
            Constraint::Min => "Min",
            Constraint::Max => "Max",
            Constraint::MinLen => "MinLen",
            Constraint::MaxLen => "MaxLen",
            Constraint::Pattern => "Pattern",
            Constraint::MinItems => "MinItems",
            Constraint::MaxItems => "MaxItems",
        }
    }
}

/// What the canonical path `path` is, if Encore knows it.
fn known(path: &str) -> Option<Known> {
    let normalized;
    let path = match path.strip_prefix("typing_extensions.") {
        Some(rest) => {
            normalized = format!("typing.{rest}");
            normalized.as_str()
        }
        None => path,
    };
    Some(match path {
        "builtins.int" => Known::Int,
        "builtins.float" => Known::Float,
        "builtins.str" => Known::Str,
        "builtins.bytes" => Known::Bytes,
        "builtins.bool" => Known::Bool,
        "builtins.list" | "typing.List" => Known::List,
        "builtins.dict" | "typing.Dict" => Known::Dict,
        "typing.Any" => Known::Any,
        "typing.Optional" => Known::Optional,
        "typing.Union" => Known::Union,
        "typing.Literal" => Known::Literal,
        "typing.Annotated" => Known::Annotated,
        "typing.NotRequired" => Known::NotRequired,
        "typing.Required" => Known::Required,
        "typing.ClassVar" => Known::ClassVar,
        "typing.TypedDict" => Known::TypedDict,
        "typing.Generic" => Known::Generic,
        "typing.TypeAlias" => Known::TypeAlias,
        "typing.TypeVar" => Known::TypeVar,
        "dataclasses.dataclass" => Known::Dataclass,
        "dataclasses.field" => Known::Field,
        "dataclasses.InitVar" => Known::InitVar,
        "dataclasses.KW_ONLY" => Known::KwOnly,
        "enum.Enum" | "enum.StrEnum" | "enum.IntEnum" => Known::Enum,
        "enum.Flag" | "enum.IntFlag" => Known::Flag,
        "datetime.timedelta" => Known::Duration,
        "encore.config.Min" => Known::Constraint(Constraint::Min),
        "encore.config.Max" => Known::Constraint(Constraint::Max),
        "encore.config.MinLen" => Known::Constraint(Constraint::MinLen),
        "encore.config.MaxLen" => Known::Constraint(Constraint::MaxLen),
        "encore.config.Pattern" => Known::Constraint(Constraint::Pattern),
        "encore.config.MinItems" => Known::Constraint(Constraint::MinItems),
        "encore.config.MaxItems" => Known::Constraint(Constraint::MaxItems),
        "encore.secrets.Secret" => Known::Secret,
        "encore.secrets.OptionalSecret" => Known::OptionalSecret,
        "pydantic.BaseModel" | "pydantic.main.BaseModel" | "pydantic.dataclasses.dataclass" => {
            Known::Pydantic
        }
        "builtins.tuple" | "typing.Tuple" | "typing.NamedTuple" => {
            Known::Refused("a tuple is not supported in a config's type; use a dataclass")
        }
        "builtins.set" | "builtins.frozenset" | "typing.Set" | "typing.FrozenSet" => {
            Known::Refused("a set is not supported in a config's type; use a `list`")
        }
        "builtins.object" => {
            Known::Refused("`object` does not describe the value's shape; use `typing.Any` instead")
        }
        "typing.Sequence"
        | "collections.abc.Sequence"
        | "typing.Iterable"
        | "collections.abc.Iterable" => {
            Known::Refused("the value is built as a `list`, so declare it as one: `list[...]`")
        }
        "typing.Mapping" | "collections.abc.Mapping" => {
            Known::Refused("the value is built as a `dict`, so declare it as one: `dict[str, ...]`")
        }
        "datetime.datetime" | "datetime.date" | "datetime.time" => {
            Known::Refused("dates and times are not supported in a config's type yet; use `str`")
        }
        _ => return None,
    })
}

/// The modules whose names Encore knows by their canonical path rather than
/// by reading them: a name imported from one is [`Target::External`].
fn external_module(module: &str) -> bool {
    let top = module.split('.').next().unwrap_or(module);
    matches!(
        top,
        "typing"
            | "typing_extensions"
            | "datetime"
            | "dataclasses"
            | "enum"
            | "encore"
            | "pydantic"
            | "collections"
            | "builtins"
    )
}

const BUILTINS: &[&str] = &[
    "int",
    "float",
    "str",
    "bool",
    "list",
    "dict",
    "tuple",
    "set",
    "frozenset",
    "bytes",
    "object",
];

/// The type variables in scope, already lowered.
#[derive(Clone, Default)]
struct Env {
    vars: Arc<HashMap<String, Lowered>>,
}

/// A lowered type.
#[derive(Debug, Clone)]
struct Lowered {
    schema: Schema,
    /// Whether it may be `None`: a field of it may be left out.
    nullable: bool,
    /// Whether it is the secret type, `Secret[str]`.
    secret: bool,
    /// The values it is, if it is a `Literal`.
    literal: Option<Vec<Value>>,
    /// Whether it is `None` itself (only within a union).
    none: bool,
}

impl Lowered {
    fn plain(schema: Schema) -> Self {
        Lowered {
            schema,
            nullable: false,
            secret: false,
            literal: None,
            none: false,
        }
    }
}

/// A definition's identity: its module, statement, and the arguments it is
/// instantiated with.
type DefKey = (u32, usize, String);

/// How deep definitions and aliases may nest before the lowering gives up.
const MAX_DEPTH: u32 = 64;

#[derive(Debug, Clone, Copy, PartialEq)]
enum ClassKind {
    Dataclass,
    TypedDict,
    Enum,
}

struct Resolver<'db> {
    db: &'db dyn Db,
    ws: Workspace,
    /// Trace capture requires unambiguous bindings.
    strict: bool,
}

impl Resolver<'_> {
    fn body(&self, file: SourceFile) -> Option<Arc<ParsedPyModule>> {
        if !self.strict {
            return module(self.db, file);
        }
        // Redaction carries no source positions into app metadata.
        match structure(self.db, file)? {
            StructuralModule::Py(m) => Some(m),
            _ => None,
        }
    }

    // ---- names ----------------------------------------------------------

    /// What `segments` (a name, or a dotted attribute chain) means in `file`.
    fn resolve(&self, file: SourceFile, segments: &[String], depth: u32) -> Target {
        let Some((first, rest)) = segments.split_first() else {
            return Target::NotFound;
        };
        if depth > 16 {
            return Target::NotFound;
        }
        match self.resolve_name(file, first, rest, depth) {
            Some(Target::ModuleChain(f, used)) => {
                return self.follow(Target::Module(f), &rest[used..], depth);
            }
            Some(target) => return self.follow(target, rest, depth),
            None => {}
        }
        if BUILTINS.contains(&first.as_str()) && rest.is_empty() {
            return Target::External(format!("builtins.{first}"));
        }
        Target::NotFound
    }

    /// The rest of an attribute chain, from what its first part means.
    fn follow(&self, target: Target, rest: &[String], depth: u32) -> Target {
        if rest.is_empty() {
            return target;
        }
        match target {
            Target::Module(f) => self.resolve(f, rest, depth + 1),
            Target::External(path) => Target::External(format!("{path}.{}", rest.join("."))),
            _ => Target::NotFound,
        }
    }

    /// What the name `name` is bound to at module scope in `file`, if
    /// anything is: the last binding wins, as it does when Python runs the
    /// module. `rest` is the attribute chain after it, which `import a.b`
    /// needs to find `a/b.py`.
    fn resolve_name(
        &self,
        file: SourceFile,
        name: &str,
        rest: &[String],
        depth: u32,
    ) -> Option<Target> {
        let module = self.body(file)?;
        if self.strict && !pubsub::unambiguous(module.body(), name) {
            return Some(Target::NotFound);
        }
        let mut found = None;
        for (index, stmt) in module.body().iter().enumerate() {
            match stmt {
                Stmt::ClassDef(c) if c.name.as_str() == name => {
                    found = Some(Target::Class(file, index));
                }
                Stmt::TypeAlias(a) => {
                    if let Expr::Name(n) = a.name.as_ref()
                        && n.id.as_str() == name
                    {
                        found = Some(if self.strict && a.type_params.is_some() {
                            Target::NotFound
                        } else {
                            Target::Alias(file, (*a.value).clone())
                        });
                    }
                }
                Stmt::AnnAssign(a) => {
                    let (Expr::Name(n), Some(value)) = (a.target.as_ref(), &a.value) else {
                        continue;
                    };
                    if n.id.as_str() != name {
                        continue;
                    }
                    let alias =
                        self.known_of(file, &a.annotation, depth + 1) == Some(Known::TypeAlias);
                    found = Some(if alias {
                        Target::Alias(file, (**value).clone())
                    } else {
                        Target::NotFound
                    });
                }
                Stmt::Assign(a) => {
                    let [Expr::Name(n)] = a.targets.as_slice() else {
                        continue;
                    };
                    if n.id.as_str() != name {
                        continue;
                    }
                    found = Some(match a.value.as_ref() {
                        Expr::Call(call)
                            if self.known_of(file, &call.func, depth + 1)
                                == Some(Known::TypeVar) =>
                        {
                            Target::TypeVar(name.to_string())
                        }
                        v @ (Expr::Name(_)
                        | Expr::Attribute(_)
                        | Expr::Subscript(_)
                        | Expr::BinOp(_)) => Target::Alias(file, v.clone()),
                        _ => Target::NotFound,
                    });
                }
                Stmt::Import(imp) => {
                    for alias in &imp.names {
                        let module_name = alias.name.as_str();
                        match &alias.asname {
                            Some(asname) if asname.as_str() == name => {
                                found = Some(self.module_target(file, 0, module_name));
                            }
                            None if module_name.split('.').next() == Some(name) => {
                                found = Some(self.dotted_import(file, name, rest));
                            }
                            _ => {}
                        }
                    }
                }
                Stmt::ImportFrom(imp) => {
                    let from = imp.module.as_ref().map(|m| m.as_str()).unwrap_or_default();
                    for alias in &imp.names {
                        let local = alias.asname.as_ref().unwrap_or(&alias.name);
                        if local.as_str() == name {
                            found = Some(self.imported(
                                file,
                                imp.level,
                                from,
                                alias.name.as_str(),
                                depth,
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
        found
    }

    /// What `import <module>` (with `level` leading dots) binds.
    fn module_target(&self, file: SourceFile, level: u32, module: &str) -> Target {
        if level == 0 && external_module(module) {
            return Target::External(module.to_string());
        }
        match resolve_import(self.db, self.ws, file, level, module) {
            Some(resolved) => Target::Module(resolved.module),
            None => Target::External(module.to_string()),
        }
    }

    /// What `import a.b` makes of `a`, when `a.<rest>` is written: the module
    /// of the app the longest prefix of the chain names.
    fn dotted_import(&self, file: SourceFile, first: &str, rest: &[String]) -> Target {
        if external_module(first) {
            return Target::External(first.to_string());
        }
        for used in (0..=rest.len()).rev() {
            let module = std::iter::once(first)
                .chain(rest[..used].iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(".");
            if let Some(resolved) = resolve_import(self.db, self.ws, file, 0, &module) {
                return Target::ModuleChain(resolved.module, used);
            }
        }
        Target::External(first.to_string())
    }

    /// What `from <from> import <name>` binds.
    fn imported(&self, file: SourceFile, level: u32, from: &str, name: &str, depth: u32) -> Target {
        if level == 0 && external_module(from) {
            return Target::External(format!("{from}.{name}"));
        }
        let Some(resolved) = resolve_import(self.db, self.ws, file, level, from) else {
            return if !self.strict || level == 0 {
                Target::External(format!("{from}.{name}"))
            } else {
                Target::NotFound
            };
        };
        if self.strict
            && !self
                .body(resolved.module)
                .is_some_and(|m| pubsub::unambiguous(m.body(), name))
        {
            return Target::NotFound;
        }
        match self.resolve(resolved.module, &[name.to_string()], depth + 1) {
            Target::NotFound => {
                let submodule = if from.is_empty() {
                    name.to_string()
                } else {
                    format!("{from}.{name}")
                };
                match resolve_import(self.db, self.ws, file, level, &submodule) {
                    Some(sub) => Target::Module(sub.module),
                    None => Target::NotFound,
                }
            }
            target => target,
        }
    }

    /// The dotted segments of a name or attribute chain.
    fn segments(expr: &Expr) -> Option<Vec<String>> {
        match expr {
            Expr::Name(n) => Some(vec![n.id.to_string()]),
            Expr::Attribute(a) => {
                let mut segs = Self::segments(&a.value)?;
                segs.push(a.attr.to_string());
                Some(segs)
            }
            _ => None,
        }
    }

    /// The known thing `expr` names in `file`, if it names one. A subscript
    /// names what is subscripted; a call, what is called.
    fn known_of(&self, file: SourceFile, expr: &Expr, depth: u32) -> Option<Known> {
        let expr = match expr {
            Expr::Subscript(s) => s.value.as_ref(),
            Expr::Call(c) => match c.func.as_ref() {
                Expr::Subscript(s) => s.value.as_ref(),
                other => other,
            },
            other => other,
        };
        match self.resolve(file, &Self::segments(expr)?, depth) {
            Target::External(path) => known(&path),
            _ => None,
        }
    }

    fn class(&self, file: SourceFile, index: usize) -> Option<StmtClassDef> {
        match self.body(file)?.body().get(index)? {
            Stmt::ClassDef(c) => Some(c.clone()),
            _ => None,
        }
    }
}

struct Lowerer<'db> {
    resolver: Resolver<'db>,
    config_scope: ConfigScope,
    /// Lowering a Request Context field's type, which holds no secret.
    context_field: bool,
    defs: BTreeMap<String, Schema>,
    keys: HashMap<DefKey, String>,
    names: HashMap<String, DefKey>,
    docs: HashMap<String, Option<String>>,
    /// Where each definition (its class's name) is declared.
    def_ranges: HashMap<String, SourceRange>,
    sites: Vec<SecretSite>,
    diagnostics: Vec<Diagnostic>,
    /// Where diagnostics point instead of where they are, while lowering a
    /// string annotation or an alias (whose own positions are elsewhere).
    anchor: Option<(SourceFile, TextRange)>,
    depth: u32,
}

impl<'db> Lowerer<'db> {
    fn range(&self, file: SourceFile, range: TextRange) -> SourceRange {
        let (file, range) = self.anchor.unwrap_or((file, range));
        SourceRange::new(
            file.file_id(self.resolver.db),
            range.start().to_u32(),
            range.end().to_u32(),
        )
    }

    fn error(&mut self, file: SourceFile, range: TextRange, message: impl Into<String>) {
        let at = self.range(file, range);
        self.diagnostics.push(Diagnostic::error(
            ErrorCode::UnsupportedConfigType,
            message.into(),
            Some(at),
        ));
    }

    /// Whether `arg`, a secret's type argument, is `str`, which is all a
    /// secret holds; reports it otherwise.
    fn holds_str(&mut self, file: SourceFile, arg: &Expr) -> bool {
        if matches!(self.resolver.known_of(file, arg, 0), Some(Known::Str)) {
            return true;
        }
        self.error(
            file,
            arg.range(),
            "a secret holds a `str`: declare it as `Secret[str]`",
        );
        false
    }

    // ---- types ----------------------------------------------------------

    fn lower(&mut self, file: SourceFile, expr: &Expr, env: &Env) -> Option<Lowered> {
        self.depth += 1;
        let out = if self.depth > MAX_DEPTH {
            self.error(file, expr.range(), "the type nests too deeply");
            None
        } else {
            self.lower_inner(file, expr, env)
        };
        self.depth -= 1;
        out
    }

    /// Lowers `expr`, read in `file`, with diagnostics pointing at `at` in
    /// `anchor_file` unless something already anchors them.
    fn lower_anchored(
        &mut self,
        file: SourceFile,
        expr: &Expr,
        env: &Env,
        anchor: (SourceFile, TextRange),
    ) -> Option<Lowered> {
        let outer = self.anchor;
        if outer.is_none() {
            self.anchor = Some(anchor);
        }
        let lowered = self.lower(file, expr, env);
        self.anchor = outer;
        lowered
    }

    fn lower_inner(&mut self, file: SourceFile, expr: &Expr, env: &Env) -> Option<Lowered> {
        match expr {
            // A forward reference: `"Node"`.
            Expr::StringLiteral(s) => {
                let text = s.value.to_str().to_string();
                let Ok(parsed) = ruff_python_parser::parse_expression(&text) else {
                    self.error(file, s.range, format!("`{text}` is not a type"));
                    return None;
                };
                let inner = parsed.into_syntax().body;
                self.lower_anchored(file, &inner, env, (file, s.range))
            }
            Expr::NoneLiteral(_) => Some(Lowered {
                none: true,
                ..Lowered::plain(Schema::Any)
            }),
            Expr::BinOp(b) if matches!(b.op, Operator::BitOr) => {
                let mut members = Vec::new();
                flatten_union(expr, &mut members);
                self.lower_union(file, expr.range(), &members, env)
            }
            // A type parameter of the class being lowered.
            Expr::Name(n) if env.vars.contains_key(n.id.as_str()) => {
                Some(env.vars[n.id.as_str()].clone())
            }
            Expr::Name(_) | Expr::Attribute(_) => {
                let segs = Resolver::segments(expr)?;
                let target = self.resolver.resolve(file, &segs, 0);
                self.lower_target(file, expr.range(), &segs.join("."), target, None, env)
            }
            Expr::Subscript(s) => {
                let Some(segs) = Resolver::segments(&s.value) else {
                    self.error(file, s.range, "unsupported config type expression");
                    return None;
                };
                let target = self.resolver.resolve(file, &segs, 0);
                self.lower_target(file, s.range, &segs.join("."), target, Some(&s.slice), env)
            }
            _ => {
                self.error(file, expr.range(), "unsupported config type expression");
                None
            }
        }
    }

    fn lower_target(
        &mut self,
        file: SourceFile,
        at: TextRange,
        written: &str,
        target: Target,
        args: Option<&Expr>,
        env: &Env,
    ) -> Option<Lowered> {
        match target {
            Target::TypeVar(name) => match env.vars.get(&name) {
                Some(l) if args.is_none() => Some(l.clone()),
                _ => {
                    self.error(
                        file,
                        at,
                        format!(
                            "type variable `{name}` is unbound: pass a concrete type argument to the \
                     generic class"
                        ),
                    );
                    None
                }
            },
            Target::Alias(alias_file, expr) => {
                if args.is_some() {
                    self.error(
                        file,
                        at,
                        format!("`{written}` is an alias, not a generic class"),
                    );
                    return None;
                }
                // An alias is read where it is defined.
                self.lower_anchored(alias_file, &expr, &Env::default(), (file, at))
            }
            Target::Class(class_file, index) => {
                self.lower_class(file, at, class_file, index, args, env)
            }
            Target::Module(_) | Target::ModuleChain(..) => {
                self.error(file, at, format!("`{written}` is a module, not a type"));
                None
            }
            Target::NotFound => {
                self.error(file, at, format!("`{written}` is not defined here"));
                None
            }
            Target::External(path) => match known(&path) {
                Some(k) => self.lower_known(file, at, written, k, args, env),
                None => {
                    self.error(
                        file,
                        at,
                        format!("`{written}` is not a type Encore can describe in a config"),
                    );
                    None
                }
            },
        }
    }

    fn lower_known(
        &mut self,
        file: SourceFile,
        at: TextRange,
        written: &str,
        k: Known,
        args: Option<&Expr>,
        env: &Env,
    ) -> Option<Lowered> {
        let no_args = |l: &mut Self, schema: Schema| -> Option<Lowered> {
            if args.is_some() {
                l.error(file, at, format!("`{written}` takes no type arguments"));
                return None;
            }
            Some(Lowered::plain(schema))
        };
        match k {
            Known::Int => no_args(self, Schema::integer()),
            Known::Float => no_args(self, Schema::number()),
            Known::Str => no_args(self, Schema::string()),
            Known::Bool => no_args(self, Schema::Bool),
            Known::Any => no_args(self, Schema::Any),
            Known::Bytes => {
                self.error(
                    file,
                    at,
                    "bytes are not supported in a config's type: config files hold text; use `str`",
                );
                None
            }
            Known::Duration => no_args(
                self,
                Schema::String {
                    min_len: None,
                    max_len: None,
                    pattern: None,
                    format: Some(StringFormat::Duration),
                },
            ),
            Known::List => {
                let Some(arg) = args else {
                    self.error(
                        file,
                        at,
                        format!("`{written}` must specify its element type, e.g. `list[str]`"),
                    );
                    return None;
                };
                let items = self.lower(file, arg, env)?;
                if !self.plain_member(file, arg.range(), &items, "a list") {
                    return None;
                }
                Some(Lowered::plain(Schema::array(member_schema(items))))
            }
            Known::Dict => {
                let pair = args.and_then(|a| match a {
                    Expr::Tuple(t) if t.elts.len() == 2 => Some((&t.elts[0], &t.elts[1])),
                    _ => None,
                });
                let Some((key, value)) = pair else {
                    self.error(
                        file,
                        at,
                        format!("`{written}` must specify its key and value types, e.g. `dict[str, int]`"),
                    );
                    return None;
                };
                let key_l = self.lower(file, key, env)?;
                let string_key = matches!(key_l.schema, Schema::String { format: None, .. });
                if !string_key || key_l.nullable {
                    self.error(file, key.range(), "config dict keys must be `str`");
                    return None;
                }
                let values = self.lower(file, value, env)?;
                if !self.plain_member(file, value.range(), &values, "a dict") {
                    return None;
                }
                Some(Lowered::plain(Schema::Map {
                    values: Box::new(member_schema(values)),
                }))
            }
            Known::Optional => {
                let Some(arg) = args else {
                    self.error(
                        file,
                        at,
                        "`Optional` must specify its inner type, e.g. `Optional[str]`",
                    );
                    return None;
                };
                let mut inner = self.lower(file, arg, env)?;
                if inner.none {
                    self.error(file, arg.range(), "`None` alone is not a valid config type");
                    return None;
                }
                inner.nullable = true;
                Some(inner)
            }
            Known::Union => {
                let members: Vec<&Expr> = match args {
                    Some(Expr::Tuple(t)) => t.elts.iter().collect(),
                    Some(one) => vec![one],
                    None => {
                        self.error(file, at, "`Union` must specify its member types");
                        return None;
                    }
                };
                self.lower_union(file, at, &members, env)
            }
            Known::Literal => {
                let values: Vec<&Expr> = match args {
                    Some(Expr::Tuple(t)) => t.elts.iter().collect(),
                    Some(one) => vec![one],
                    None => {
                        self.error(
                            file,
                            at,
                            "`Literal` must specify its values, e.g. `Literal[\"a\", \"b\"]`",
                        );
                        return None;
                    }
                };
                let mut out = Vec::new();
                let mut nullable = false;
                for v in values {
                    match literal(v) {
                        Some(Value::Null) => nullable = true,
                        Some(value @ (Value::String(_) | Value::Bool(_))) => out.push(value),
                        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => {
                            out.push(Value::Number(n))
                        }
                        _ => {
                            self.error(
                                file,
                                v.range(),
                                "`Literal` values must be strings, integers, or booleans",
                            );
                            return None;
                        }
                    }
                }
                if out.is_empty() {
                    self.error(file, at, "`None` alone is not a valid config type");
                    return None;
                }
                let schema = match out.as_slice() {
                    [one] => Schema::Const(one.clone()),
                    _ => Schema::Enum(out.clone()),
                };
                Some(Lowered {
                    nullable,
                    literal: Some(out),
                    ..Lowered::plain(schema)
                })
            }
            Known::Annotated => {
                let Some(Expr::Tuple(t)) = args else {
                    self.error(file, at, "`Annotated` takes a type and its constraints");
                    return None;
                };
                let (ty, markers) = t.elts.split_first()?;
                let lowered = self.lower(file, ty, env)?;
                self.constrain(file, lowered, markers)
            }
            Known::Secret | Known::OptionalSecret => {
                if self.context_field {
                    self.error(file, at, SECRET_IN_CONTEXT_FIELD);
                    return None;
                }
                if let Some(arg) = args
                    && !self.holds_str(file, arg)
                {
                    return None;
                }
                Some(Lowered {
                    secret: true,
                    ..Lowered::plain(Schema::Any)
                })
            }
            Known::NotRequired | Known::Required => {
                self.error(
                    file,
                    at,
                    format!("`{written}` can only be used on a `TypedDict` key"),
                );
                None
            }
            Known::ClassVar | Known::InitVar | Known::KwOnly => {
                self.error(
                    file,
                    at,
                    format!("`{written}` belongs on a dataclass field"),
                );
                None
            }
            Known::Pydantic => {
                self.error(
                    file,
                    at,
                    "pydantic models are not supported in a config's type yet; use a dataclass",
                );
                None
            }
            Known::Flag => {
                self.error(
                    file,
                    at,
                    "a flag enum is not supported in a config's type; use a `list` of an `Enum`",
                );
                None
            }
            Known::Refused(why) => {
                self.error(file, at, format!("`{written}`: {why}"));
                None
            }
            Known::TypedDict
            | Known::Generic
            | Known::TypeAlias
            | Known::TypeVar
            | Known::Dataclass
            | Known::Field
            | Known::Enum
            | Known::Constraint(_) => {
                self.error(
                    file,
                    at,
                    format!("`{written}` is not supported in config types"),
                );
                None
            }
        }
    }

    /// Checks that a list's or dict's member is a plain value: neither a
    /// secret, nor a class holding a secret field (one secret for every
    /// element), nor `None` alone.
    fn plain_member(&mut self, file: SourceFile, at: TextRange, l: &Lowered, what: &str) -> bool {
        if l.secret || l.schema.holds_secret(&self.defs) {
            self.error(
                file,
                at,
                format!("a secret field can't be inside {what}: every element would read the same secret"),
            );
            return false;
        }
        if l.none {
            self.error(file, at, "`None` alone is not a valid config type");
            return false;
        }
        true
    }

    /// `A | B | None`, `Optional[A]`, `Union[A, B]`: one type that may be
    /// `None`, `Literal`s merged, or dataclasses told apart by a tag field.
    fn lower_union(
        &mut self,
        file: SourceFile,
        at: TextRange,
        members: &[&Expr],
        env: &Env,
    ) -> Option<Lowered> {
        let mut nullable = false;
        let mut lowered = Vec::new();
        // Each member's range, beside its lowering.
        let mut ranges = Vec::new();
        for m in members {
            let l = self.lower(file, m, env)?;
            if l.none {
                nullable = true;
                continue;
            }
            if l.secret {
                self.error(
                    file,
                    m.range(),
                    "a secret field must use `Secret[str]` directly, not a union",
                );
                return None;
            }
            nullable |= l.nullable;
            lowered.push(l);
            ranges.push(m.range());
        }
        match lowered.len() {
            0 => {
                self.error(file, at, "`None` alone is not a valid config type");
                None
            }
            1 => {
                let mut only = lowered.pop().expect("one");
                only.nullable = nullable;
                Some(only)
            }
            _ if lowered.iter().all(|l| l.literal.is_some()) => {
                let mut values = Vec::new();
                for l in &lowered {
                    for v in l.literal.as_ref().expect("checked") {
                        if !values.contains(v) {
                            values.push(v.clone());
                        }
                    }
                }
                Some(Lowered {
                    nullable,
                    literal: Some(values.clone()),
                    ..Lowered::plain(Schema::Enum(values))
                })
            }
            _ => {
                let refs: Vec<String> = lowered
                    .iter()
                    .filter_map(|l| match &l.schema {
                        Schema::Ref(name) => Some(name.clone()),
                        _ => None,
                    })
                    .collect();
                if refs.len() == lowered.len() && self.tag_of(&refs).is_some() {
                    // A secret field has one path in the value, where the
                    // runtime puts its placeholder; a member's fields are
                    // there only when a value picks it.
                    if let Some(m) = lowered
                        .iter()
                        .position(|l| l.schema.holds_secret(&self.defs))
                    {
                        self.error(
                            file,
                            ranges[m],
                            "a secret field cannot be inside a union because its presence depends on the \
                             active union member; move it to a field alongside the union",
                        );
                        return None;
                    }
                    return Some(Lowered {
                        nullable,
                        ..Lowered::plain(Schema::OneOf(refs.into_iter().map(Schema::Ref).collect()))
                    });
                }
                self.error(
                    file,
                    at,
                    "cannot distinguish the members of this union: only unions of `Literal` values \
             or dataclasses discriminated by a common `Literal` tag field (e.g. \
             `kind: Literal[\"card\"]`) are supported",
                );
                None
            }
        }
    }

    /// The field every one of the dataclasses `defs` has a distinct constant
    /// in, if there is one: what tells them apart.
    fn tag_of(&self, defs: &[String]) -> Option<String> {
        let props = |name: &String| match self.defs.get(name) {
            Some(Schema::Object(props)) => Some(props.clone()),
            _ => None,
        };
        let first = props(defs.first()?)?;
        'candidates: for p in &first {
            let Schema::Const(_) = p.schema else {
                continue;
            };
            let mut seen = Vec::new();
            for d in defs {
                let ps = props(d)?;
                let Some(Property {
                    schema: Schema::Const(v),
                    ..
                }) = ps.iter().find(|q| q.name == p.name)
                else {
                    continue 'candidates;
                };
                if seen.contains(v) {
                    continue 'candidates;
                }
                seen.push(v.clone());
            }
            return Some(p.name.clone());
        }
        None
    }

    /// Applies the `encore.config` markers of an `Annotated`.
    fn constrain(&mut self, file: SourceFile, mut l: Lowered, markers: &[Expr]) -> Option<Lowered> {
        for marker in markers {
            let kind = match self.resolver.known_of(file, marker, 0) {
                Some(Known::Constraint(c)) => c,
                // Other metadata is someone else's, and changes nothing here.
                _ => continue,
            };
            let Expr::Call(call) = marker else {
                self.error(
                    file,
                    marker.range(),
                    format!(
                        "`{}` requires a bound argument, e.g. `{}(1)`",
                        kind.name(),
                        kind.name()
                    ),
                );
                return None;
            };
            let [arg] = &call.arguments.args[..] else {
                self.error(
                    file,
                    marker.range(),
                    format!("`{}` takes one argument", kind.name()),
                );
                return None;
            };
            if l.secret {
                self.error(file, marker.range(), "a secret field takes no constraints");
                return None;
            }
            l.schema = self.apply(file, marker.range(), l.schema, kind, literal(arg))?;
        }
        Some(l)
    }

    fn apply(
        &mut self,
        file: SourceFile,
        at: TextRange,
        schema: Schema,
        kind: Constraint,
        value: Option<Value>,
    ) -> Option<Schema> {
        let count = |l: &mut Self, v: &Option<Value>| -> Option<u64> {
            match v.as_ref().and_then(Value::as_u64) {
                Some(n) => Some(n),
                None => {
                    l.error(
                        file,
                        at,
                        format!("`{}` takes a count: a whole number, 0 or more", kind.name()),
                    );
                    None
                }
            }
        };
        match (schema, kind) {
            (Schema::Nullable(inner), _) => Some(Schema::Nullable(Box::new(
                self.apply(file, at, *inner, kind, value)?,
            ))),
            (Schema::Integer { min, max }, Constraint::Min | Constraint::Max) => {
                let bound = value
                    .as_ref()
                    .and_then(|v| v.as_i64().map(i128::from).or(v.as_u64().map(i128::from)));
                let Some(n) = bound else {
                    self.error(
                        file,
                        at,
                        format!("`{}` on an `int` must be an integer", kind.name()),
                    );
                    return None;
                };
                let (min, max) = match kind {
                    Constraint::Min => (Some(n), max),
                    _ => (min, Some(n)),
                };
                if let (Some(lo), Some(hi)) = (min, max)
                    && lo > hi
                {
                    self.error(file, at, format!("`Min` ({lo}) is above `Max` ({hi})"));
                    return None;
                }
                Some(Schema::Integer { min, max })
            }
            (Schema::Number { min, max }, Constraint::Min | Constraint::Max) => {
                let Some(n) = value.as_ref().and_then(Value::as_f64) else {
                    self.error(
                        file,
                        at,
                        format!("`{}` on a `float` must be a number", kind.name()),
                    );
                    return None;
                };
                let (min, max) = match kind {
                    Constraint::Min => (Some(n), max),
                    _ => (min, Some(n)),
                };
                if let (Some(lo), Some(hi)) = (min, max)
                    && lo > hi
                {
                    self.error(file, at, format!("`Min` ({lo}) is above `Max` ({hi})"));
                    return None;
                }
                Some(Schema::Number { min, max })
            }
            (
                Schema::String {
                    min_len,
                    max_len,
                    pattern,
                    format: None,
                },
                Constraint::MinLen | Constraint::MaxLen | Constraint::Pattern,
            ) => {
                let (mut min_len, mut max_len, mut pattern) = (min_len, max_len, pattern);
                match kind {
                    Constraint::MinLen => min_len = Some(count(self, &value)?),
                    Constraint::MaxLen => max_len = Some(count(self, &value)?),
                    _ => {
                        let Some(Value::String(p)) = value else {
                            self.error(file, at, "`Pattern` requires a regex string");
                            return None;
                        };
                        if let Err(e) = regex::Regex::new(&p) {
                            self.error(file, at, format!("the pattern is not a valid regex: {e}"));
                            return None;
                        }
                        pattern = Some(p);
                    }
                }
                if let (Some(lo), Some(hi)) = (min_len, max_len)
                    && lo > hi
                {
                    self.error(
                        file,
                        at,
                        format!("`MinLen` ({lo}) is above `MaxLen` ({hi})"),
                    );
                    return None;
                }
                Some(Schema::String {
                    min_len,
                    max_len,
                    pattern,
                    format: None,
                })
            }
            (
                Schema::Array {
                    items,
                    min_items,
                    max_items,
                    unique,
                },
                Constraint::MinItems | Constraint::MaxItems,
            ) => {
                let n = count(self, &value)?;
                let (min_items, max_items) = match kind {
                    Constraint::MinItems => (Some(n), max_items),
                    _ => (min_items, Some(n)),
                };
                if let (Some(lo), Some(hi)) = (min_items, max_items)
                    && lo > hi
                {
                    self.error(
                        file,
                        at,
                        format!("`MinItems` ({lo}) is above `MaxItems` ({hi})"),
                    );
                    return None;
                }
                Some(Schema::Array {
                    items,
                    min_items,
                    max_items,
                    unique,
                })
            }
            (_, kind) => {
                let applies = match kind {
                    Constraint::Min | Constraint::Max => "an `int` or a `float`",
                    Constraint::MinLen | Constraint::MaxLen | Constraint::Pattern => "a `str`",
                    Constraint::MinItems | Constraint::MaxItems => "a `list`",
                };
                self.error(file, at, format!("`{}` applies to {applies}", kind.name()));
                None
            }
        }
    }

    // ---- classes --------------------------------------------------------

    /// Lowers a use of the class at `index` in `class_file`, with its type
    /// arguments `args` (read in `file` and `env`), to a reference to its
    /// definition.
    fn lower_class(
        &mut self,
        file: SourceFile,
        at: TextRange,
        class_file: SourceFile,
        index: usize,
        args: Option<&Expr>,
        env: &Env,
    ) -> Option<Lowered> {
        let class = self.resolver.class(class_file, index)?;
        let name = class.name.to_string();
        let params = self.type_params(class_file, &class);
        let arg_exprs: Vec<&Expr> = match args {
            None => Vec::new(),
            Some(Expr::Tuple(t)) => t.elts.iter().collect(),
            Some(one) => vec![one],
        };
        if arg_exprs.len() != params.len() {
            if params.is_empty() {
                self.error(
                    file,
                    at,
                    format!("`{name}` is not generic: it takes no type arguments"),
                );
            } else {
                self.error(
                    file,
                    at,
                    format!(
                        "`{name}` takes {} type argument(s): {}",
                        params.len(),
                        params.join(", ")
                    ),
                );
            }
            return None;
        }
        let mut vars = HashMap::new();
        let mut arg_names = Vec::new();
        let mut key_args = Vec::new();
        for (param, arg) in params.iter().zip(&arg_exprs) {
            let lowered = self.lower(file, arg, env)?;
            arg_names
                .push(Resolver::segments(arg).map_or_else(|| "…".to_string(), |s| s.join(".")));
            key_args.push(format!(
                "{param}={}{}",
                lowered.schema.to_json(),
                if lowered.nullable { "?" } else { "" }
            ));
            vars.insert(param.clone(), lowered);
        }
        let key: DefKey = (
            class_file.file_id(self.resolver.db),
            index,
            key_args.join(","),
        );
        if let Some(def) = self.keys.get(&key) {
            return Some(Lowered::plain(Schema::Ref(def.clone())));
        }
        let base = if arg_names.is_empty() {
            name.clone()
        } else {
            format!("{name}[{}]", arg_names.join(", "))
        };
        let def = self.def_name(&base, class_file, &key);
        self.keys.insert(key, def.clone());
        let env = Env {
            vars: Arc::new(vars),
        };

        let kind = self.class_kind(class_file, &class, 0)?;
        let schema = match kind {
            ClassKind::Enum => self.lower_enum(class_file, &class)?,
            ClassKind::TypedDict | ClassKind::Dataclass => {
                Schema::Object(self.class_props(class_file, index, kind, &env, 0)?)
            }
        };
        self.docs.insert(def.clone(), docstring(&class.body));
        self.def_ranges.insert(
            def.clone(),
            SourceRange::new(
                class_file.file_id(self.resolver.db),
                class.name.range.start().to_u32(),
                class.name.range.end().to_u32(),
            ),
        );
        self.defs.insert(def.clone(), schema);
        Some(Lowered::plain(Schema::Ref(def)))
    }

    fn def_name(&mut self, base: &str, file: SourceFile, key: &DefKey) -> String {
        let taken = |l: &Self, name: &str| l.names.get(name).is_some_and(|k| k != key);
        let mut name = base.to_string();
        if taken(self, &name) {
            let stem = std::path::Path::new(file.path(self.resolver.db))
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            name = format!("{stem}.{base}");
            let mut n = 2;
            while taken(self, &name) {
                name = format!("{stem}.{base}{n}");
                n += 1;
            }
        }
        self.names.insert(name.clone(), key.clone());
        name
    }

    /// A class's type parameters: PEP 695's `class Page[T]`, or its
    /// `Generic[T]` base.
    fn type_params(&self, file: SourceFile, class: &StmtClassDef) -> Vec<String> {
        if let Some(tp) = &class.type_params {
            return tp
                .type_params
                .iter()
                .filter_map(|p| match p {
                    ruff_python_ast::TypeParam::TypeVar(v) => Some(v.name.to_string()),
                    _ => None,
                })
                .collect();
        }
        let Some(arguments) = &class.arguments else {
            return Vec::new();
        };
        for base in arguments.args.iter() {
            let Expr::Subscript(s) = base else {
                continue;
            };
            if self.resolver.known_of(file, base, 0) != Some(Known::Generic) {
                continue;
            }
            let params: Vec<&Expr> = match s.slice.as_ref() {
                Expr::Tuple(t) => t.elts.iter().collect(),
                one => vec![one],
            };
            return params
                .into_iter()
                .filter_map(|p| Resolver::segments(p).map(|s| s.join(".")))
                .collect();
        }
        Vec::new()
    }

    /// Whether a class is a dataclass, a TypedDict or an Enum — or none of
    /// those, which is reported.
    fn class_kind(
        &mut self,
        file: SourceFile,
        class: &StmtClassDef,
        depth: u32,
    ) -> Option<ClassKind> {
        if depth > 16 {
            return None;
        }
        let name = class.name.as_str();
        let mut dataclass = false;
        for d in &class.decorator_list {
            match self.resolver.known_of(file, &d.expression, 0) {
                Some(Known::Dataclass) => dataclass = true,
                Some(Known::Pydantic) => {
                    self.error(
                        file,
                        d.range,
                        "pydantic dataclasses are not supported in a config's type yet; use a \
                         standard-library dataclass",
                    );
                    return None;
                }
                _ => {}
            }
        }
        let mut kind = None;
        if let Some(arguments) = &class.arguments {
            for base in arguments.args.iter() {
                let base_kind = match self.resolver.known_of(file, base, 0) {
                    Some(Known::TypedDict) => Some(ClassKind::TypedDict),
                    Some(Known::Enum) => Some(ClassKind::Enum),
                    Some(Known::Generic) | Some(Known::Str) | Some(Known::Int) => None,
                    Some(Known::Pydantic) => {
                        self.error(
                            file,
                            base.range(),
                            "pydantic models are not supported in a config's type yet; use a \
                             dataclass",
                        );
                        return None;
                    }
                    Some(Known::Flag) => {
                        self.error(
                            file,
                            base.range(),
                            "a flag enum is not supported in a config's type; use a `list` of an \
                             `Enum`",
                        );
                        return None;
                    }
                    _ => {
                        // Another class of the app: of the same kind.
                        let Some(segs) = Resolver::segments(match base {
                            Expr::Subscript(s) => s.value.as_ref(),
                            other => other,
                        }) else {
                            self.error(file, base.range(), "unsupported base class in config type");
                            return None;
                        };
                        match self.resolver.resolve(file, &segs, 0) {
                            Target::External(path) if path == "builtins.object" => None,
                            Target::Class(f, i) => {
                                let parent = self.resolver.class(f, i)?;
                                Some(self.class_kind(f, &parent, depth + 1)?)
                            }
                            _ => {
                                self.error(
                                    file,
                                    base.range(),
                                    format!(
                                        "`{}` can't be the base of a config's type",
                                        segs.join(".")
                                    ),
                                );
                                return None;
                            }
                        }
                    }
                };
                if base_kind.is_some() {
                    kind = base_kind;
                }
            }
        }
        match (kind, dataclass) {
            (Some(ClassKind::Enum), _) => Some(ClassKind::Enum),
            (Some(ClassKind::TypedDict), false) => Some(ClassKind::TypedDict),
            (_, true) => Some(ClassKind::Dataclass),
            (Some(ClassKind::Dataclass), false) => {
                self.error(
                    file,
                    class.name.range,
                    format!("`{name}` extends a dataclass, so it must be a `@dataclass` too"),
                );
                None
            }
            (None, false) => {
                self.error(
                    file,
                    class.name.range,
                    format!(
                        "`{name}` is not a type Encore can describe in a config: declare it a \
                         `@dataclass`, a `TypedDict` or an `Enum`"
                    ),
                );
                None
            }
        }
    }

    fn lower_enum(&mut self, file: SourceFile, class: &StmtClassDef) -> Option<Schema> {
        let mut values = Vec::new();
        for stmt in &class.body {
            let Stmt::Assign(a) = stmt else {
                continue;
            };
            let [Expr::Name(n)] = a.targets.as_slice() else {
                continue;
            };
            if n.id.starts_with('_') {
                continue;
            }
            match literal(&a.value) {
                Some(Value::String(s)) => values.push(Value::String(s)),
                Some(Value::Number(v)) if v.is_i64() || v.is_u64() => values.push(Value::Number(v)),
                _ => {
                    self.error(
                        file,
                        a.value.range(),
                        "enum member values must be string or integer literals because those values \
                     are written in config files",
                    );
                    return None;
                }
            }
        }
        if values.is_empty() {
            self.error(
                file,
                class.name.range,
                format!("`{}` has no members", class.name),
            );
            return None;
        }
        Some(Schema::Enum(values))
    }

    /// The fields of the dataclass or TypedDict at `index` in `file`, its
    /// bases' first.
    fn class_props(
        &mut self,
        file: SourceFile,
        index: usize,
        kind: ClassKind,
        env: &Env,
        depth: u32,
    ) -> Option<Vec<Property>> {
        if depth > 16 {
            return None;
        }
        let class = self.resolver.class(file, index)?;
        let mut props: Vec<Property> = Vec::new();

        let mut total = true;
        if let Some(arguments) = &class.arguments {
            for kw in arguments.keywords.iter() {
                if kw.arg.as_ref().is_some_and(|a| a.as_str() == "total") {
                    total = !matches!(&kw.value, Expr::BooleanLiteral(b) if !b.value);
                }
            }
            // Bases first, as Python orders the fields: the last base's
            // fields come first in the method resolution order.
            for base in arguments.args.iter().rev() {
                let segs = Resolver::segments(match base {
                    Expr::Subscript(s) => s.value.as_ref(),
                    other => other,
                });
                let Some(segs) = segs else { continue };
                if let Target::Class(f, i) = self.resolver.resolve(file, &segs, 0) {
                    if matches!(base, Expr::Subscript(_)) {
                        self.error(
                            file,
                            base.range(),
                            "a generic base class is not supported in a config's type",
                        );
                        return None;
                    }
                    for p in self.class_props(f, i, kind, &Env::default(), depth + 1)? {
                        props.retain(|q| q.name != p.name);
                        props.push(p);
                    }
                }
            }
        }

        let body: Vec<&Stmt> = class.body.iter().collect();
        // Every field is lowered, so that each problem is reported at once.
        let mut failed = false;
        for (i, stmt) in body.iter().enumerate() {
            let Stmt::AnnAssign(field) = stmt else {
                continue;
            };
            let Expr::Name(target) = field.target.as_ref() else {
                continue;
            };
            let name = target.id.to_string();
            let description = match body.get(i + 1) {
                Some(Stmt::Expr(e)) => match e.value.as_ref() {
                    Expr::StringLiteral(s) => Some(clean_doc(s.value.to_str())),
                    _ => None,
                },
                _ => None,
            };
            let prop = match kind {
                ClassKind::Dataclass => self.dataclass_field(file, field, &name, env),
                ClassKind::TypedDict => self.typeddict_field(file, field, &name, total, env),
                ClassKind::Enum => Some(None),
            };
            match prop {
                Some(Some(prop)) => {
                    props.retain(|q| q.name != prop.name);
                    props.push(prop.description(description));
                }
                Some(None) => {}
                None => failed = true,
            }
        }
        (!failed).then_some(props)
    }

    /// A dataclass field's property, or `None` for one that is no part of
    /// the value (a `ClassVar`, `KW_ONLY`, `init=False`).
    fn dataclass_field(
        &mut self,
        file: SourceFile,
        field: &StmtAnnAssign,
        name: &str,
        env: &Env,
    ) -> Option<Option<Property>> {
        match self.resolver.known_of(file, &field.annotation, 0) {
            Some(Known::ClassVar) | Some(Known::KwOnly) => return Some(None),
            Some(Known::InitVar) => {
                self.error(
                    file,
                    field.annotation.range(),
                    "`InitVar` is not supported in config types because every field is deserialized \
                 from config",
                );
                return None;
            }
            _ => {}
        }
        let mut has_default = field.value.is_some();
        if let Some(value) = &field.value
            && let (Some(Known::Field), Expr::Call(call)) =
                (self.resolver.known_of(file, value, 0), value.as_ref())
        {
            let kw = |k: &str| {
                call.arguments
                    .keywords
                    .iter()
                    .find(|w| w.arg.as_ref().is_some_and(|a| a.as_str() == k))
            };
            if kw("init").is_some_and(|w| matches!(&w.value, Expr::BooleanLiteral(b) if !b.value)) {
                return Some(None);
            }
            has_default = kw("default").is_some() || kw("default_factory").is_some();
        }

        let lowered = self.lower(file, &field.annotation, env)?;
        if lowered.secret {
            return self
                .secret_field(file, field, name, lowered.nullable)
                .map(Some);
        }
        if lowered.none {
            self.error(
                file,
                field.annotation.range(),
                "`None` alone is not a valid config type",
            );
            return None;
        }
        // An optional field is left out as `None`: config files can't write
        // `None` (a JSON `null` removes the value instead).
        let required = !has_default && !lowered.nullable;
        Some(Some(Property::new(name, member_schema(lowered), required)))
    }

    /// `api_key: Secret[str] = Secret[str]("StripeKey")`: the default names
    /// the secret, whose scope is the config's — a service's own for a
    /// service's config, shared for a shared one, global for a global one.
    /// The secret must be declared in code with that scope, which the shared
    /// parser code checks.
    fn secret_field(
        &mut self,
        file: SourceFile,
        field: &StmtAnnAssign,
        name: &str,
        nullable: bool,
    ) -> Option<Property> {
        let scope = match self.config_scope {
            ConfigScope::Service => SecretScope::Service,
            ConfigScope::Shared => SecretScope::Shared,
            ConfigScope::Global => SecretScope::Global,
        };
        let hint = format!(
            "secret fields must specify the secret name via a default value, e.g. \
             `{name}: Secret[str] = Secret[str](\"Name\")`"
        );
        if nullable {
            self.error(
                file,
                field.annotation.range(),
                "a secret field cannot be `Optional`; declare it as `Secret[str]` directly",
            );
            return None;
        }
        let Some(value) = &field.value else {
            self.error(file, field.range, hint);
            return None;
        };
        let Expr::Call(call) = value.as_ref() else {
            self.error(file, value.range(), hint);
            return None;
        };
        let optional = match self.resolver.known_of(file, value, 0) {
            Some(Known::Secret) => false,
            Some(Known::OptionalSecret) => true,
            _ => {
                self.error(file, value.range(), hint);
                return None;
            }
        };
        if let Expr::Subscript(s) = call.func.as_ref()
            && !self.holds_str(file, &s.slice)
        {
            return None;
        }
        if let Some(kw) = call
            .arguments
            .keywords
            .iter()
            .find(|k| k.arg.as_ref().is_none_or(|a| a.as_str() == "scope"))
        {
            self.error(file, kw.range(), SECRET_FIELD_SCOPE);
            return None;
        }
        let Some(name_arg) = call.arguments.args.first() else {
            self.error(file, call.range, hint);
            return None;
        };
        let Some(Value::String(secret)) = literal(name_arg) else {
            self.error(
                file,
                name_arg.range(),
                "secret name must be a string literal",
            );
            return None;
        };
        if !crate::secrets::is_secret_name(&secret) {
            self.error(
                file,
                name_arg.range(),
                format!(
                    "invalid secret name '{secret}': must be an identifier — a letter or \
                     underscore, then letters, digits and underscores"
                ),
            );
            return None;
        }
        let range = self.range(file, name_arg.range());
        if !self
            .sites
            .iter()
            .any(|s| s.name == secret && s.scope == scope && s.optional == optional)
        {
            self.sites.push(SecretSite {
                name: secret.clone(),
                scope,
                optional,
                path: file.path(self.resolver.db).clone(),
                range,
            });
        }
        Some(Property::new(
            name,
            Schema::Secret {
                name: secret,
                optional,
            },
            false,
        ))
    }

    fn typeddict_field(
        &mut self,
        file: SourceFile,
        field: &StmtAnnAssign,
        name: &str,
        total: bool,
        env: &Env,
    ) -> Option<Option<Property>> {
        if let Some(value) = &field.value {
            self.error(
                file,
                value.range(),
                "`TypedDict` fields cannot have default values",
            );
            return None;
        }
        let mut ann: &Expr = &field.annotation;
        let mut required = total;
        while let Some(k @ (Known::NotRequired | Known::Required)) =
            self.resolver.known_of(file, ann, 0)
        {
            let Expr::Subscript(s) = ann else { break };
            required = k == Known::Required;
            ann = &s.slice;
        }
        let lowered = self.lower(file, ann, env)?;
        if lowered.secret {
            self.error(
                file,
                ann.range(),
                "a `TypedDict` cannot contain a secret field because secret fields require a \
                     default value; use a `@dataclass` instead",
            );
            return None;
        }
        if lowered.none {
            self.error(file, ann.range(), "`None` alone is not a valid config type");
            return None;
        }
        let required = required && !lowered.nullable;
        Some(Some(Property::new(name, member_schema(lowered), required)))
    }
}

/// The schema of a field or member: `None`able if it may be.
fn member_schema(l: Lowered) -> Schema {
    if l.nullable {
        Schema::Nullable(Box::new(l.schema))
    } else {
        l.schema
    }
}

fn flatten_union<'e>(expr: &'e Expr, out: &mut Vec<&'e Expr>) {
    match expr {
        Expr::BinOp(b) if matches!(b.op, Operator::BitOr) => {
            flatten_union(&b.left, out);
            flatten_union(&b.right, out);
        }
        other => out.push(other),
    }
}

/// A literal's JSON value: a string, an integer (with its sign), a float, a
/// boolean, or `None`.
fn literal(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::StringLiteral(s) => Some(Value::String(s.value.to_str().to_string())),
        Expr::BooleanLiteral(b) => Some(Value::Bool(b.value)),
        Expr::NoneLiteral(_) => Some(Value::Null),
        Expr::NumberLiteral(n) => match &n.value {
            Number::Int(i) => i
                .as_i64()
                .map(Value::from)
                .or_else(|| i.as_u64().map(Value::from)),
            Number::Float(f) => serde_json::Number::from_f64(*f).map(Value::Number),
            Number::Complex { .. } => None,
        },
        Expr::UnaryOp(u) if matches!(u.op, UnaryOp::USub) => match literal(&u.operand)? {
            Value::Number(n) => match n.as_i64() {
                Some(i) => Some(Value::from(-i)),
                None => n
                    .as_f64()
                    .and_then(|f| serde_json::Number::from_f64(-f))
                    .map(Value::Number),
            },
            _ => None,
        },
        _ => None,
    }
}

/// A class's docstring, cleaned.
fn docstring(body: &[Stmt]) -> Option<String> {
    match body.first()? {
        Stmt::Expr(e) => match e.value.as_ref() {
            Expr::StringLiteral(s) => Some(clean_doc(s.value.to_str())),
            _ => None,
        },
        _ => None,
    }
}

/// A docstring as `inspect.cleandoc` leaves it: the first line as written,
/// the rest dedented, blank lines around it dropped.
fn clean_doc(text: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default().trim().to_string();
    let rest: Vec<&str> = lines.collect();
    let indent = rest
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out: Vec<String> = vec![first];
    out.extend(
        rest.iter()
            .map(|l| l.get(indent..).unwrap_or("").trim_end().to_string()),
    );
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    while out.first().is_some_and(|l| l.is_empty()) {
        out.remove(0);
    }
    out.join("\n")
}
