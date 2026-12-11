//! A Go config's schema, derived from the type it is declared with (see
//! [`crate::config`]).
//!
//! `var checkout = config.New[Checkout]("checkout")` names `Checkout`; this
//! finds the type argument again in the declaration, resolves it through the
//! Go type layer (`encore_gotypes`), and lowers it, and every type it holds,
//! to an [`encore_appconfig::schema::Document`].
//!
//! The schema must say exactly what `encoding/json/v2` accepts, since a value
//! that passes it is handed to its `Unmarshal`, with the default options. So
//! a struct's fields are found as it finds them (`encore_goapi`'s
//! [`struct_fields`]): names from tags or Go names, matched case-sensitively;
//! `-`; embedded structs promoted. What it refuses — `time.Duration`, which
//! has no default representation, an embedded non-struct without a name, a
//! malformed tag, two fields of one name in a struct, a struct with no
//! exported fields — is refused here too, and so is a type it decodes in a
//! way the schema cannot state: its own `UnmarshalJSON`, `[]byte` as base64,
//! integer map keys, a `,string` number, an embedded map taking the other
//! members. Each with a diagnostic at the field (`ENC0040`).
//!
//! Two places the schema is deliberately stricter than the decoder, which
//! takes a missing field as its zero value: a field is required unless it is
//! a pointer, `omitzero` or `omitempty`, or tagged `config:"optional"`; and an
//! object takes no field its type doesn't have.
//!
//! Field constraints are in a `config` struct tag: `min=`, `max=`,
//! `min_len=`, `max_len=`, `min_items=`, `max_items=`, `optional`, a secret
//! field's `secret=`, and `pattern=`, which must come last since it takes the
//! rest of the tag. A secret field reads the secret of the config's own scope
//! — the declaring service's for a service's config, the app's for one
//! declared with `config.Shared` or `config.Global` — which code declares as
//! usual.
//!
//! A Request Context field's value is JSON read and written with
//! `encoding/json/v2` too, so its schema is derived the same way
//! ([`go_context_field_schema`]), but for secrets: a field holds no secret
//! field, since its value travels with the request.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use encore_appconfig::schema::{Document, Property, Schema, StringFormat};
use encore_goapi::schema::{JsonField, struct_fields};
use encore_goparser::flat::{Ast, CommentGroupId, Decl, Expr, ExprId, Spec, StructType};
use encore_gotypes::{Basic, Def, Ty, TyCtx, TyKind};
use salsa::Accumulator;

use crate::config::{ConfigLowering, SecretSite};
use crate::db::Db;
use crate::go::queries::go_file_context;
use crate::ir::{ConfigScope, Diagnostic, ErrorCode, Resource, SecretScope, SourceRange};
use crate::queries::{Diag, Item, ParsedModule, SourceFile, Workspace, files_by_id, parse};

mod pubsub;

/// A topic's marked Go JSON wire schema, or `None` to withhold it.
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

/// The SDK's config package, whose `Duration` is a well-known type.
const CONFIG_PKG: &str = "sdk.encore.dev/v2/config";
/// The SDK's secrets package, whose `Secret[T]` is a secret field's type.
const SECRETS_PKG: &str = "sdk.encore.dev/v2/secrets";

/// Why a context field's type holds no secret: a config's secret field is
/// read from the secret when the config is, but a context field's value is
/// whatever the code setting it holds, and it travels in request headers.
const SECRET_IN_CONTEXT_FIELD: &str = "a context field cannot read a secret: its value travels \
    with the request, so a secret in it would be sent to every service the request reaches";

/// Lowers the type of the config `item`, declared in `file`. Reports what it
/// cannot describe.
#[salsa::tracked(returns(ref))]
pub fn go_config_lowering<'db>(
    db: &'db dyn Db,
    ws: Workspace,
    file: SourceFile,
    item: Item<'db>,
) -> ConfigLowering {
    let Resource::Config(config) = item.data(db) else {
        return ConfigLowering::default();
    };
    let Some(bind) = item.bind_name(db).as_deref() else {
        return ConfigLowering::default();
    };
    lower_bound_type(
        db,
        ws,
        file,
        bind,
        Purpose::Config(config.scope),
        item.doc(db).clone(),
    )
}

/// The schema of the type a Request Context field Bind is declared with —
/// `T` in `var User = reqctx.NewField[T]("user", …)` or
/// `reqctx.Named[T]("user")` — bound to the package-level variable `bind` in
/// `file`. `None` when the type cannot be described, which is reported here.
///
/// A field's value is JSON, encoded and decoded with `encoding/json/v2` as a
/// config's is, so its schema is derived by the same rules. A `Named` Bind's
/// is what its type is checked against the declaration's by.
#[salsa::tracked(returns(ref))]
pub fn go_context_field_schema(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: String,
) -> Option<String> {
    lower_bound_type(db, ws, file, &bind, Purpose::ContextField, None)
        .schema
        .json_schema
        .clone()
}

/// What a type is lowered for: the value of a config of a scope, or of a
/// Request Context field. The rules are the same, as both are read with
/// `encoding/json/v2`; what differs is what a secret field means and how the
/// diagnostics name the value.
#[derive(Clone, Copy)]
enum Purpose {
    Config(ConfigScope),
    ContextField,
}

/// Lowers the type argument of the constructor bound to `bind` in `file`,
/// for `purpose`, with `description` as the schema's. Reports what it cannot
/// describe, into the calling query.
fn lower_bound_type(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: &str,
    purpose: Purpose,
    description: Option<String>,
) -> ConfigLowering {
    let Some((ty, at)) = bound_type(db, ws, file, bind) else {
        return ConfigLowering::default();
    };

    let mut l = Lowerer {
        db,
        ws,
        purpose,
        defs: BTreeMap::new(),
        keys: HashMap::new(),
        names: HashMap::new(),
        docs: HashMap::new(),
        structs: HashMap::new(),
        expanding: HashMap::new(),
        depth: 0,
        too_deep: false,
        sites: Vec::new(),
        diagnostics: Vec::new(),
    };
    let root = l.lower(ty, at, false);
    for d in &l.diagnostics {
        Diag(d.clone()).accumulate(db);
    }
    let Some(root) = root else {
        return ConfigLowering::default();
    };
    if !l.diagnostics.is_empty() {
        return ConfigLowering::default();
    }
    // A context field's value may be a pointer, `null` when nil; a config's
    // value is always there.
    if root.optional && matches!(purpose, Purpose::Config(_)) {
        Diag(Diagnostic::error(
            ErrorCode::UnsupportedConfigType,
            "a config value cannot be a pointer: declare it with the pointed-to type directly",
            Some(at),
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
        description: description.or(root_doc),
    };
    inline_root(&mut doc);
    if crate::config::refuse_secrets_in_collections(db, &doc, at) {
        return ConfigLowering::default();
    }
    if crate::config::refuse_recursive_secrets(db, &doc, |_| None, at) {
        return ConfigLowering::default();
    }
    ConfigLowering {
        schema: crate::config::lowered(&doc),
        secret_sites: l.sites,
    }
}

/// Resolves the explicit type argument of a bound SDK constructor.
fn bound_type<'db>(
    db: &'db dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: &str,
) -> Option<(Ty<'db>, SourceRange)> {
    let ParsedModule::Go(module) = parse(db, file)? else {
        return None;
    };
    let (pkg, gf) = go_file_context(db, ws).context_of(file.file_id(db))?;
    let ast = &*module.file;
    let arg = type_argument(ast, bind)?;
    let at = module.range(ast.expr_pos(arg), ast.expr_end(arg));
    let ty = encore_gotypes::lower_type_expr_in(
        db,
        TyCtx {
            pkg,
            file: gf,
            iota: 0,
        },
        &[],
        &encore_gotypes::lower_go_type_expr(ast, arg),
    );
    Some((ty, at))
}

/// The type argument of the constructor call bound to the package-level
/// variable `bind`: `Checkout` in `var c = config.New[Checkout]("c")`, `User`
/// in `var u = reqctx.Named[User]("user")`.
fn type_argument(ast: &Ast, bind: &str) -> Option<ExprId> {
    for &decl in ast.list(ast.file.decls) {
        let Decl::Gen(gen_decl) = ast.decl(decl) else {
            continue;
        };
        for &spec in ast.list(gen_decl.specs) {
            let Spec::Value(value) = ast.spec(spec) else {
                continue;
            };
            let Some(i) = ast
                .list(value.names)
                .iter()
                .position(|n| ast.str(n.name) == bind)
            else {
                continue;
            };
            let Some(Expr::Call(call)) = ast.list(value.values).get(i).map(|&v| ast.expr(v)) else {
                return None;
            };
            return match ast.expr(call.fun) {
                Expr::Index(index) => Some(index.index),
                Expr::IndexList(list) if list.indices.len() == 1 => {
                    ast.list(list.indices).first().copied()
                }
                _ => None,
            };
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
    let referenced = doc
        .defs
        .iter()
        .filter(|(n, _)| **n != name)
        .any(|(_, s)| refers_to(s, &name))
        || doc.defs.get(&name).is_some_and(|s| refers_to(s, &name));
    if referenced {
        return;
    }
    if let Some(schema) = doc.defs.remove(&name) {
        doc.root = schema;
    }
}

fn refers_to(schema: &Schema, name: &str) -> bool {
    match schema {
        Schema::Ref(n) => n == name,
        Schema::Array { items, .. } => refers_to(items, name),
        Schema::Map { values } => refers_to(values, name),
        Schema::Nullable(inner) => refers_to(inner, name),
        Schema::Object(props) => props.iter().any(|p| refers_to(&p.schema, name)),
        Schema::OneOf(branches) => branches.iter().any(|b| refers_to(b, name)),
        _ => false,
    }
}

/// How deep types may nest before the lowering gives up: a generic type that
/// holds itself with other arguments (`Next *Node[[]T]`) never ends.
const MAX_DEPTH: u32 = 64;

/// A type lowered: its schema, and whether a value may leave it out.
struct Lowered {
    schema: Schema,
    optional: bool,
}

/// A struct type's fields as its declaration writes them: each Go field's
/// range and doc comment, and the declaring file's path.
#[derive(Default, Clone)]
struct StructAst {
    fields: HashMap<String, (SourceRange, Option<String>)>,
    /// Each field whose type is written as a package's type (`time.Duration`,
    /// or a pointer to one), with that package's import path and the name:
    /// what a type the type layer could not resolve was.
    qualified: HashMap<String, (String, String)>,
    path: String,
}

struct Lowerer<'db> {
    db: &'db dyn Db,
    ws: Workspace,
    purpose: Purpose,
    defs: BTreeMap<String, Schema>,
    /// Each named type given a definition so far, by identity, and the
    /// `$defs` name it got: every struct, and a type that holds itself.
    keys: HashMap<Ty<'db>, String>,
    /// The `$defs` names taken, with the type that took each.
    names: HashMap<String, Ty<'db>>,
    docs: HashMap<String, Option<String>>,
    structs: HashMap<Def<'db>, StructAst>,
    /// The named non-struct types being lowered, each with the `$defs` name
    /// it got if it was met again inside itself.
    expanding: HashMap<Ty<'db>, Option<String>>,
    depth: u32,
    /// Whether the lowering went past [`MAX_DEPTH`].
    too_deep: bool,
    sites: Vec<SecretSite>,
    diagnostics: Vec<Diagnostic>,
}

impl<'db> Lowerer<'db> {
    /// How a diagnostic says a type cannot be part of the value: "can't be
    /// {this}".
    fn part(&self) -> &'static str {
        match self.purpose {
            Purpose::Config(_) => "a config field",
            Purpose::ContextField => "in a context field",
        }
    }

    /// What the value is, for a diagnostic: "a map in {this}".
    fn value(&self) -> &'static str {
        match self.purpose {
            Purpose::Config(_) => "a config",
            Purpose::ContextField => "a context field",
        }
    }

    /// Reports `message` at `at`, once: a struct embedded in two places
    /// is resolved in each.
    fn error(&mut self, at: SourceRange, message: impl Into<String>) {
        let message = message.into();
        if self
            .diagnostics
            .iter()
            .any(|d| d.range == Some(at) && d.message == message)
        {
            return;
        }
        self.diagnostics.push(Diagnostic::error(
            ErrorCode::UnsupportedConfigType,
            message,
            Some(at),
        ));
    }

    /// Lowers `ty`, reporting at `at`. `in_collection` says whether it is an
    /// element of a slice or map, where a secret field can't be.
    fn lower(&mut self, ty: Ty<'db>, at: SourceRange, in_collection: bool) -> Option<Lowered> {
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
            self.lower_inner(ty, at, in_collection)
        };
        self.depth -= 1;
        out
    }

    /// Refuses the element of a slice or map when it holds a secret field,
    /// through a struct or a definition too: every element would read the
    /// same secret, at a path the metadata can't name.
    fn no_secret_in(&mut self, elem: &Schema, at: SourceRange) -> Option<()> {
        if elem.holds_secret(&self.defs) {
            self.error(
                at,
                "a secret field can't be inside a slice or map: every element would read the \
                 same secret",
            );
            return None;
        }
        Some(())
    }

    fn lower_inner(
        &mut self,
        ty: Ty<'db>,
        at: SourceRange,
        in_collection: bool,
    ) -> Option<Lowered> {
        let db = self.db;
        let required = |schema| {
            Some(Lowered {
                schema,
                optional: false,
            })
        };
        match ty.kind(db) {
            TyKind::Basic(basic) => match basic {
                Basic::Bool => required(Schema::Bool),
                Basic::String => required(Schema::string()),
                // `encoding/json/v2` refuses a number a float32 can't hold.
                Basic::Float32 => required(Schema::Number {
                    min: Some(-(f32::MAX as f64)),
                    max: Some(f32::MAX as f64),
                }),
                Basic::Float64 => required(Schema::number()),
                Basic::Any => required(Schema::Any),
                b => match int_bounds(b) {
                    Some((min, max)) => required(Schema::Integer {
                        min: Some(min),
                        max: Some(max),
                    }),
                    None => {
                        self.error(at, format!("a {} can't be {}", basic_name(b), self.part()));
                        None
                    }
                },
            },
            TyKind::Pointer(inner) => {
                let lowered = self.lower(inner, at, in_collection)?;
                if lowered.optional {
                    self.error(
                        at,
                        format!("a pointer to a pointer can't be {}", self.part()),
                    );
                    return None;
                }
                Some(Lowered {
                    schema: Schema::Nullable(Box::new(lowered.schema)),
                    optional: true,
                })
            }
            TyKind::Slice(elem) => {
                if matches!(elem.kind(db), TyKind::Basic(Basic::Uint8)) {
                    self.error(
                        at,
                        "[]byte is decoded from JSON as base64 and cannot be validated by a config \
                     schema; use a string instead",
                    );
                    return None;
                }
                let items = self.lower(elem, at, true)?;
                self.no_secret_in(&items.schema, at)?;
                required(Schema::array(items.schema))
            }
            TyKind::Array { .. } => {
                self.error(
                    at,
                    format!(
                        "an array of fixed length can't be {}: use a slice",
                        self.part()
                    ),
                );
                None
            }
            TyKind::Map { key, value } => {
                if !self.is_string_kind(key) {
                    self.error(
                        at,
                        format!("a map in {} must have string keys", self.value()),
                    );
                    return None;
                }
                let values = self.lower(value, at, true)?;
                self.no_secret_in(&values.schema, at)?;
                required(Schema::Map {
                    values: Box::new(values.schema),
                })
            }
            TyKind::Struct(_) => {
                let schema = self.lower_struct(ty, at)?;
                required(schema)
            }
            TyKind::Interface(iface) if iface.methods.is_empty() && iface.embeds.is_empty() => {
                required(Schema::Any)
            }
            TyKind::Named { def, args } => self.lower_named(ty, def, args, at, in_collection),
            TyKind::Interface(_) => {
                self.error(
                    at,
                    format!("an interface with methods can't be {}", self.part()),
                );
                None
            }
            TyKind::Chan(_) | TyKind::Signature(_) => {
                self.error(
                    at,
                    format!("a channel or function can't be {}", self.part()),
                );
                None
            }
            TyKind::Param { name, .. } => {
                self.error(at, format!("the type parameter {name} is not known here"));
                None
            }
            TyKind::Invalid(_) => {
                self.error(at, "Encore could not resolve this type");
                None
            }
        }
    }

    /// Whether `ty`'s underlying type is a string: what `encoding/json/v2`
    /// takes as a map key without a method of the type's own.
    fn is_string_kind(&self, ty: Ty<'db>) -> bool {
        let under = encore_gotypes::underlying(self.db, ty);
        matches!(under.kind(self.db), TyKind::Basic(Basic::String)) && !self.unmarshals_itself(ty)
    }

    /// Whether `ty` (or a pointer to it) decodes itself: implements one of
    /// the interfaces `encoding/json/v2`'s `Unmarshal` calls, `UnmarshalerFrom`
    /// (`UnmarshalJSONFrom(*jsontext.Decoder) error`), `Unmarshaler` or
    /// `encoding.TextUnmarshaler` (`UnmarshalJSON` and `UnmarshalText`, both
    /// `func([]byte) error`). A method of one of those names with another
    /// signature is just a method.
    fn unmarshals_itself(&self, ty: Ty<'db>) -> bool {
        let db = self.db;
        let pointer = Ty::new(db, TyKind::Pointer(ty));
        [ty, pointer].into_iter().any(|t| {
            encore_gotypes::method_set(db, t)
                .iter()
                .any(|m| match &*m.name {
                    "UnmarshalJSON" | "UnmarshalText" => self.returns_error_taking(m.sig, |p| {
                        matches!(p.kind(db), TyKind::Slice(elem)
                        if matches!(self.unalias(elem).kind(db), TyKind::Basic(Basic::Uint8)))
                    }),
                    "UnmarshalJSONFrom" => self.returns_error_taking(
                        m.sig,
                        |p| matches!(p.kind(db), TyKind::Pointer(t) if self.is_decoder(t)),
                    ),
                    _ => false,
                })
        })
    }

    /// Whether `ty` is `jsontext.Decoder`, or a type the type layer could
    /// not resolve, which may be it.
    fn is_decoder(&self, ty: Ty<'db>) -> bool {
        let db = self.db;
        match self.unalias(ty).kind(db) {
            TyKind::Named { def, .. } => {
                &**def.package(db).import_path(db) == "encoding/json/jsontext"
                    && &*def.key(db).name == "Decoder"
            }
            TyKind::Invalid(_) => true,
            _ => false,
        }
    }

    /// Whether `sig` is `func(P) error`, of a `P` that `param` accepts.
    fn returns_error_taking(&self, sig: Ty<'db>, param: impl Fn(Ty<'db>) -> bool) -> bool {
        let db = self.db;
        let TyKind::Signature(sig) = sig.kind(db) else {
            return false;
        };
        let [p] = sig.params.as_slice() else {
            return false;
        };
        let [result] = sig.results.as_slice() else {
            return false;
        };
        !sig.variadic
            && param(self.unalias(*p))
            && matches!(self.unalias(*result).kind(db), TyKind::Basic(Basic::Error))
    }

    /// `ty`, an alias followed to the type it stands for, as identity
    /// compares types.
    fn unalias(&self, mut ty: Ty<'db>) -> Ty<'db> {
        let db = self.db;
        // An alias cycle is a type error Go reports; this just stops.
        for _ in 0..MAX_DEPTH {
            let TyKind::Named { def, args } = ty.kind(db) else {
                break;
            };
            let encore_gotypes::items::DeclSyntax::Type(t) = &**def.syntax(db) else {
                break;
            };
            if !t.is_alias {
                break;
            }
            let params: Vec<Arc<str>> = t.type_params.iter().map(|p| p.name.clone()).collect();
            let rhs = encore_gotypes::ty::lower_type_expr(db, def, &params, &t.rhs);
            ty = encore_gotypes::substitute(db, rhs, &args);
        }
        ty
    }

    fn lower_named(
        &mut self,
        ty: Ty<'db>,
        def: Def<'db>,
        args: Vec<Ty<'db>>,
        at: SourceRange,
        in_collection: bool,
    ) -> Option<Lowered> {
        let db = self.db;
        let path = def.package(db).import_path(db).to_string();
        let name = def.key(db).name.to_string();
        let required = |schema| {
            Some(Lowered {
                schema,
                optional: false,
            })
        };
        if let Some(lowered) = self.well_known(&path, &name, at, in_collection) {
            return lowered;
        }
        if !self.in_app(&path) {
            self.error(
                at,
                format!(
                    "cannot inspect `{path}.{name}` because it is defined in an external \
                     dependency; declare a local type instead"
                ),
            );
            return None;
        }
        if self.unmarshals_itself(ty) {
            self.error(
                at,
                format!(
                    "{name} decodes itself (UnmarshalJSONFrom, UnmarshalJSON or UnmarshalText), \
                     so Encore can't know what values it accepts"
                ),
            );
            return None;
        }
        let under = encore_gotypes::underlying(db, ty);
        match under.kind(db) {
            TyKind::Struct(_) => {
                if let Some(key) = self.keys.get(&ty) {
                    return required(Schema::Ref(key.clone()));
                }
                let key = self.def_name(ty, def, &args);
                self.keys.insert(ty, key.clone());
                self.docs
                    .insert(key.clone(), def.doc(db).as_deref().map(doc_text));
                let schema = self.lower_struct(ty, at)?;
                self.defs.insert(key.clone(), schema);
                required(Schema::Ref(key))
            }
            // A defined type over a basic, slice or map reads as it, with no
            // definition, unless it holds itself (`type Tree map[string]Tree`):
            // then the inner use refers to its definition.
            _ => {
                if let Some(key) = self.keys.get(&ty) {
                    return required(Schema::Ref(key.clone()));
                }
                if let Some(key) = self.expanding.get(&ty) {
                    let key = match key {
                        Some(key) => key.clone(),
                        None => {
                            let key = self.def_name(ty, def, &args);
                            self.expanding.insert(ty, Some(key.clone()));
                            key
                        }
                    };
                    return required(Schema::Ref(key));
                }
                self.expanding.insert(ty, None);
                let lowered = self.lower(under, at, in_collection);
                let key = self.expanding.remove(&ty).flatten();
                let lowered = lowered?;
                let Some(key) = key else {
                    return Some(lowered);
                };
                self.keys.insert(ty, key.clone());
                self.docs
                    .insert(key.clone(), def.doc(db).as_deref().map(doc_text));
                self.defs.insert(key.clone(), lowered.schema);
                Some(Lowered {
                    schema: Schema::Ref(key),
                    optional: lowered.optional,
                })
            }
        }
    }

    /// The types the SDK and the standard library hold that are not lowered
    /// by their structure: a well-known type's schema, or the reason it is
    /// refused. `None` for any other type.
    fn well_known(
        &mut self,
        path: &str,
        name: &str,
        at: SourceRange,
        in_collection: bool,
    ) -> Option<Option<Lowered>> {
        let required = |schema| {
            Some(Lowered {
                schema,
                optional: false,
            })
        };
        match (path, name) {
            (CONFIG_PKG, "Duration") => Some(required(Schema::String {
                min_len: None,
                max_len: None,
                pattern: None,
                format: Some(StringFormat::Duration),
            })),
            (SECRETS_PKG, "Secret" | "OptionalSecret")
                if matches!(self.purpose, Purpose::ContextField) =>
            {
                self.error(at, SECRET_IN_CONTEXT_FIELD);
                Some(None)
            }
            (SECRETS_PKG, "Secret" | "OptionalSecret") => {
                if in_collection {
                    self.error(
                        at,
                        "a secret field can't be inside a slice or map: every element would read \
                         the same secret",
                    );
                } else {
                    self.error(
                        at,
                        "secret field must specify which secret it reads: add a \
                         `config:\"secret=Name\"` tag",
                    );
                }
                Some(None)
            }
            ("time", "Duration") => {
                self.error(
                    at,
                    "a time.Duration has no representation in encoding/json/v2: use \
                     config.Duration, which reads \"30s\" or \"1h30m\"",
                );
                Some(None)
            }
            ("time", "Time") => {
                self.error(
                    at,
                    format!("a time.Time can't be {} yet: use a string", self.part()),
                );
                Some(None)
            }
            // `json.RawMessage` is an alias of `jsontext.Value`.
            ("encoding/json", "RawMessage") | ("encoding/json/jsontext", "Value") => {
                Some(required(Schema::Any))
            }
            ("encoding/json", "Number") => {
                self.error(
                    at,
                    format!(
                        "a json.Number can't be {}: use a float64 or an int",
                        self.part()
                    ),
                );
                Some(None)
            }
            _ => None,
        }
    }

    /// Whether the package at `path` is the app's own: a type from anywhere
    /// else is a dependency's, whose decoding Encore does not model. As the
    /// type layer decides it, so a dependency whose module path is longer
    /// than an app module's is not the app's.
    fn in_app(&self, path: &str) -> bool {
        self.ws
            .go(self.db)
            .is_some_and(|gws| encore_gotypes::is_app_import(self.db, gws, path))
    }

    /// The `$defs` name of a named type: its own, qualified by its package
    /// when another type took it, with its type arguments.
    fn def_name(&mut self, ty: Ty<'db>, def: Def<'db>, args: &[Ty<'db>]) -> String {
        let db = self.db;
        let mut name = def.key(db).name.to_string();
        if !args.is_empty() {
            let args: Vec<String> = args.iter().map(|a| self.display(*a)).collect();
            name = format!("{name}[{}]", args.join(","));
        }
        if self.names.get(&name).is_some_and(|other| *other != ty) {
            name = format!("{}.{name}", def.package(db).name(db));
        }
        let mut unique = name.clone();
        let mut n = 2;
        while self.names.get(&unique).is_some_and(|other| *other != ty) {
            unique = format!("{name}{n}");
            n += 1;
        }
        self.names.insert(unique.clone(), ty);
        unique
    }

    fn display(&self, ty: Ty<'db>) -> String {
        let db = self.db;
        match ty.kind(db) {
            TyKind::Basic(b) => basic_name(b).to_string(),
            TyKind::Named { def, .. } => def.key(db).name.to_string(),
            TyKind::Pointer(t) => format!("*{}", self.display(t)),
            TyKind::Slice(t) => format!("[]{}", self.display(t)),
            TyKind::Map { key, value } => {
                format!("map[{}]{}", self.display(key), self.display(value))
            }
            _ => "?".to_string(),
        }
    }

    /// A struct type's object schema: its JSON fields, each with its tag's
    /// constraints. What can't be described is reported at its field.
    fn lower_struct(&mut self, ty: Ty<'db>, at: SourceRange) -> Option<Schema> {
        let db = self.db;
        let found = struct_fields(db, ty, |_| false);
        let mut ok = true;
        for p in &found.problems {
            let range = match &p.field {
                Some(name) => self.field_site(def_of(db, p.owner), name, at).0,
                None => at,
            };
            self.error(range, p.message.clone());
            ok = false;
        }
        for e in &found.embedded {
            let inner = match e.ty.kind(db) {
                TyKind::Pointer(t) => t,
                _ => e.ty,
            };
            let message = if !matches!(
                encore_gotypes::underlying(db, inner).kind(db),
                TyKind::Struct(_)
            ) {
                "embedded maps and jsontext.Value capture unknown fields and cannot be \
                 described in a config schema; declare explicit fields instead"
            } else if tag_quoted(e.tag.as_deref(), "config").is_some() {
                "config tags cannot be placed on an embedded struct; put the `config` tags on \
                 its fields instead"
            } else {
                continue;
            };
            let (range, _) = self.field_site(def_of(db, e.owner), &e.go_name, at);
            self.error(range, message);
            ok = false;
        }
        let mut props = Vec::new();
        for field in &found.fields {
            let owner = def_of(db, field.owner);
            let (range, doc) = self.field_site(owner, &field.go_name, at);
            if field.json.string {
                self.error(
                    range,
                    "the `,string` JSON tag option is not supported in config types because schema \
                     validation cannot check string-encoded numbers; remove the option",
                );
                ok = false;
                continue;
            }
            match self.lower_field(field, owner, range) {
                Some(property) => props.push(property.description(doc)),
                None => ok = false,
            }
        }
        ok.then_some(Schema::Object(props))
    }

    /// A field declared by `owner`, if its declaration is known.
    fn lower_field(
        &mut self,
        field: &JsonField<'db>,
        owner: Option<Def<'db>>,
        at: SourceRange,
    ) -> Option<Property> {
        let tag = match ConfigTag::parse(field.tag.as_deref()) {
            Ok(tag) => tag,
            Err(message) => {
                self.error(at, message);
                return None;
            }
        };
        if let Some(secret) = &tag.secret {
            return self.secret_field(field, owner, secret, &tag, at);
        }
        let lowered = match self.unresolved_well_known(field, owner, at) {
            Some(lowered) => lowered?,
            None => self.lower(field.ty, at, false)?,
        };
        let schema = if tag.constrains() {
            self.constrain(lowered.schema, &tag, at)?
        } else {
            lowered.schema
        };
        let optional =
            lowered.optional || field.json.omit_zero || field.json.omit_empty || tag.optional;
        Some(Property::new(field.json_name.clone(), schema, !optional))
    }

    /// A field whose type the type layer could not resolve, which its
    /// declaration writes as a well-known type: the standard library's, which
    /// a workspace may not have loaded.
    fn unresolved_well_known(
        &mut self,
        field: &JsonField<'db>,
        owner: Option<Def<'db>>,
        at: SourceRange,
    ) -> Option<Option<Lowered>> {
        let db = self.db;
        let (inner, pointer) = match field.ty.kind(db) {
            TyKind::Pointer(t) => (t, true),
            _ => (field.ty, false),
        };
        if !matches!(inner.kind(db), TyKind::Invalid(_)) {
            return None;
        }
        let owner = owner?;
        let (path, name) = self
            .struct_ast(owner)
            .qualified
            .get(&field.go_name)?
            .clone();
        let lowered = self.well_known(&path, &name, at, false)?;
        Some(lowered.map(|l| match pointer {
            true => Lowered {
                schema: Schema::Nullable(Box::new(l.schema)),
                optional: true,
            },
            false => l,
        }))
    }

    /// A field reading a secret: its type is the SDK's `Secret[T]`, or a
    /// pointer to one. The secret is of the config's own scope.
    fn secret_field(
        &mut self,
        field: &JsonField<'db>,
        owner: Option<Def<'db>>,
        secret: &str,
        tag: &ConfigTag,
        at: SourceRange,
    ) -> Option<Property> {
        let Purpose::Config(config_scope) = self.purpose else {
            self.error(at, SECRET_IN_CONTEXT_FIELD);
            return None;
        };
        let db = self.db;
        let inner = match field.ty.kind(db) {
            TyKind::Pointer(t) => t,
            _ => field.ty,
        };
        let optional = match inner.kind(db) {
            TyKind::Named { def, .. }
                if def.package(db).import_path(db).as_ref() == SECRETS_PKG =>
            {
                match &*def.key(db).name {
                    "Secret" => Some(false),
                    "OptionalSecret" => Some(true),
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(optional) = optional else {
            self.error(
                at,
                "only a `secrets.Secret[T]` or `secrets.OptionalSecret[T]` field can read a \
                 secret: change the field's type or remove `secret=` from its tag",
            );
            return None;
        };
        if tag.constrains() || tag.optional {
            self.error(
                at,
                "a secret field cannot have other config tag options because its value is not read from config",
            );
            return None;
        }
        if !crate::secrets::is_secret_name(secret) {
            self.error(
                at,
                format!("invalid secret name '{secret}': must be an identifier"),
            );
            return None;
        }
        let scope = match config_scope {
            ConfigScope::Service => SecretScope::Service,
            ConfigScope::Shared => SecretScope::Shared,
            ConfigScope::Global => SecretScope::Global,
        };
        let path = match owner {
            Some(def) => self.struct_ast(def).path,
            None => String::new(),
        };
        self.sites.push(SecretSite {
            name: secret.to_string(),
            scope,
            optional,
            path,
            range: at,
        });
        // Never required: a value never sets it.
        Some(Property::new(
            field.json_name.clone(),
            Schema::Secret {
                name: secret.to_string(),
                optional,
            },
            false,
        ))
    }

    /// Applies a field's tag constraints to its schema.
    fn constrain(&mut self, schema: Schema, c: &ConfigTag, at: SourceRange) -> Option<Schema> {
        match schema {
            Schema::Nullable(inner) => {
                Some(Schema::Nullable(Box::new(self.constrain(*inner, c, at)?)))
            }
            Schema::Integer { min, max } => {
                self.only(c, &["min", "max"], "an integer", at)?;
                let mut lo = min;
                let mut hi = max;
                for (bound, is_min) in [(c.min, true), (c.max, false)] {
                    let Some(n) = bound else { continue };
                    let Num::Int(n) = n else {
                        self.error(at, "integer bounds must be integers");
                        return None;
                    };
                    let (type_lo, type_hi) = (min.unwrap_or(i128::MIN), max.unwrap_or(i128::MAX));
                    if n < type_lo || n > type_hi {
                        self.error(
                            at,
                            format!(
                                "{n} is outside the range of the field's type ({type_lo} to {type_hi})"
                            ),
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
                self.only(c, &["min", "max"], "a number", at)?;
                let mut lo = min;
                let mut hi = max;
                for (bound, is_min) in [(c.min, true), (c.max, false)] {
                    let Some(n) = bound else { continue };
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
                            at,
                            format!(
                                "{n:?} is outside the range of the field's type ({type_lo:?} to \
                             {type_hi:?})"
                            ),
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
                self.only(c, &["min_len", "max_len", "pattern"], "a string", at)?;
                let lo = c.min_len.or(min_len);
                let hi = c.max_len.or(max_len);
                if let (Some(lo), Some(hi)) = (lo, hi)
                    && lo > hi
                {
                    self.error(at, format!("`min_len` ({lo}) is above `max_len` ({hi})"));
                    return None;
                }
                let pattern = match &c.pattern {
                    Some(p) => {
                        if let Err(e) = regex::Regex::new(p) {
                            self.error(at, format!("the pattern is not a valid regex: {e}"));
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
                self.only(c, &["min_items", "max_items"], "a slice", at)?;
                let lo = c.min_items.or(min_items);
                let hi = c.max_items.or(max_items);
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
                     `max_len`, `pattern`), and slices (`min_items`, `max_items`)",
                );
                None
            }
        }
    }

    fn only(&mut self, c: &ConfigTag, allowed: &[&str], what: &str, at: SourceRange) -> Option<()> {
        let present = [
            ("min", c.min.is_some()),
            ("max", c.max.is_some()),
            ("min_len", c.min_len.is_some()),
            ("max_len", c.max_len.is_some()),
            ("pattern", c.pattern.is_some()),
            ("min_items", c.min_items.is_some()),
            ("max_items", c.max_items.is_some()),
        ];
        let wrong: Vec<&str> = present
            .iter()
            .filter(|(name, set)| *set && !allowed.contains(name))
            .map(|(name, _)| *name)
            .collect();
        if wrong.is_empty() {
            return Some(());
        }
        for name in wrong {
            self.error(at, format!("`{name}` does not apply to {what}"));
        }
        None
    }

    /// Where a struct's Go field `name` is declared, and its doc comment;
    /// `fallback` for a field whose declaration can't be found (an anonymous
    /// struct's, or a dependency's).
    fn field_site(
        &mut self,
        owner: Option<Def<'db>>,
        name: &str,
        fallback: SourceRange,
    ) -> (SourceRange, Option<String>) {
        let Some(def) = owner else {
            return (fallback, None);
        };
        match self.struct_ast(def).fields.get(name) {
            Some((range, doc)) => (*range, doc.clone()),
            None => (fallback, None),
        }
    }

    /// The fields the declaration of the struct type `def` writes.
    fn struct_ast(&mut self, def: Def<'db>) -> StructAst {
        if let Some(found) = self.structs.get(&def) {
            return found.clone();
        }
        let found = self.read_struct_ast(def).unwrap_or_default();
        self.structs.insert(def, found.clone());
        found
    }

    fn read_struct_ast(&self, def: Def<'db>) -> Option<StructAst> {
        let db = self.db;
        let encore_gotypes::FileOrigin::App(sf) = def.file(db).origin(db) else {
            return None;
        };
        let file = *files_by_id(db, self.ws).get(&sf.file_id(db))?;
        let Some(ParsedModule::Go(module)) = parse(db, file) else {
            return None;
        };
        let ast = &*module.file;
        let name = def.key(db).name.to_string();
        let st = find_struct(ast, &name)?;
        let imports: HashMap<String, String> = ast
            .list(ast.file.imports)
            .iter()
            .filter_map(|&spec| match ast.spec(spec) {
                Spec::Import(i) => Some(i),
                _ => None,
            })
            .map(|i| {
                let path = ast.str(i.path.value).trim_matches('"').to_string();
                let local = match i.name {
                    Some(n) => ast.str(n.name).to_string(),
                    None => path.rsplit('/').next().unwrap_or(&path).to_string(),
                };
                (local, path)
            })
            .collect();
        let mut fields = HashMap::new();
        let mut qualified = HashMap::new();
        for &field_id in ast.list(ast.field_list(st.fields).list) {
            let field = ast.field(field_id);
            let range = module.range(ast.field_pos(field_id), ast.field_end(field_id));
            let doc = field.doc.map(|g| comment_text(ast, g));
            let names = ast.list(field.names);
            if let Some((pkg, name)) = field.typ.and_then(|t| selector(ast, t))
                && let Some(path) = imports.get(&pkg)
            {
                for n in names {
                    qualified.insert(ast.str(n.name).to_string(), (path.clone(), name.clone()));
                }
            }
            if names.is_empty() {
                // Embedded: named for its type.
                if let Some(n) = field.typ.and_then(|t| embedded_name(ast, t)) {
                    fields.insert(n, (range, doc.clone()));
                }
            }
            for n in names {
                fields.insert(ast.str(n.name).to_string(), (range, doc.clone()));
            }
        }
        Some(StructAst {
            fields,
            qualified,
            path: file.path(db).clone(),
        })
    }
}

/// The declaration of a named type.
fn def_of<'db>(db: &'db dyn Db, ty: Ty<'db>) -> Option<Def<'db>> {
    match ty.kind(db) {
        TyKind::Named { def, .. } => Some(def),
        _ => None,
    }
}

/// The struct type declared as `name` in `ast`.
fn find_struct<'a>(ast: &'a Ast, name: &str) -> Option<&'a StructType> {
    for &decl in ast.list(ast.file.decls) {
        let Decl::Gen(gen_decl) = ast.decl(decl) else {
            continue;
        };
        for &spec in ast.list(gen_decl.specs) {
            let Spec::Type(t) = ast.spec(spec) else {
                continue;
            };
            if ast.str(t.name.name) != name {
                continue;
            }
            return match t.typ.map(|t| ast.expr(t)) {
                Some(Expr::Struct(st)) => Some(st),
                _ => None,
            };
        }
    }
    None
}

/// A type written as `pkg.Name`, or a pointer to one: the package's local
/// name and the type's.
fn selector(ast: &Ast, typ: ExprId) -> Option<(String, String)> {
    match ast.expr(typ) {
        Expr::Star(s) => selector(ast, s.x),
        Expr::Selector(s) => match ast.expr(s.x) {
            Expr::Ident(pkg) => Some((
                ast.str(pkg.name).to_string(),
                ast.str(s.sel.name).to_string(),
            )),
            _ => None,
        },
        _ => None,
    }
}

/// The name an embedded field is known by: its type's, without package or
/// pointer.
fn embedded_name(ast: &Ast, typ: ExprId) -> Option<String> {
    match ast.expr(typ) {
        Expr::Ident(i) => Some(ast.str(i.name).to_string()),
        Expr::Star(s) => embedded_name(ast, s.x),
        Expr::Selector(s) => Some(ast.str(s.sel.name).to_string()),
        Expr::Index(i) => embedded_name(ast, i.x),
        Expr::IndexList(i) => embedded_name(ast, i.x),
        _ => None,
    }
}

/// A comment group's text, without its markers.
fn comment_text(ast: &Ast, group: CommentGroupId) -> String {
    let lines: Vec<String> = ast
        .list(ast.comment_group(group).list)
        .iter()
        .flat_map(|c| {
            let text = ast.str(c.text);
            if let Some(line) = text.strip_prefix("//") {
                vec![line.strip_prefix(' ').unwrap_or(line).to_string()]
            } else {
                let body = text
                    .strip_prefix("/*")
                    .and_then(|t| t.strip_suffix("*/"))
                    .unwrap_or(text);
                body.lines().map(|l| l.trim().to_string()).collect()
            }
        })
        .collect();
    lines.join("\n").trim().to_string()
}

/// A declaration's doc text from the type layer, which may keep the markers.
fn doc_text(doc: &str) -> String {
    let lines: Vec<&str> = doc
        .lines()
        .map(|l| {
            let l = l.trim_start();
            let l = l.strip_prefix("//").unwrap_or(l);
            l.strip_prefix(' ').unwrap_or(l)
        })
        .collect();
    lines.join("\n").trim().to_string()
}

fn int_bounds(b: Basic) -> Option<(i128, i128)> {
    Some(match b {
        Basic::Int | Basic::Int64 => (i64::MIN as i128, i64::MAX as i128),
        Basic::Int8 => (i8::MIN as i128, i8::MAX as i128),
        Basic::Int16 => (i16::MIN as i128, i16::MAX as i128),
        Basic::Int32 => (i32::MIN as i128, i32::MAX as i128),
        Basic::Uint | Basic::Uint64 => (0, u64::MAX as i128),
        Basic::Uint8 => (0, u8::MAX as i128),
        Basic::Uint16 => (0, u16::MAX as i128),
        Basic::Uint32 => (0, u32::MAX as i128),
        _ => return None,
    })
}

fn basic_name(b: Basic) -> &'static str {
    match b {
        Basic::Bool => "bool",
        Basic::String => "string",
        Basic::Int => "int",
        Basic::Int8 => "int8",
        Basic::Int16 => "int16",
        Basic::Int32 => "int32",
        Basic::Int64 => "int64",
        Basic::Uint => "uint",
        Basic::Uint8 => "uint8",
        Basic::Uint16 => "uint16",
        Basic::Uint32 => "uint32",
        Basic::Uint64 => "uint64",
        Basic::Uintptr => "uintptr",
        Basic::Float32 => "float32",
        Basic::Float64 => "float64",
        Basic::Complex64 => "complex64",
        Basic::Complex128 => "complex128",
        Basic::Error => "error",
        Basic::Any => "any",
        Basic::Comparable => "comparable",
    }
}

/// The value of `key` in a Go struct tag, still quoted.
fn tag_quoted<'a>(tag: Option<&'a str>, key: &str) -> Option<&'a str> {
    let mut rest = tag?;
    loop {
        rest = rest.trim_start_matches(' ');
        if rest.is_empty() {
            return None;
        }
        let name_end = rest
            .find(|c: char| c <= ' ' || c == ':' || c == '"' || c == '\u{7f}')
            .unwrap_or(rest.len());
        if name_end == 0 || !rest[name_end..].starts_with(":\"") {
            return None;
        }
        let name = &rest[..name_end];
        rest = &rest[name_end + 1..];
        // The quoted value, to its unescaped closing quote.
        let bytes = rest.as_bytes();
        let mut i = 1;
        while i < bytes.len() && bytes[i] != b'"' {
            if bytes[i] == b'\\' {
                i += 1;
            }
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let quoted = &rest[..=i];
        rest = &rest[i + 1..];
        if name == key {
            return Some(quoted);
        }
    }
}

/// A number in a tag: an integer, or a float.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Num {
    Int(i128),
    Float(f64),
}

/// A field's `config` tag.
#[derive(Debug, Default, PartialEq)]
struct ConfigTag {
    min: Option<Num>,
    max: Option<Num>,
    min_len: Option<u64>,
    max_len: Option<u64>,
    pattern: Option<String>,
    min_items: Option<u64>,
    max_items: Option<u64>,
    optional: bool,
    secret: Option<String>,
}

impl ConfigTag {
    fn parse(tag: Option<&str>) -> Result<Self, String> {
        let mut out = ConfigTag::default();
        let Some(quoted) = tag_quoted(tag, "config") else {
            return Ok(out);
        };
        // Go would read a value it can't unquote as no tag at all.
        let text = encore_goparser::strconv::unquote(quoted).ok_or_else(|| {
            "the `config` tag's value is not a valid Go string: a backslash starts an \
             escape, so write one as `\\\\`, as in `pattern=^\\\\d+$`"
                .to_string()
        })?;
        let mut rest = text.as_str();
        while !rest.is_empty() {
            // `pattern=` takes the rest: a pattern has commas of its own.
            if let Some(pattern) = rest.strip_prefix("pattern=") {
                out.pattern = Some(pattern.to_string());
                break;
            }
            let (option, tail) = rest.split_once(',').unwrap_or((rest, ""));
            rest = tail;
            let (key, value) = match option.split_once('=') {
                Some((k, v)) => (k.trim(), Some(v.trim())),
                None => (option.trim(), None),
            };
            let int = |v: Option<&str>| -> Result<u64, String> {
                v.and_then(|v| v.parse().ok())
                    .ok_or_else(|| format!("`{key}` takes a whole number, as in `{key}=3`"))
            };
            let num = |v: Option<&str>| -> Result<Num, String> {
                let v = v.ok_or_else(|| format!("`{key}` takes a number, as in `{key}=1`"))?;
                // JSON has no NaN or infinity, which a float parses from
                // (as `inf`, or too large: `1e999`).
                v.parse::<i128>()
                    .ok()
                    .map(Num::Int)
                    .or_else(|| {
                        v.parse::<f64>()
                            .ok()
                            .filter(|f| f.is_finite())
                            .map(Num::Float)
                    })
                    .ok_or_else(|| format!("`{key}` takes a finite number, not `{v}`"))
            };
            match key {
                "" => {}
                "min" => out.min = Some(num(value)?),
                "max" => out.max = Some(num(value)?),
                "min_len" => out.min_len = Some(int(value)?),
                "max_len" => out.max_len = Some(int(value)?),
                "min_items" => out.min_items = Some(int(value)?),
                "max_items" => out.max_items = Some(int(value)?),
                "optional" if value.is_none() => out.optional = true,
                "secret" => {
                    if out.secret.is_some() {
                        return Err("a field can only specify one secret".to_string());
                    }
                    match value {
                        Some(name) if !name.is_empty() => out.secret = Some(name.to_string()),
                        _ => {
                            return Err(
                                "`secret` takes the secret's name, as in `secret=StripeKey`"
                                    .to_string(),
                            );
                        }
                    }
                }
                "shared_secret" | "global_secret" => {
                    return Err(format!(
                        "`{key}` is not a valid config tag option: secret fields inherit the config's \
                         scope (service, shared, or global); use `secret=` and declare the config \
                         with the desired scope"
                    ));
                }
                other => {
                    return Err(format!(
                        "`{other}` is not a config tag option: the options are min, max, \
                         min_len, max_len, min_items, max_items, optional, secret, and pattern \
                         (last)"
                    ));
                }
            }
        }
        Ok(out)
    }

    fn constrains(&self) -> bool {
        self.min.is_some()
            || self.max.is_some()
            || self.min_len.is_some()
            || self.max_len.is_some()
            || self.pattern.is_some()
            || self.min_items.is_some()
            || self.max_items.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_tags_read_as_reflect_reads_them() {
        let tag = Some(r#"json:"max_items,omitempty" config:"min=1,max=500""#);
        assert_eq!(tag_quoted(tag, "json"), Some(r#""max_items,omitempty""#));
        assert_eq!(tag_quoted(tag, "config"), Some(r#""min=1,max=500""#));
        assert_eq!(tag_quoted(tag, "yaml"), None);
        let escaped = Some(r#"config:"pattern=^a\"b,c$""#);
        assert_eq!(
            ConfigTag::parse(escaped).unwrap().pattern.as_deref(),
            Some(r#"^a"b,c$"#)
        );
    }

    #[test]
    fn a_config_tag_go_cant_unquote_is_refused() {
        let tag = ConfigTag::parse(Some(r#"config:"pattern=^\\d+$""#)).unwrap();
        assert_eq!(tag.pattern.as_deref(), Some(r"^\d+$"));
        let err = ConfigTag::parse(Some(r#"config:"pattern=^\d+$""#)).unwrap_err();
        assert!(err.contains("not a valid Go string"), "{err}");
    }

    #[test]
    fn config_tags_parse_with_pattern_last() {
        let tag = ConfigTag::parse(Some(
            r#"config:"min_len=2,max_len=10,pattern=^[a-z]{2,3}$""#,
        ))
        .unwrap();
        assert_eq!(tag.min_len, Some(2));
        assert_eq!(tag.max_len, Some(10));
        assert_eq!(tag.pattern.as_deref(), Some("^[a-z]{2,3}$"));

        let tag = ConfigTag::parse(Some(r#"config:"min=0.5,optional""#)).unwrap();
        assert_eq!(tag.min, Some(Num::Float(0.5)));
        assert!(tag.optional);

        let tag = ConfigTag::parse(Some(r#"config:"secret=StripeKey""#)).unwrap();
        assert_eq!(tag.secret.as_deref(), Some("StripeKey"));
        let err = ConfigTag::parse(Some(r#"config:"shared_secret=StripeKey""#)).unwrap_err();
        assert!(err.contains("inherit the config's scope"), "{err}");
        assert!(ConfigTag::parse(Some(r#"config:"global_secret=K""#)).is_err());

        assert!(ConfigTag::parse(Some(r#"config:"minimum=1""#)).is_err());
        assert!(ConfigTag::parse(Some(r#"config:"min=x""#)).is_err());
        for bound in ["NaN", "inf", "-infinity", "1e999"] {
            let tag = format!(r#"config:"max={bound}""#);
            let err = ConfigTag::parse(Some(&tag)).unwrap_err();
            assert!(err.contains("finite"), "{bound}: {err}");
        }
        assert!(ConfigTag::parse(Some(r#"config:"secret=""#)).is_err());
    }
}
