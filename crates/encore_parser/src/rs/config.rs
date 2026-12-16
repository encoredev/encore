//! A Rust config's schema, derived from the type it is declared with.
//!
//! `static CHECKOUT: Config<Checkout> = Config::new("checkout")` names
//! `Checkout`; this resolves it — through the file's `use`s, the crate's
//! module tree, and the workspace's path dependencies — and lowers it, and
//! every type it holds, to an [`encore_appconfig::schema::Document`].
//!
//! The schema must say exactly what serde accepts, since a value that passes
//! it is handed to serde. So a type is lowered only when Encore can model how
//! serde reads it, and refused otherwise, with a diagnostic at the part of the
//! type that is the problem: an approximate schema would let through values
//! the service then fails to read. See `ENC0040`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use encore_appconfig::schema::{Document, Property, Schema, StringFormat};
use salsa::Accumulator;
use serde_json::Value;

use crate::config::{ConfigLowering, SecretSite};
use crate::db::Db;
use crate::ir::{ConfigScope, Diagnostic, ErrorCode, Resource, SecretScope, SourceRange, TypeExpr};
use crate::queries::{Diag, Item, ParsedModule, SourceFile, Workspace, parse};

use super::deps::{ModuleLoc, rs_module_tree};
use super::types::{Body, ConfigAttrs, Field, Fields, Num, TypeDef, TypeTable, Variant};
use super::uses::resolve_module_path;

pub(super) mod pubsub;

/// Marked JSON wire schema for a locally declared topic Bind. Unknown shapes
/// are withheld, not treated as messages with no sensitive fields.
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
/// cannot describe. Reads files through `parse`, so it re-runs on any edit to
/// a file whose types it read; [`config_schema`] is the backdating view.
#[salsa::tracked(returns(ref))]
pub fn rs_config_lowering<'db>(
    db: &'db dyn Db,
    ws: Workspace,
    file: SourceFile,
    item: Item<'db>,
) -> ConfigLowering {
    let Resource::Config(config) = item.data(db) else {
        return ConfigLowering::default();
    };
    let Some(value_type) = &config.value_type else {
        // Reported by the walk.
        return ConfigLowering::default();
    };
    let mut l = Lowerer {
        db,
        ws,
        config_scope: config.scope,
        context_field: false,
        defs: BTreeMap::new(),
        keys: HashMap::new(),
        names: HashMap::new(),
        secret_defs: HashMap::new(),
        docs: HashMap::new(),
        def_ranges: HashMap::new(),
        recursive: HashSet::new(),
        expanding: Vec::new(),
        depth: 0,
        too_deep: false,
        sites: Vec::new(),
        diagnostics: Vec::new(),
    };
    let scope = Scope {
        file,
        module: Vec::new(),
        env: Rc::new(HashMap::new()),
    };
    let root = l.lower(&scope, value_type, item.context_range(db));
    for d in &l.diagnostics {
        Diag(d.clone()).accumulate(db);
    }
    let Some(root) = root else {
        return ConfigLowering::default();
    };
    if !l.diagnostics.is_empty() {
        return ConfigLowering::default();
    }
    if root.optional {
        Diag(Diagnostic::error(
            ErrorCode::UnsupportedConfigType,
            "a config value cannot be `Option`: declare it with the inner type directly",
            Some(item.context_range(db)),
        ))
        .accumulate(db);
        return ConfigLowering::default();
    }
    // The runtime puts a secret's placeholder at its field, and the value
    // itself is no field.
    if root.secret_type {
        Diag(Diagnostic::error(
            ErrorCode::UnsupportedConfigType,
            "a config cannot be a bare `Secret`: put it in a struct field instead, e.g. \
             `#[config(secret = \"StripeKey\")] api_key: Secret`",
            Some(item.context_range(db)),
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
    if crate::config::refuse_secrets_in_collections(db, &doc, item.context_range(db)) {
        return ConfigLowering::default();
    }
    if crate::config::refuse_recursive_secrets(
        db,
        &doc,
        |name| l.def_ranges.get(name).copied(),
        item.context_range(db),
    ) {
        return ConfigLowering::default();
    }
    ConfigLowering {
        schema: crate::config::lowered(&doc),
        secret_sites: l.sites,
    }
}

/// The JSON Schema of the type the Request Context field Bind `bind`, in
/// `file`, is declared with: `User` in `static USER: Field<User> =
/// Field::new("user")` or `= Field::named("user")`. `None` when it cannot be
/// described, which is reported, or there is no such Bind.
///
/// `at` is an offset in the Bind's initializer: inline modules may each
/// declare a `USER`, and it says which one is meant.
///
/// A field's value is JSON, read and written by serde as a config's is, so
/// its schema is derived by the same rules, but for its root, which may be
/// any of the types, and secrets, which a field cannot hold.
#[salsa::tracked(returns(ref))]
pub fn rs_context_field_schema(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: String,
    at: u32,
) -> Option<String> {
    let ParsedModule::Rs(parsed) = parse(db, file)? else {
        return None;
    };
    let (_, field) = parsed.field_types.range(..=at).next_back()?;
    if at >= field.end || field.bind != bind {
        return None;
    }
    let at = SourceRange::new(file.file_id(db), field.range.0, field.range.1);
    let mut l = Lowerer {
        db,
        ws,
        config_scope: ConfigScope::Global,
        context_field: true,
        defs: BTreeMap::new(),
        keys: HashMap::new(),
        names: HashMap::new(),
        secret_defs: HashMap::new(),
        docs: HashMap::new(),
        def_ranges: HashMap::new(),
        recursive: HashSet::new(),
        expanding: Vec::new(),
        depth: 0,
        too_deep: false,
        sites: Vec::new(),
        diagnostics: Vec::new(),
    };
    let scope = Scope {
        file,
        module: field.module.clone(),
        env: Rc::new(HashMap::new()),
    };
    let root = l.lower(&scope, &field.value_type, at);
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

/// Why a context field's type cannot hold a secret.
const SECRET_IN_CONTEXT_FIELD: &str = "a context field cannot read a secret: its value travels \
    with the request, so a secret in it would be sent to every service the request reaches";

/// The parts of a field declaration needed after the syn tree is dropped.
#[derive(Debug)]
pub(super) struct FieldType {
    bind: String,
    end: u32,
    module: Vec<String>,
    value_type: TypeExpr,
    range: super::types::Range,
}

/// Keep only the initializers the resource walk identified as fields. Inline
/// modules can use the same binding name with different types.
pub(super) fn collect_field_types(
    items: &[syn::Item],
    fields: &BTreeSet<u32>,
    offsets: &super::range::Offsets,
    module: &mut Vec<String>,
    out: &mut BTreeMap<u32, FieldType>,
) {
    for item in items {
        let (bind, ty, expr) = match item {
            syn::Item::Static(s) => (&s.ident, &s.ty, &s.expr),
            syn::Item::Const(c) => (&c.ident, &c.ty, &c.expr),
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    module.push(m.ident.to_string());
                    collect_field_types(inner, fields, offsets, module, out);
                    module.pop();
                }
                continue;
            }
            _ => continue,
        };
        let (lo, end) = offsets.expr_range(expr);
        if !fields.contains(&lo) {
            continue;
        }
        let TypeExpr::Path { args, .. } = super::types::type_expr(ty) else {
            continue;
        };
        let Ok([value_type]) = <[TypeExpr; 1]>::try_from(args) else {
            continue;
        };
        out.insert(
            lo,
            FieldType {
                bind: bind.to_string(),
                end,
                module: module.clone(),
                value_type,
                range: offsets.span(syn::spanned::Spanned::span(ty)),
            },
        );
    }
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

/// Where a type expression is read: the file and inline module it is written
/// in, and the type parameters in scope, already lowered.
#[derive(Clone)]
struct Scope {
    file: SourceFile,
    module: Vec<String>,
    env: Rc<HashMap<String, Lowered>>,
}

/// A lowered type.
#[derive(Debug, Clone)]
struct Lowered {
    schema: Schema,
    /// Whether it is an `Option`: a field of it may be left out.
    optional: bool,
    /// Whether it holds a secret field anywhere.
    secret: bool,
    /// Whether it is a secret type (before its field names the secret).
    secret_type: bool,
    /// Whether the secret type is `OptionalSecret`.
    secret_optional: bool,
    /// Whether it is a string type (a valid map key).
    string_like: bool,
}

impl Lowered {
    fn plain(schema: Schema) -> Self {
        Lowered {
            schema,
            optional: false,
            secret: false,
            secret_type: false,
            secret_optional: false,
            string_like: false,
        }
    }
}

/// A type Encore knows without a definition: Rust's primitives, the
/// standard library's containers, and the SDK's own types.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Known {
    Bool,
    Int(i128, i128),
    Float32,
    Float64,
    String,
    Char,
    Str,
    PathBuf,
    Option,
    Vec,
    Set,
    Map,
    /// `Box`, `Arc`, `Rc`, `Cow`: read as what they hold.
    Transparent,
    JsonValue,
    JsonMap,
    Duration,
    Secret,
    OptionalSecret,
    StdDuration,
    WideInt,
}

/// What a path names.
enum Resolved {
    Param(Lowered),
    Def {
        file: SourceFile,
        module: Vec<String>,
        index: usize,
    },
    Known(Known),
    NotFound,
}

/// A definition's identity, with the arguments it is instantiated with.
type DefKey = (SourceFile, Vec<String>, String, String);

/// How deep types may nest before the lowering gives up: a generic type that
/// holds itself with other arguments (`next: Box<Node<Vec<T>>>`) never ends.
const MAX_DEPTH: u32 = 64;

struct Lowerer<'db> {
    db: &'db dyn Db,
    ws: Workspace,
    config_scope: ConfigScope,
    /// Whether the type is a Request Context field's, which holds no secret.
    context_field: bool,
    defs: BTreeMap<String, Schema>,
    /// Each lowered (or being lowered) definition's name in `defs`.
    keys: HashMap<DefKey, String>,
    /// Which definition holds each name, to qualify a colliding one.
    names: HashMap<String, DefKey>,
    /// Whether each definition holds a secret field.
    secret_defs: HashMap<String, bool>,
    /// Each definition's doc comment.
    docs: HashMap<String, Option<String>>,
    /// Where each definition is declared.
    def_ranges: HashMap<String, SourceRange>,
    /// The definitions referred to while they were being lowered.
    recursive: HashSet<String>,
    /// The aliases being expanded since the last struct or enum. One met
    /// again refers to itself, which Rust refuses too.
    expanding: Vec<(SourceFile, Vec<String>, usize)>,
    depth: u32,
    /// Whether the lowering went past [`MAX_DEPTH`].
    too_deep: bool,
    sites: Vec<SecretSite>,
    diagnostics: Vec<Diagnostic>,
}

impl<'db> Lowerer<'db> {
    fn error(&mut self, range: SourceRange, message: impl Into<String>) {
        let d = Diagnostic::error(ErrorCode::UnsupportedConfigType, message, Some(range));
        if !self.diagnostics.contains(&d) {
            self.diagnostics.push(d);
        }
    }

    fn table(&self, file: SourceFile) -> Option<std::sync::Arc<super::ParsedRsModule>> {
        match parse(self.db, file) {
            Some(ParsedModule::Rs(m)) => Some(m),
            _ => None,
        }
    }

    fn range(&self, file: SourceFile, r: super::types::Range) -> SourceRange {
        SourceRange::new(file.file_id(self.db), r.0, r.1)
    }

    fn loc(&self, file: SourceFile) -> Option<ModuleLoc> {
        rs_module_tree(self.db, self.ws)
            .files
            .get(file.path(self.db))
            .cloned()
    }

    /// Lowers `ty`, written in `scope`; `at` is where to report it.
    fn lower(&mut self, scope: &Scope, ty: &TypeExpr, at: SourceRange) -> Option<Lowered> {
        // Past the limit once, the type has no schema: stop, rather than take
        // each of its other branches that deep too.
        if self.too_deep {
            return None;
        }
        self.depth += 1;
        let out = if self.depth > MAX_DEPTH {
            self.too_deep = true;
            self.error(at, "the type nests too deeply");
            None
        } else {
            self.lower_inner(scope, ty, at)
        };
        self.depth -= 1;
        out
    }

    fn lower_inner(&mut self, scope: &Scope, ty: &TypeExpr, at: SourceRange) -> Option<Lowered> {
        match ty {
            TypeExpr::Path { segments, args } => {
                let resolved = self.resolve(scope, segments, 0);
                self.lower_resolved(scope, resolved, segments, args, at)
            }
            TypeExpr::Reference(_) => {
                self.error(
                    at,
                    format!(
                        "`{ty}` borrows its data, but config values must use owned types: use `String` \
                     instead of `&str`, or use the owned type directly"
                    ),
                );
                None
            }
            TypeExpr::Tuple(items) if items.is_empty() => {
                self.error(
                    at,
                    "`()` cannot be used as a config type because it holds no value",
                );
                None
            }
            TypeExpr::Tuple(_) => {
                self.error(
                    at,
                    format!("`{ty}`: a tuple is not supported in a config's type; use a struct"),
                );
                None
            }
            TypeExpr::Array(_) => {
                self.error(
                    at,
                    format!(
                        "`{ty}`: a fixed-size array is not supported in a config's type; use `Vec`"
                    ),
                );
                None
            }
            TypeExpr::Other(text) => {
                self.error(at, format!("`{text}` is not supported in a config's type"));
                None
            }
        }
    }

    fn lower_resolved(
        &mut self,
        scope: &Scope,
        resolved: Resolved,
        segments: &[String],
        args: &[TypeExpr],
        at: SourceRange,
    ) -> Option<Lowered> {
        let written = segments.join("::");
        match resolved {
            Resolved::Param(l) => Some(l),
            Resolved::Known(known) => self.lower_known(scope, known, &written, args, at),
            Resolved::Def {
                file,
                module,
                index,
            } => {
                let mut lowered_args = Vec::new();
                for arg in args {
                    lowered_args.push(self.lower(scope, arg, at)?);
                }
                self.lower_def(file, module, index, args, lowered_args, at)
            }
            Resolved::NotFound => {
                let message = match segments.first().map(String::as_str) {
                    Some("std" | "core" | "alloc") => format!(
                        "`{written}` is not supported in a config's type: it holds booleans, \
                         numbers, strings, `Option`, `Vec`, sets, maps with string keys, \
                         `Box`/`Arc`/`Rc`, `serde_json::Value`, and types of the app's own that \
                         derive `Deserialize`"
                    ),
                    Some("encore") => format!(
                        "`{written}` is not a type a config can hold: the SDK's are \
                         `encore::config::Duration` and the secret types, as fields naming the \
                         secret they read"
                    ),
                    _ if segments.len() > 1 => format!(
                        "Encore cannot find `{written}`, or cannot describe it: a config's type \
                         may only hold types of the app's own crates, and the standard ones \
                         Encore knows"
                    ),
                    _ => format!(
                        "Encore cannot find `{written}`: a config's type must be declared in the \
                         app's own crates, and reached through `use` items or paths"
                    ),
                };
                self.error(at, message);
                None
            }
        }
    }

    fn lower_known(
        &mut self,
        scope: &Scope,
        known: Known,
        written: &str,
        args: &[TypeExpr],
        at: SourceRange,
    ) -> Option<Lowered> {
        let arg = |l: &mut Self, i: usize| -> Option<Lowered> {
            match args.get(i) {
                Some(a) => l.lower(scope, a, at),
                None => {
                    l.error(
                        at,
                        format!("`{written}` needs its type argument written out"),
                    );
                    None
                }
            }
        };
        let string = || Lowered {
            string_like: true,
            ..Lowered::plain(Schema::string())
        };
        Some(match known {
            Known::Bool => Lowered::plain(Schema::Bool),
            Known::Int(min, max) => Lowered::plain(Schema::Integer {
                min: Some(min),
                max: Some(max),
            }),
            // serde reads a number past what an `f32` holds as infinity.
            Known::Float32 => Lowered::plain(Schema::Number {
                min: Some(-(f32::MAX as f64)),
                max: Some(f32::MAX as f64),
            }),
            Known::Float64 => Lowered::plain(Schema::number()),
            Known::String | Known::PathBuf => string(),
            Known::Char => Lowered {
                string_like: true,
                ..Lowered::plain(Schema::String {
                    min_len: Some(1),
                    max_len: Some(1),
                    pattern: None,
                    format: None,
                })
            },
            Known::Str => {
                self.error(
                    at,
                    "`str` borrows its data: use `String`, or `Box<str>`/`Arc<str>`",
                );
                return None;
            }
            Known::Option => {
                let inner = arg(self, 0)?;
                Lowered {
                    schema: Schema::Nullable(Box::new(inner.schema)),
                    optional: true,
                    secret: inner.secret,
                    secret_type: inner.secret_type,
                    secret_optional: inner.secret_optional,
                    string_like: false,
                }
            }
            Known::Vec | Known::Set => {
                let inner = arg(self, 0)?;
                if inner.secret || inner.secret_type {
                    self.error(
                        at,
                        "a secret field cannot be inside a list: every element would read the \
                         same secret",
                    );
                    return None;
                }
                Lowered::plain(Schema::Array {
                    items: Box::new(inner.schema),
                    min_items: None,
                    max_items: None,
                    unique: known == Known::Set,
                })
            }
            Known::Map => {
                let key = arg(self, 0)?;
                let value = arg(self, 1)?;
                if !key.string_like {
                    self.error(
                        at,
                        format!("`{written}` keys must be strings because config maps are serialized as JSON objects"),
                    );
                    return None;
                }
                // A map's keys are checked as strings and nothing narrower,
                // so a key type that holds less than any string (a `char`)
                // would pass validation and then fail to deserialize.
                if !matches!(
                    key.schema,
                    Schema::String {
                        min_len: None,
                        max_len: None,
                        pattern: None,
                        format: None,
                    }
                ) {
                    self.error(
                        at,
                        format!(
                            "`{written}` keys must be `String`s: config map keys allow arbitrary strings, \
                         which narrower key types such as `char` cannot represent"
                        ),
                    );
                    return None;
                }
                if value.secret || value.secret_type {
                    self.error(
                        at,
                        "a secret field cannot be inside a map: every entry would read the same \
                         secret",
                    );
                    return None;
                }
                Lowered::plain(Schema::Map {
                    values: Box::new(value.schema),
                })
            }
            Known::Transparent => {
                // `Box<str>`, `Arc<str>`, `Cow<'_, str>`: a string.
                if let Some(TypeExpr::Path { segments, args }) = args.first()
                    && segments.len() == 1
                    && segments[0] == "str"
                    && args.is_empty()
                {
                    return Some(string());
                }
                arg(self, 0)?
            }
            Known::JsonValue => Lowered::plain(Schema::Any),
            Known::JsonMap => Lowered::plain(Schema::Map {
                values: Box::new(Schema::Any),
            }),
            Known::Duration => Lowered::plain(Schema::String {
                min_len: None,
                max_len: None,
                pattern: None,
                format: Some(StringFormat::Duration),
            }),
            Known::Secret | Known::OptionalSecret if self.context_field => {
                self.error(at, SECRET_IN_CONTEXT_FIELD);
                return None;
            }
            Known::Secret => Lowered {
                secret_type: true,
                ..Lowered::plain(Schema::Any)
            },
            Known::OptionalSecret => Lowered {
                secret_type: true,
                secret_optional: true,
                ..Lowered::plain(Schema::Any)
            },
            Known::StdDuration => {
                self.error(
                    at,
                    "`std::time::Duration` deserializes as a seconds/nanoseconds object; use \
                     `encore::config::Duration` instead, which parses duration strings like \"30s\"",
                );
                return None;
            }
            Known::WideInt => {
                self.error(
                    at,
                    format!("`{written}` can hold integers wider than a JSON number can represent accurately"),
                );
                return None;
            }
        })
    }

    /// Resolves a path written in `scope` to what it names.
    fn resolve(&mut self, scope: &Scope, segments: &[String], depth: u32) -> Resolved {
        if depth > 16 || segments.is_empty() {
            return Resolved::NotFound;
        }
        let Some(table) = self.table(scope.file) else {
            return Resolved::NotFound;
        };
        let table = table.type_table();
        let first = &segments[0];

        if segments.len() == 1 {
            if let Some(param) = scope.env.get(first) {
                return Resolved::Param(param.clone());
            }
            // Declared in this module.
            if let Some((index, _)) = table.get(&scope.module, first) {
                return Resolved::Def {
                    file: scope.file,
                    module: scope.module.clone(),
                    index,
                };
            }
        }

        // Brought in by a `use`.
        let uses = table.uses_of(&scope.module);
        if let Some(item) = uses.iter().find(|u| u.local != "*" && u.local == *first) {
            let mut path = item.path.clone();
            path.extend_from_slice(&segments[1..]);
            return self.resolve_absolute(scope, &path, depth + 1);
        }

        if segments.len() == 1 {
            if let Some(known) = primitive(first) {
                return Resolved::Known(known);
            }
            // A glob `use`.
            let globs: Vec<Vec<String>> = uses
                .iter()
                .filter(|u| u.local == "*")
                .map(|u| u.path.clone())
                .collect();
            for glob in globs {
                let mut path = glob;
                path.push(first.clone());
                match self.resolve_absolute(scope, &path, depth + 1) {
                    Resolved::NotFound => {}
                    found => return found,
                }
            }
            return Resolved::NotFound;
        }

        // An inline child module of this one: `inner::Promo`.
        let mut inline = scope.module.clone();
        inline.extend_from_slice(&segments[..segments.len() - 1]);
        if let Some((index, _)) = table.get(&inline, &segments[segments.len() - 1]) {
            return Resolved::Def {
                file: scope.file,
                module: inline,
                index,
            };
        }
        self.resolve_absolute(scope, segments, depth + 1)
    }

    /// Resolves a path that starts at a crate, a module keyword or a module of
    /// the crate: what a `use` names, or a path written out.
    fn resolve_absolute(&mut self, scope: &Scope, path: &[String], depth: u32) -> Resolved {
        if depth > 16 || path.is_empty() {
            return Resolved::NotFound;
        }
        let joined = path.join("::");
        if let Some(known) = known_path(&joined) {
            return Resolved::Known(known);
        }
        if matches!(
            path[0].as_str(),
            "std" | "core" | "alloc" | "encore" | "serde_json" | "serde"
        ) {
            return Resolved::NotFound;
        }
        let (name, module_path) = path.split_last().expect("not empty");

        // `self::`/`super::` from an inline module, and anything the module
        // tree does not know (a file outside any crate), resolve in the file.
        let mut local = scope.module.clone();
        let mut rest = module_path;
        while let Some((head, tail)) = rest.split_first() {
            match head.as_str() {
                "self" => {}
                "super" if !local.is_empty() => {
                    local.pop();
                }
                _ => break,
            }
            rest = tail;
        }
        let local_ok = rest.len() < module_path.len() || self.loc(scope.file).is_none();
        if local_ok {
            let mut module = local.clone();
            module.extend_from_slice(rest);
            if let Some(found) = self.find_in(scope.file, &module, name, depth) {
                return found;
            }
            if self.loc(scope.file).is_none() {
                return Resolved::NotFound;
            }
        }

        let Some(mut loc) = self.loc(scope.file) else {
            return Resolved::NotFound;
        };
        loc.module.extend(scope.module.iter().cloned());
        let Some((file, _, inline)) =
            resolve_module_path(self.db, self.ws, scope.file, &loc, module_path)
        else {
            return Resolved::NotFound;
        };
        self.find_in(file, &inline, name, depth)
            .unwrap_or(Resolved::NotFound)
    }

    /// The definition `name` in inline module `module` of `file`, or what a
    /// `use` there names by it (a re-export).
    fn find_in(
        &mut self,
        file: SourceFile,
        module: &[String],
        name: &str,
        depth: u32,
    ) -> Option<Resolved> {
        let parsed = self.table(file)?;
        let table: &TypeTable = parsed.type_table();
        if let Some((index, _)) = table.get(module, name) {
            return Some(Resolved::Def {
                file,
                module: module.to_vec(),
                index,
            });
        }
        let reexport = table
            .uses_of(module)
            .iter()
            .find(|u| u.local == name)
            .map(|u| u.path.clone());
        let scope = Scope {
            file,
            module: module.to_vec(),
            env: Rc::new(HashMap::new()),
        };
        match reexport {
            Some(path) => match self.resolve_absolute(&scope, &path, depth + 1) {
                Resolved::NotFound => None,
                found => Some(found),
            },
            None => None,
        }
    }

    fn lower_def(
        &mut self,
        file: SourceFile,
        module: Vec<String>,
        index: usize,
        written_args: &[TypeExpr],
        args: Vec<Lowered>,
        at: SourceRange,
    ) -> Option<Lowered> {
        let parsed = self.table(file)?;
        let def: &TypeDef = &parsed.type_table().defs[index];
        let def_range = self.range(file, def.range);

        if args.len() != def.generics.len() {
            self.error(
                at,
                format!(
                    "`{}` requires {} type {}",
                    def.name,
                    def.generics.len(),
                    if def.generics.len() == 1 {
                        "argument"
                    } else {
                        "arguments"
                    }
                ),
            );
            return None;
        }
        let env: HashMap<String, Lowered> = def
            .generics
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect();
        let scope = Scope {
            file,
            module: module.clone(),
            env: Rc::new(env),
        };

        if let Body::Alias(target, range) = &def.body {
            let id = (file, module.clone(), index);
            if self.expanding.contains(&id) {
                self.error(
                    def_range,
                    format!(
                        "type alias `{}` cannot be recursive; define it as a struct instead",
                        def.name
                    ),
                );
                return None;
            }
            let range = self.range(file, *range);
            self.expanding.push(id);
            let lowered = self.lower(&scope, target, range);
            self.expanding.pop();
            return lowered;
        }

        if !def.derives_deserialize {
            self.error(
                def_range,
                format!(
                    "`{}` does not derive serde's `Deserialize`, so Encore cannot inspect how it \
                     is deserialized; add `#[derive(serde::Deserialize)]`",
                    def.name
                ),
            );
            return None;
        }
        for p in &def.problems {
            let r = self.range(file, p.range);
            self.error(r, p.message.clone());
        }

        let arg_key = args
            .iter()
            .map(|a| a.schema.to_json().to_string())
            .collect::<Vec<_>>()
            .join(",");
        let key: DefKey = (file, module.clone(), def.name.clone(), arg_key);
        if let Some(name) = self.keys.get(&key) {
            if !self.defs.contains_key(name) {
                self.recursive.insert(name.clone());
            }
            let secret = self.secret_defs.get(name).copied().unwrap_or(false);
            return Some(Lowered {
                secret,
                ..Lowered::plain(Schema::Ref(name.clone()))
            });
        }
        let name = self.def_name(def, &module, written_args, &key);
        self.keys.insert(key, name.clone());

        // An alias met again inside a struct is recursion through the struct,
        // which its definition describes.
        let expanding = std::mem::take(&mut self.expanding);
        let lowered = match &def.body {
            Body::Struct(fields) => self.lower_struct(&scope, def, fields, def_range),
            Body::Enum(variants) => self.lower_enum(&scope, def, variants, def_range),
            Body::Alias(..) => unreachable!("handled above"),
        };
        self.expanding = expanding;
        let (schema, secret) = lowered?;
        // A newtype or a transparent struct is what it holds: no definition,
        // unless what it holds refers to it.
        let (schema, secret) = match schema.1 {
            Some(inner) if !self.recursive.contains(&name) => {
                self.keys.retain(|_, n| *n != name);
                self.names.remove(&name);
                return Some(inner);
            }
            Some(inner) => (inner.schema, inner.secret),
            None => (schema.0, secret),
        };
        self.secret_defs.insert(name.clone(), secret);
        self.docs.insert(name.clone(), def.doc.clone());
        self.def_ranges.insert(name.clone(), def_range);
        self.defs.insert(name.clone(), schema);
        Some(Lowered {
            secret,
            ..Lowered::plain(Schema::Ref(name))
        })
    }

    /// The name a definition goes by in `$defs`: its own, with its arguments
    /// for a generic one, qualified by its module when another took it.
    fn def_name(
        &mut self,
        def: &TypeDef,
        module: &[String],
        args: &[TypeExpr],
        key: &DefKey,
    ) -> String {
        let mut base = def.name.clone();
        for a in args {
            base.push('_');
            base.push_str(&sanitize(&a.to_string()));
        }
        let mut name = base.clone();
        if self.names.get(&name).is_some_and(|k| k != key) {
            let mut qualified: Vec<String> = self.loc(key.0).map(|l| l.module).unwrap_or_default();
            qualified.extend(module.iter().cloned());
            qualified.push(base.clone());
            name = qualified.join(".");
            let mut n = 2;
            while self.names.get(&name).is_some_and(|k| k != key) {
                name = format!("{}{n}", qualified.join("."));
                n += 1;
            }
        }
        self.names.insert(name.clone(), key.clone());
        name
    }

    /// A struct's schema and whether it holds a secret; or, for a newtype or
    /// transparent struct, the type it holds (the second element).
    #[allow(clippy::type_complexity)]
    fn lower_struct(
        &mut self,
        scope: &Scope,
        def: &TypeDef,
        fields: &Fields,
        def_range: SourceRange,
    ) -> Option<((Schema, Option<Lowered>), bool)> {
        match fields {
            Fields::Unit => {
                self.error(
                    def_range,
                    format!(
                        "unit struct `{}` cannot be used in config (it only deserializes from `null`)",
                        def.name
                    ),
                );
                None
            }
            Fields::Tuple(items) => {
                let kept: Vec<&Field> = items.iter().filter(|f| !f.serde.skip).collect();
                if kept.len() != 1 {
                    self.error(
                        def_range,
                        format!(
                            "`{}`: only single-field tuple structs (newtypes) are supported in config",
                            def.name
                        ),
                    );
                    return None;
                }
                let inner = self.lower_field_type(scope, kept[0])?;
                Some(((Schema::Any, Some(inner)), false))
            }
            Fields::Named(items) => {
                if def.serde.transparent {
                    let kept: Vec<&Field> = items.iter().filter(|f| !f.serde.skip).collect();
                    if kept.len() != 1 {
                        self.error(
                            def_range,
                            "a `#[serde(transparent)]` struct must have exactly one deserialized field",
                        );
                        return None;
                    }
                    let inner = self.lower_field_type(scope, kept[0])?;
                    return Some(((Schema::Any, Some(inner)), false));
                }
                let rule = def.serde.rename_all.as_deref();
                let (props, secret) =
                    self.lower_fields(scope, items, rule, def.serde.default, def_range)?;
                Some(((Schema::Object(props), None), secret.is_some()))
            }
        }
    }

    /// Named fields as properties, and the first of them that holds a
    /// secret, if any does.
    fn lower_fields(
        &mut self,
        scope: &Scope,
        items: &[Field],
        rule: Option<&str>,
        all_default: bool,
        at: SourceRange,
    ) -> Option<(Vec<Property>, Option<SourceRange>)> {
        let file = scope.file;
        let mut props: Vec<Property> = Vec::new();
        let mut secret: Option<SourceRange> = None;
        let mut ok = true;
        for field in items {
            for p in &field.problems {
                let r = self.range(file, p.range);
                self.error(r, p.message.clone());
                ok = false;
            }
            if field.serde.skip {
                continue;
            }
            let field_range = self.range(file, field.range);
            let ident = field
                .name
                .clone()
                .unwrap_or_default()
                .trim_start_matches("r#")
                .to_string();
            if field.serde.flatten {
                let Some(inner) = self.lower_field_type(scope, field) else {
                    ok = false;
                    continue;
                };
                match self.object_properties(&inner) {
                    Some(inner_props) if !inner.optional => {
                        if inner.secret {
                            secret.get_or_insert(field_range);
                        }
                        props.extend(inner_props);
                    }
                    _ => {
                        self.error(
                            field_range,
                            "`serde(flatten)` is only supported on struct fields (not `Option`, map, or enum)",
                        );
                        ok = false;
                    }
                }
                continue;
            }
            let name = match &field.serde.rename {
                Some(n) => n.clone(),
                None => match apply_field_rule(rule, &ident) {
                    Some(n) => n,
                    None => {
                        self.error(
                            at,
                            format!("`{}` is not a serde rename rule", rule.unwrap_or("")),
                        );
                        return None;
                    }
                },
            };
            let Some(lowered) = self.lower_field_type(scope, field) else {
                ok = false;
                continue;
            };
            if lowered.secret {
                secret.get_or_insert(field_range);
            }
            // A secret field is never written: its value is the secret's.
            let required = !(lowered.optional
                || field.serde.default
                || all_default
                || matches!(lowered.schema, Schema::Secret { .. }));
            props
                .push(Property::new(name, lowered.schema, required).description(field.doc.clone()));
        }
        // Two fields that read as one name: serde would take whichever comes
        // last, which no schema can say.
        let mut seen = std::collections::HashSet::new();
        for p in &props {
            if !seen.insert(p.name.clone()) {
                self.error(at, format!("duplicate serialized field name `{}`", p.name));
                ok = false;
            }
        }
        ok.then_some((props, secret))
    }

    /// The properties of an object schema, following a reference to one.
    fn object_properties(&self, l: &Lowered) -> Option<Vec<Property>> {
        match &l.schema {
            Schema::Object(props) => Some(props.clone()),
            Schema::Ref(name) => match self.defs.get(name) {
                Some(Schema::Object(props)) => Some(props.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// A field's type with its `#[config]` constraints applied, and a secret
    /// type made a secret field.
    fn lower_field_type(&mut self, scope: &Scope, field: &Field) -> Option<Lowered> {
        let file = scope.file;
        let ty_range = self.range(file, field.ty_range);
        let mut lowered = self.lower(scope, &field.ty, ty_range)?;

        if lowered.secret_type {
            let Some((name, name_range)) = field.config.secret.clone() else {
                self.error(
                    ty_range,
                    "secret field must specify the secret name: add `#[config(secret = \"Name\")]`",
                );
                return None;
            };
            let name_range = self.range(file, name_range);
            if !crate::secrets::is_secret_name(&name) {
                self.error(
                    name_range,
                    format!(
                        "invalid secret name '{name}': must be an identifier — a letter or \
                         underscore, then letters, digits and underscores"
                    ),
                );
                return None;
            }
            // The secret has the config's own scope.
            let secret_scope = match self.config_scope {
                ConfigScope::Service => SecretScope::Service,
                ConfigScope::Shared => SecretScope::Shared,
                ConfigScope::Global => SecretScope::Global,
            };
            if field.config.constrains() {
                self.error(
                    ty_range,
                    "a secret field cannot have constraints other than `secret`",
                );
                return None;
            }
            let secret = Schema::Secret {
                name: name.clone(),
                optional: lowered.secret_optional,
            };
            let site_optional =
                lowered.secret_optional || matches!(lowered.schema, Schema::Nullable(_));
            if !self
                .sites
                .iter()
                .any(|s| s.name == name && s.scope == secret_scope && s.optional == site_optional)
            {
                self.sites.push(SecretSite {
                    name,
                    scope: secret_scope,
                    optional: site_optional,
                    path: file.path(self.db).clone(),
                    range: name_range,
                });
            }
            lowered.schema = match lowered.schema {
                Schema::Nullable(_) => Schema::Nullable(Box::new(secret)),
                _ => secret,
            };
            lowered.secret = true;
            lowered.secret_type = false;
            return Some(lowered);
        }
        if let Some((_, r)) = &field.config.secret {
            let r = self.range(file, *r);
            self.error(
                r,
                "`#[config(secret = ...)]` can only be used on an `encore::secrets::Secret` field",
            );
            return None;
        }
        if field.config.constrains() {
            lowered.schema = self.constrain(file, lowered.schema, &field.config, ty_range)?;
        }
        Some(lowered)
    }

    /// Applies a field's `#[config]` constraints to its schema.
    fn constrain(
        &mut self,
        file: SourceFile,
        schema: Schema,
        c: &ConfigAttrs,
        at: SourceRange,
    ) -> Option<Schema> {
        let r = |l: &Self, range: super::types::Range| l.range(file, range);
        match schema {
            Schema::Nullable(inner) => Some(Schema::Nullable(Box::new(
                self.constrain(file, *inner, c, at)?,
            ))),
            Schema::Integer { min, max } => {
                self.only(file, c, &["min", "max"], "an integer")?;
                let mut lo = min;
                let mut hi = max;
                for (bound, is_min) in [(c.min, true), (c.max, false)] {
                    let Some((n, range)) = bound else { continue };
                    let range = r(self, range);
                    let Num::Int(n) = n else {
                        self.error(range, "integer bounds must be integers");
                        return None;
                    };
                    let (type_lo, type_hi) = (min.unwrap_or(i128::MIN), max.unwrap_or(i128::MAX));
                    if n < type_lo || n > type_hi {
                        self.error(
                            range,
                            format!("{n} is outside the range of the field's type ({type_lo} to {type_hi})"),
                        );
                        return None;
                    }
                    if is_min {
                        lo = Some(n);
                    } else {
                        hi = Some(n);
                    }
                }
                if let (Some(lo), Some(hi)) = (lo, hi)
                    && lo > hi
                {
                    self.error(at, format!("`min` ({lo}) is above `max` ({hi})"));
                    return None;
                }
                Some(Schema::Integer { min: lo, max: hi })
            }
            Schema::Number { min, max } => {
                self.only(file, c, &["min", "max"], "a number")?;
                let mut lo = min;
                let mut hi = max;
                for (bound, is_min) in [(c.min, true), (c.max, false)] {
                    let Some((n, range)) = bound else { continue };
                    let range = r(self, range);
                    let n = match n {
                        Num::Int(i) => i as f64,
                        Num::Float(f) => f,
                    };
                    let (type_lo, type_hi) = (
                        min.unwrap_or(f64::NEG_INFINITY),
                        max.unwrap_or(f64::INFINITY),
                    );
                    if n < type_lo || n > type_hi {
                        self.error(
                            range,
                            format!("{n:?} is outside the range of the field's type ({type_lo:?} to {type_hi:?})"),
                        );
                        return None;
                    }
                    if is_min {
                        lo = Some(n);
                    } else {
                        hi = Some(n);
                    }
                }
                if let (Some(lo), Some(hi)) = (lo, hi)
                    && lo > hi
                {
                    self.error(at, format!("`min` ({lo}) is above `max` ({hi})"));
                    return None;
                }
                Some(Schema::Number { min: lo, max: hi })
            }
            Schema::String {
                min_len,
                max_len,
                pattern,
                format: None,
            } => {
                self.only(file, c, &["min_len", "max_len", "pattern"], "a string")?;
                let lo = c.min_len.map(|(n, _)| n).or(min_len);
                let hi = c.max_len.map(|(n, _)| n).or(max_len);
                if let (Some(lo), Some(hi)) = (lo, hi)
                    && lo > hi
                {
                    self.error(at, format!("`min_len` ({lo}) is above `max_len` ({hi})"));
                    return None;
                }
                let pattern = match &c.pattern {
                    Some((p, range)) => {
                        if let Err(e) = regex::Regex::new(p) {
                            let range = r(self, *range);
                            self.error(range, format!("the pattern is not a valid regex: {e}"));
                            return None;
                        }
                        Some(p.clone())
                    }
                    None => pattern,
                };
                Some(Schema::String {
                    min_len: lo,
                    max_len: hi,
                    pattern,
                    format: None,
                })
            }
            Schema::Array {
                items,
                min_items,
                max_items,
                unique,
            } => {
                self.only(file, c, &["min_items", "max_items"], "a list")?;
                let lo = c.min_items.map(|(n, _)| n).or(min_items);
                let hi = c.max_items.map(|(n, _)| n).or(max_items);
                if let (Some(lo), Some(hi)) = (lo, hi)
                    && lo > hi
                {
                    self.error(
                        at,
                        format!("`min_items` ({lo}) is above `max_items` ({hi})"),
                    );
                    return None;
                }
                Some(Schema::Array {
                    items,
                    min_items: lo,
                    max_items: hi,
                    unique,
                })
            }
            _ => {
                self.error(
                    at,
                    "config constraints only apply to numbers (`min`, `max`), strings (`min_len`, \
                     `max_len`, `pattern`), and lists (`min_items`, `max_items`)",
                );
                None
            }
        }
    }

    /// Reports each constraint not in `allowed`, as not applying to `what`.
    fn only(
        &mut self,
        file: SourceFile,
        c: &ConfigAttrs,
        allowed: &[&str],
        what: &str,
    ) -> Option<()> {
        let present = [
            ("min", c.min.map(|x| x.1)),
            ("max", c.max.map(|x| x.1)),
            ("min_len", c.min_len.map(|x| x.1)),
            ("max_len", c.max_len.map(|x| x.1)),
            ("pattern", c.pattern.as_ref().map(|x| x.1)),
            ("min_items", c.min_items.map(|x| x.1)),
            ("max_items", c.max_items.map(|x| x.1)),
        ];
        let mut ok = true;
        for (name, range) in present {
            let Some(range) = range else { continue };
            if !allowed.contains(&name) {
                let range = self.range(file, range);
                self.error(range, format!("`{name}` does not apply to {what}"));
                ok = false;
            }
        }
        ok.then_some(())
    }

    #[allow(clippy::type_complexity)]
    fn lower_enum(
        &mut self,
        scope: &Scope,
        def: &TypeDef,
        variants: &[Variant],
        def_range: SourceRange,
    ) -> Option<((Schema, Option<Lowered>), bool)> {
        let file = scope.file;
        if def.serde.untagged {
            self.error(
                def_range,
                format!(
                    "`{}` is untagged, which cannot be represented unambiguously in a config \
                     schema; add a tag with `#[serde(tag = \"...\")]`",
                    def.name
                ),
            );
            return None;
        }
        if def.serde.content.is_some() && def.serde.tag.is_none() {
            self.error(def_range, "`serde(content)` requires `serde(tag)`");
            return None;
        }
        let mut units: Vec<Value> = Vec::new();
        let mut branches: Vec<Schema> = Vec::new();
        let mut ok = true;
        for v in variants {
            for p in &v.problems {
                let r = self.range(file, p.range);
                self.error(r, p.message.clone());
                ok = false;
            }
            if v.serde.skip {
                continue;
            }
            let v_range = self.range(file, v.range);
            let name = match &v.serde.rename {
                Some(n) => n.clone(),
                None => match apply_variant_rule(def.serde.rename_all.as_deref(), &v.name) {
                    Some(n) => n,
                    None => {
                        self.error(def_range, "unknown serde rename rule");
                        return None;
                    }
                },
            };
            let field_rule = v
                .serde
                .rename_all
                .as_deref()
                .or(def.serde.rename_all_fields.as_deref());
            // What the variant holds: nothing, one value, or fields; and
            // the field of it holding a secret, if one does.
            let (content, secret): (Option<Lowered>, Option<SourceRange>) = match &v.fields {
                Fields::Unit => (None, None),
                Fields::Tuple(items) if items.len() == 1 => {
                    match self.lower_field_type(scope, &items[0]) {
                        Some(l) => {
                            let secret = l.secret.then(|| self.range(file, items[0].range));
                            (Some(l), secret)
                        }
                        None => {
                            ok = false;
                            continue;
                        }
                    }
                }
                Fields::Tuple(_) => {
                    self.error(
                        v_range,
                        "only single-field tuple variants are supported; use named fields instead",
                    );
                    ok = false;
                    continue;
                }
                Fields::Named(items) => {
                    match self.lower_fields(scope, items, field_rule, false, v_range) {
                        Some((props, s)) => (Some(Lowered::plain(Schema::Object(props))), s),
                        None => {
                            ok = false;
                            continue;
                        }
                    }
                }
            };
            // A secret field has one path in the value, where the runtime puts
            // its placeholder; a variant's fields are there only when a value
            // picks it.
            if let Some(r) = secret {
                self.error(
                    r,
                    format!(
                        "a secret field cannot be inside an enum because its presence depends on the \
                         active variant; move it to a struct field alongside `{}`",
                        def.name
                    ),
                );
                ok = false;
                continue;
            }
            match (&def.serde.tag, &def.serde.content) {
                // Externally tagged: `"Name"`, or `{"Name": content}`.
                (None, _) => match content {
                    None => units.push(Value::String(name)),
                    Some(c) => branches.push(Schema::Object(vec![
                        Property::new(name, c.schema, true).description(v.doc.clone()),
                    ])),
                },
                // Adjacently tagged: `{"t": "Name", "c": content}`.
                (Some(tag), Some(content_key)) => {
                    let mut props = vec![Property::new(
                        tag.clone(),
                        Schema::Const(Value::String(name)),
                        true,
                    )];
                    if let Some(c) = content {
                        props.push(Property::new(content_key.clone(), c.schema, true));
                    }
                    branches.push(Schema::Object(props));
                }
                // Internally tagged: `{"t": "Name", ...fields}`.
                (Some(tag), None) => {
                    let mut props = vec![Property::new(
                        tag.clone(),
                        Schema::Const(Value::String(name)),
                        true,
                    )];
                    if let Some(c) = content {
                        match self.object_properties(&c) {
                            Some(fields) if !c.optional => {
                                if fields.iter().any(|f| &f.name == tag) {
                                    self.error(v_range, format!("variant field `{tag}` conflicts with the enum's tag name"));
                                    ok = false;
                                    continue;
                                }
                                props.extend(fields);
                            }
                            _ => {
                                self.error(
                                    v_range,
                                    "newtype variants in an internally tagged enum must wrap a struct",
                                );
                                ok = false;
                                continue;
                            }
                        }
                    }
                    branches.push(Schema::Object(props));
                }
            }
        }
        if !ok {
            return None;
        }
        if units.is_empty() && branches.is_empty() {
            self.error(
                def_range,
                format!("enum `{}` has no deserializable variants", def.name),
            );
            return None;
        }
        let schema = if branches.is_empty() {
            if units.len() == 1 {
                Schema::Const(units.remove(0))
            } else {
                Schema::Enum(units)
            }
        } else {
            let mut all = Vec::new();
            match units.len() {
                0 => {}
                1 => all.push(Schema::Const(units.remove(0))),
                _ => all.push(Schema::Enum(units)),
            }
            all.extend(branches);
            if all.len() == 1 {
                all.remove(0)
            } else {
                Schema::OneOf(all)
            }
        };
        Some(((schema, None), false))
    }
}

/// A primitive or prelude type, by its bare name.
fn primitive(name: &str) -> Option<Known> {
    Some(match name {
        "bool" => Known::Bool,
        "i8" => Known::Int(i8::MIN as i128, i8::MAX as i128),
        "i16" => Known::Int(i16::MIN as i128, i16::MAX as i128),
        "i32" => Known::Int(i32::MIN as i128, i32::MAX as i128),
        "i64" | "isize" => Known::Int(i64::MIN as i128, i64::MAX as i128),
        "u8" => Known::Int(0, u8::MAX as i128),
        "u16" => Known::Int(0, u16::MAX as i128),
        "u32" => Known::Int(0, u32::MAX as i128),
        "u64" | "usize" => Known::Int(0, u64::MAX as i128),
        "i128" | "u128" => Known::WideInt,
        "f32" => Known::Float32,
        "f64" => Known::Float64,
        "char" => Known::Char,
        "str" => Known::Str,
        "String" => Known::String,
        "Option" => Known::Option,
        "Vec" => Known::Vec,
        "Box" => Known::Transparent,
        _ => return None,
    })
}

/// A type outside the app, by its full path.
fn known_path(path: &str) -> Option<Known> {
    let path = path
        .strip_prefix("core::")
        .or_else(|| path.strip_prefix("alloc::"))
        .map(|rest| format!("std::{rest}"))
        .unwrap_or_else(|| path.to_string());
    Some(match path.as_str() {
        "std::string::String" => Known::String,
        "std::vec::Vec"
        | "std::collections::VecDeque"
        | "std::collections::vec_deque::VecDeque" => Known::Vec,
        "std::option::Option" => Known::Option,
        "std::boxed::Box" | "std::sync::Arc" | "std::rc::Rc" | "std::borrow::Cow" => {
            Known::Transparent
        }
        "std::collections::HashSet"
        | "std::collections::hash_set::HashSet"
        | "std::collections::BTreeSet"
        | "std::collections::btree_set::BTreeSet" => Known::Set,
        "std::collections::HashMap"
        | "std::collections::hash_map::HashMap"
        | "std::collections::BTreeMap"
        | "std::collections::btree_map::BTreeMap" => Known::Map,
        "std::path::PathBuf" => Known::PathBuf,
        "std::time::Duration" => Known::StdDuration,
        "serde_json::Value" => Known::JsonValue,
        "serde_json::Map" => Known::JsonMap,
        "encore::config::Duration" => Known::Duration,
        "encore::secrets::Secret" => Known::Secret,
        "encore::secrets::OptionalSecret" => Known::OptionalSecret,
        p if p.starts_with("std::primitive::") => primitive(&p["std::primitive::".len()..])?,
        _ => return None,
    })
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .split('_')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

/// serde's `rename_all` applied to a field (written in snake_case), exactly as
/// serde_derive's `RenameRule::apply_to_field` does. `None` for no rule;
/// `None` overall for a rule serde does not have.
pub(crate) fn apply_field_rule(rule: Option<&str>, field: &str) -> Option<String> {
    let Some(rule) = rule else {
        return Some(field.to_string());
    };
    let pascal = || {
        let mut out = String::new();
        let mut capitalize = true;
        for ch in field.chars() {
            if ch == '_' {
                capitalize = true;
            } else if capitalize {
                out.push(ch.to_ascii_uppercase());
                capitalize = false;
            } else {
                out.push(ch);
            }
        }
        out
    };
    Some(match rule {
        "lowercase" | "snake_case" => field.to_string(),
        "UPPERCASE" | "SCREAMING_SNAKE_CASE" => field.to_ascii_uppercase(),
        "PascalCase" => pascal(),
        "camelCase" => {
            let p = pascal();
            match p.chars().next() {
                Some(first) => first.to_ascii_lowercase().to_string() + &p[first.len_utf8()..],
                None => p,
            }
        }
        "kebab-case" => field.replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => field.to_ascii_uppercase().replace('_', "-"),
        _ => return None,
    })
}

/// serde's `rename_all` applied to a variant (written in PascalCase), exactly
/// as serde_derive's `RenameRule::apply_to_variant` does.
pub(crate) fn apply_variant_rule(rule: Option<&str>, variant: &str) -> Option<String> {
    let Some(rule) = rule else {
        return Some(variant.to_string());
    };
    let snake = || {
        let mut out = String::new();
        for (i, ch) in variant.char_indices() {
            if i > 0 && ch.is_uppercase() {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        }
        out
    };
    Some(match rule {
        "PascalCase" => variant.to_string(),
        "lowercase" => variant.to_ascii_lowercase(),
        "UPPERCASE" => variant.to_ascii_uppercase(),
        "camelCase" => match variant.chars().next() {
            Some(first) => first.to_ascii_lowercase().to_string() + &variant[first.len_utf8()..],
            None => String::new(),
        },
        "snake_case" => snake(),
        "SCREAMING_SNAKE_CASE" => snake().to_ascii_uppercase(),
        "kebab-case" => snake().replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => snake().to_ascii_uppercase().replace('_', "-"),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_rules_match_serde() {
        let field = |r, f| apply_field_rule(Some(r), f).unwrap();
        assert_eq!(field("camelCase", "max_items"), "maxItems");
        assert_eq!(field("PascalCase", "max_items"), "MaxItems");
        assert_eq!(field("SCREAMING_SNAKE_CASE", "max_items"), "MAX_ITEMS");
        assert_eq!(field("kebab-case", "max_items"), "max-items");
        assert_eq!(field("SCREAMING-KEBAB-CASE", "max_items"), "MAX-ITEMS");
        assert_eq!(field("lowercase", "max_items"), "max_items");
        assert_eq!(field("UPPERCASE", "max_items"), "MAX_ITEMS");
        let variant = |r, v| apply_variant_rule(Some(r), v).unwrap();
        assert_eq!(variant("snake_case", "VeryTasty"), "very_tasty");
        assert_eq!(variant("camelCase", "VeryTasty"), "veryTasty");
        assert_eq!(variant("kebab-case", "VeryTasty"), "very-tasty");
        assert_eq!(variant("SCREAMING_SNAKE_CASE", "VeryTasty"), "VERY_TASTY");
        assert_eq!(variant("SCREAMING-KEBAB-CASE", "VeryTasty"), "VERY-TASTY");
        assert_eq!(variant("lowercase", "VeryTasty"), "verytasty");
        assert_eq!(variant("UPPERCASE", "VeryTasty"), "VERYTASTY");
        assert_eq!(apply_field_rule(Some("Title Case"), "x"), None);
    }
}
