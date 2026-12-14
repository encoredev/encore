//! Go types as JSON carries them: the schemas of an endpoint's bodies and
//! parameters, and the named types they refer to.
//!
//! The rules are `encoding/json/v2`'s (Go 1.27, where the `jsonv2`
//! experiment is on by default), since that is what encodes and decodes the
//! bodies at runtime (`framework.encore.dev/v2`), with `Marshal`'s and `Unmarshal`'s
//! default options:
//!
//! - **Methods first.** A type with `MarshalJSONTo` or `MarshalJSON` (or,
//!   having neither, `UnmarshalJSONFrom` or `UnmarshalJSON`) is any value; one
//!   with `AppendText` or `MarshalText` (or `UnmarshalText`) is a string.
//! - **Defaults.** Booleans, strings and numbers are themselves; `[]byte` and
//!   `[N]byte` are base64 text; a slice is an array (a nil one `[]`, never
//!   `null`); an array is one of exactly its length; a map is an object (a nil
//!   one `{}`) whose keys are strings, numbers or text-marshaling types; a
//!   pointer is its value or `null`; an interface is any value; `time.Time`
//!   is RFC 3339 text.
//! - **Structs** are objects of their JSON-representable fields, found as
//!   `makeStructFields` finds them: exported fields named by their tag or Go
//!   name, embedded structs (and fields tagged `embed`) promoted, one embedded
//!   `map[string]T` or `jsontext.Value` taking every other member, and of
//!   several fields with one name the shallowest, or the tagged one among the
//!   shallowest. A field is optional only when it may be left out: tagged
//!   `omitzero`, or `omitempty` with a type that can encode as an empty JSON
//!   value (`null`, `""`, `{}` or `[]`, which is all `omitempty` leaves out:
//!   never a number, a boolean or a `time.Time`), or promoted out of an
//!   embedded pointer, absent when that is nil. `,string` puts a number
//!   inside a JSON string. A field's doc comment documents its member.
//!
//! What `encoding/json/v2` refuses is refused here too, as the error the
//! runtime would otherwise fail every request with: `time.Duration` (no
//! default representation), the `format` tag option (unsupported in the
//! standard library, go.dev/issue/79071), malformed tags, conflicting names,
//! unexported fields with tags, a struct with no JSON fields at all, maps with
//! keys that cannot be names, channels, functions and complex numbers.
//!
//! Where the analysis cannot see a type — a dependency outside the module
//! the Go toolchain did not report — it says "any value" rather than refusing.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::model::EnumValue;
use encore_gotypes::items::DeclSyntax;
use encore_gotypes::{Basic, Def, Ty, TyKind, method_set, own_fields, underlying};
use encore_gotypes::{ConstValue, DefKind, const_value, package_defs};

use crate::model::{Schema, SchemaKind, StringFormat, StructField, TypeDecl, TypeRef};
use crate::tags::{EncoreTag, JsonTag};

/// How deep aliases are followed, and embedded structs searched.
const MAX_DEPTH: usize = 32;

/// Lowers types to schemas, collecting the named types they refer to.
pub(crate) struct Lowerer<'db> {
    db: &'db dyn salsa::Database,
    /// Named types referred to and not yet declared.
    pending: Vec<Def<'db>>,
    /// Every named type referred to so far.
    referred: BTreeMap<TypeRef, Def<'db>>,
    /// The named types declared so far.
    declared: BTreeMap<TypeRef, TypeDecl>,
    /// What `encoding/json/v2` cannot encode, as messages.
    pub problems: Vec<String>,
}

impl<'db> Lowerer<'db> {
    pub fn new(db: &'db dyn salsa::Database) -> Self {
        Lowerer {
            db,
            pending: Vec::new(),
            referred: BTreeMap::new(),
            declared: BTreeMap::new(),
            problems: Vec::new(),
        }
    }

    /// Declares every named type referred to and not yet declared,
    /// transitively, so that what they hold is reported now, against the
    /// endpoint that first referred to them.
    pub fn flush(&mut self) {
        while let Some(def) = self.pending.pop() {
            let decl = self.declare(def);
            self.declared.insert(decl.ty.clone(), decl);
        }
    }

    /// Every named type referred to, declared.
    pub fn declarations(mut self) -> Vec<TypeDecl> {
        self.flush();
        self.declared.into_values().collect()
    }

    fn declare(&mut self, def: Def<'db>) -> TypeDecl {
        let db = self.db;
        let type_params = match &**def.syntax(db) {
            DeclSyntax::Type(t) => t.type_params.iter().map(|p| p.name.to_string()).collect(),
            _ => Vec::new(),
        };
        let ty = Ty::new(
            db,
            TyKind::Named {
                def,
                args: Vec::new(),
            },
        );
        let context = format!("type {}", def_name(db, def));
        let expanded = underlying(db, ty);
        // A struct's fields are found from the named type, so that they keep
        // the doc comments its declaration gives them.
        let schema = match expanded.kind(db) {
            TyKind::Struct(_) => self.object(ty, &context),
            _ => self.lower_unnamed(expanded, &context),
        };
        let enum_values = match &schema.kind {
            kind @ (SchemaKind::String(StringFormat::Plain) | SchemaKind::Int { .. }) => {
                enum_values(db, def, kind)
            }
            _ => Vec::new(),
        };
        TypeDecl {
            enum_values,
            ty: type_ref(db, def),
            doc: crate::endpoint::doc_text(def.doc(db).as_deref()),
            type_params,
            schema,
        }
    }

    fn problem(&mut self, message: String) {
        if !self.problems.contains(&message) {
            self.problems.push(message);
        }
    }

    /// The schema of `ty`. `context` names where it was found, for problems.
    pub fn lower(&mut self, ty: Ty<'db>, context: &str) -> Schema {
        let db = self.db;
        match ty.kind(db) {
            TyKind::Named { def, args } => self.lower_named(ty, def, &args, context),
            _ => self.lower_unnamed(ty, context),
        }
    }

    fn lower_named(
        &mut self,
        ty: Ty<'db>,
        def: Def<'db>,
        args: &[Ty<'db>],
        context: &str,
    ) -> Schema {
        let db = self.db;
        // An alias names another type; describe that one.
        if is_alias(db, def) {
            let target = unalias(db, ty);
            return if target == ty {
                Schema::any()
            } else {
                self.lower(target, context)
            };
        }
        let package = def.package(db).import_path(db).to_string();
        let name = def.key(db).name.to_string();
        match well_known(&package, &name) {
            Some(Ok(known)) => return known,
            Some(Err(why)) => {
                self.problem(format!("{context}: {why}"));
                return Schema::any();
            }
            None => {}
        }
        // A type that encodes itself is whatever it says it is.
        match encoded_by_methods(db, ty) {
            Some(Encoded::Json) => return Schema::any(),
            Some(Encoded::Text) => return Schema::new(SchemaKind::String(StringFormat::Plain)),
            None => {}
        }
        let key = TypeRef { package, name };
        if !self.referred.contains_key(&key) {
            self.referred.insert(key.clone(), def);
            self.pending.push(def);
        }
        let args = args.iter().map(|a| self.lower(*a, context)).collect();
        Schema::new(SchemaKind::Ref { ty: key, args })
    }

    fn lower_unnamed(&mut self, ty: Ty<'db>, context: &str) -> Schema {
        let db = self.db;
        match ty.kind(db) {
            TyKind::Named { .. } => self.lower(ty, context),
            TyKind::Param { index, .. } => Schema::new(SchemaKind::TypeParam(index)),
            TyKind::Basic(b) => self.lower_basic(b, context),
            TyKind::Pointer(inner) => self.lower(inner, context).nullable(),
            // A nil slice is `[]`, not `null`.
            TyKind::Slice(elem) if is_byte(db, elem) => {
                Schema::new(SchemaKind::Bytes { len: None })
            }
            TyKind::Slice(elem) => Schema::new(SchemaKind::array(self.lower(elem, context))),
            TyKind::Array { elem, len } if is_byte(db, elem) => {
                Schema::new(SchemaKind::Bytes { len })
            }
            TyKind::Array { elem, len } => Schema::new(SchemaKind::Array {
                items: Box::new(self.lower(elem, context)),
                len,
            }),
            TyKind::Map { key, value } => {
                if let Err(why) = map_key(db, key) {
                    self.problem(format!("{context}: {why}"));
                }
                // A nil map is `{}`, not `null`.
                Schema::new(SchemaKind::Map {
                    key: Box::new(self.lower(key, context)),
                    value: Box::new(self.lower(value, context)),
                })
            }
            TyKind::Struct(_) => self.object(ty, context),
            TyKind::Interface(_) => Schema::any(),
            TyKind::Chan(_) => {
                self.problem(format!("{context}: a channel cannot be encoded as JSON"));
                Schema::any()
            }
            TyKind::Signature(_) => {
                self.problem(format!("{context}: a function cannot be encoded as JSON"));
                Schema::any()
            }
            TyKind::Invalid(_) => Schema::any(),
        }
    }

    fn lower_basic(&mut self, b: Basic, context: &str) -> Schema {
        match basic_number(b, false) {
            Some(kind) => Schema::new(kind),
            None => match b {
                Basic::Bool => Schema::new(SchemaKind::Bool),
                Basic::String => Schema::new(SchemaKind::String(StringFormat::Plain)),
                Basic::Complex64 | Basic::Complex128 => {
                    self.problem(format!(
                        "{context}: a complex number cannot be encoded as JSON"
                    ));
                    Schema::any()
                }
                _ => Schema::any(),
            },
        }
    }

    /// The JSON object a struct type `ty` encodes as.
    fn object(&mut self, ty: Ty<'db>, context: &str) -> Schema {
        let found = struct_fields(self.db, ty, |_| false);
        for p in &found.problems {
            self.problem(format!("{context}: {p}"));
        }
        let fields = found
            .fields
            .iter()
            .map(|f| self.struct_field(f, context))
            .collect();
        let additional = found.fallback.map(|value| {
            Box::new(match value {
                Some(v) => self.lower(v, &format!("{context}, its embedded map")),
                None => Schema::any(),
            })
        });
        Schema::new(SchemaKind::Struct { fields, additional })
    }

    /// The member a JSON field of a struct is.
    pub fn struct_field(&mut self, f: &JsonField<'db>, context: &str) -> StructField {
        let encore = EncoreTag::parse(f.tag.as_deref());
        StructField {
            name: f.json_name.clone(),
            field: f.go_name.clone(),
            schema: self
                .field_schema(f, &format!("{context}, field {}", f.go_name))
                .with_sensitivity(encore.sensitive),
            optional: f.may_be_omitted(self.db),
            doc: f.doc.clone(),
        }
    }

    /// A field's schema: its type's, a number put inside a JSON string by
    /// `,string`.
    fn field_schema(&mut self, f: &JsonField<'db>, context: &str) -> Schema {
        if !f.json.string {
            return self.lower(f.ty, context);
        }
        // `,string` applies to the field's value, through any pointers, and
        // only to one encoded as a JSON number.
        let db = self.db;
        let mut ty = unalias(db, f.ty);
        let mut pointers = 0;
        while let TyKind::Pointer(inner) = ty.kind(db) {
            ty = unalias(db, inner);
            pointers += 1;
        }
        // A type parameter is whatever its argument is: the declaration can
        // only say it is the parameter.
        if matches!(ty.kind(db), TyKind::Param { .. }) {
            return self.lower(f.ty, context);
        }
        let number = match underlying(db, ty).kind(db) {
            TyKind::Basic(b) if encoded_by_methods(db, ty).is_none() && !is_duration(db, ty) => {
                basic_number(b, true)
            }
            _ => None,
        };
        match number {
            Some(kind) => {
                let mut schema = Schema::new(kind);
                schema.nullable = pointers > 0;
                schema
            }
            None => {
                self.problem(format!(
                    "{context}: the json tag's string option applies only to a number, \
                     which this field is not"
                ));
                self.lower(f.ty, context)
            }
        }
    }
}

/// Collect constants in package declaration order. If a member cannot be
/// evaluated, keep the scalar open instead of publishing an incomplete enum.
fn enum_values<'db>(
    db: &'db dyn salsa::Database,
    def: Def<'db>,
    kind: &SchemaKind,
) -> Vec<EnumValue> {
    let ty = encore_gotypes::def_type(db, def);
    let mut values = Vec::new();
    let mut seen = HashSet::new();
    for &member in package_defs(db, def.package(db)) {
        if member.key(db).kind != DefKind::Const
            || !encore_gotypes::consts::const_type(db, member).is_some_and(|t| unalias(db, t) == ty)
        {
            continue;
        }
        let value = match (kind, const_value(db, member)) {
            (SchemaKind::String(_), ConstValue::Str(s)) => EnumValue::String(s.to_string()),
            (SchemaKind::Int { bits, unsigned, .. }, ConstValue::Int(i)) => {
                let width = 1_i128 << bits;
                let range = if *unsigned {
                    0..width
                } else {
                    -width / 2..width / 2
                };
                if !range.contains(&i) {
                    return Vec::new();
                }
                EnumValue::Integer(i)
            }
            _ => return Vec::new(),
        };
        if seen.insert(value.clone()) {
            values.push(value);
        }
    }
    values
}

/// How a type's own methods encode it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoded {
    /// `MarshalJSONTo`, `MarshalJSON`, `UnmarshalJSONFrom` or `UnmarshalJSON`:
    /// any JSON value.
    Json,
    /// `AppendText`, `MarshalText` or `UnmarshalText`: a JSON string.
    Text,
}

/// How `ty`'s methods (or `*ty`'s, which `encoding/json/v2` calls on an
/// addressable value) encode it, if they do: the marshaling side first, as
/// `Marshal` checks, then the unmarshaling side for a type that only decodes
/// itself.
pub fn encoded_by_methods<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> Option<Encoded> {
    if matches!(ty.kind(db), TyKind::Interface(_)) {
        return None;
    }
    let pointer = Ty::new(db, TyKind::Pointer(ty));
    let has = |name: &str, params: usize, results: usize| {
        [ty, pointer].into_iter().any(|t| {
            method_set(db, t).iter().any(|m| {
                &*m.name == name
                    && match m.sig.kind(db) {
                        TyKind::Signature(sig) => {
                            sig.params.len() == params && sig.results.len() == results
                        }
                        _ => false,
                    }
            })
        })
    };
    if has("MarshalJSONTo", 1, 1) || has("MarshalJSON", 0, 2) {
        Some(Encoded::Json)
    } else if has("AppendText", 1, 2) || has("MarshalText", 0, 2) {
        Some(Encoded::Text)
    } else if has("UnmarshalJSONFrom", 1, 1) || has("UnmarshalJSON", 1, 1) {
        Some(Encoded::Json)
    } else if has("UnmarshalText", 1, 1) {
        Some(Encoded::Text)
    } else {
        None
    }
}

/// The schemas of types Encore knows by name, which their declarations or
/// methods would describe less precisely, and the ones `encoding/json/v2`
/// refuses.
fn well_known(package: &str, name: &str) -> Option<Result<Schema, String>> {
    Some(Ok(match (package, name) {
        ("time", "Time") => Schema::new(SchemaKind::String(StringFormat::DateTime)),
        ("time", "Duration") => {
            return Some(Err(
                "a time.Duration has no JSON representation in encoding/json/v2: use an \
                 integer of nanoseconds, or a type of your own with MarshalJSON and \
                 UnmarshalJSON methods"
                    .into(),
            ));
        }
        ("encoding/json", "RawMessage") | ("encoding/json/jsontext", "Value") => Schema::any(),
        ("github.com/google/uuid", "UUID") => Schema::new(SchemaKind::String(StringFormat::Uuid)),
        _ => return None,
    }))
}

/// The JSON number kind of a basic type, if it is one; `stringified` when it
/// travels inside a string.
fn basic_number(b: Basic, stringified: bool) -> Option<SchemaKind> {
    let int = |bits, unsigned| SchemaKind::Int {
        bits,
        unsigned,
        stringified,
    };
    Some(match b {
        Basic::Int | Basic::Int64 => int(64, false),
        Basic::Int8 => int(8, false),
        Basic::Int16 => int(16, false),
        Basic::Int32 => int(32, false),
        Basic::Uint | Basic::Uint64 | Basic::Uintptr => int(64, true),
        Basic::Uint8 => int(8, true),
        Basic::Uint16 => int(16, true),
        Basic::Uint32 => int(32, true),
        Basic::Float32 => SchemaKind::Float {
            bits: 32,
            stringified,
        },
        Basic::Float64 => SchemaKind::Float {
            bits: 64,
            stringified,
        },
        _ => return None,
    })
}

/// Whether the element type of a slice or array makes it bytes, base64 text:
/// a `byte` (or a type of one) that does not encode itself.
fn is_byte<'db>(db: &'db dyn salsa::Database, elem: Ty<'db>) -> bool {
    matches!(underlying(db, elem).kind(db), TyKind::Basic(Basic::Uint8))
        && encoded_by_methods(db, elem).is_none()
}

fn is_duration<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> bool {
    match ty.kind(db) {
        TyKind::Named { def, .. } => {
            &**def.package(db).import_path(db) == "time" && &*def.key(db).name == "Duration"
        }
        _ => false,
    }
}

/// Whether `encoding/json/v2` can encode a map with keys of type `key`: the
/// key must encode as a JSON string, as a string, a number (which a name
/// quotes) or a type with text or JSON methods does.
fn map_key<'db>(db: &'db dyn salsa::Database, key: Ty<'db>) -> Result<(), String> {
    if encoded_by_methods(db, key).is_some() {
        return Ok(());
    }
    match underlying(db, unalias(db, key)).kind(db) {
        TyKind::Basic(Basic::String) => Ok(()),
        TyKind::Basic(b) if basic_number(b, false).is_some() => Ok(()),
        // A type this layer cannot see may well be one.
        TyKind::Invalid(_) | TyKind::Param { .. } => Ok(()),
        _ => Err(
            "a map's keys must be strings, numbers or types with MarshalText to be \
             encoded as JSON object names"
                .into(),
        ),
    }
}

/// Whether `def` declares an alias (`type A = B`).
fn is_alias<'db>(db: &'db dyn salsa::Database, def: Def<'db>) -> bool {
    matches!(&**def.syntax(db), DeclSyntax::Type(t) if t.is_alias)
}

/// `ty`, an alias followed to the type it stands for.
pub fn unalias<'db>(db: &'db dyn salsa::Database, mut ty: Ty<'db>) -> Ty<'db> {
    for _ in 0..MAX_DEPTH {
        match alias_target(db, ty) {
            Some(target) => ty = target,
            None => break,
        }
    }
    ty
}

/// The type alias `ty` stands for, one step, or `None` when it is no alias.
fn alias_target<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> Option<Ty<'db>> {
    let TyKind::Named { def, args } = ty.kind(db) else {
        return None;
    };
    let DeclSyntax::Type(t) = &**def.syntax(db) else {
        return None;
    };
    if !t.is_alias {
        return None;
    }
    let params: Vec<Arc<str>> = t.type_params.iter().map(|p| p.name.clone()).collect();
    let rhs = encore_gotypes::ty::lower_type_expr(db, def, &params, &t.rhs);
    Some(encore_gotypes::substitute(db, rhs, &args))
}

/// The doc comments of the fields struct type `ty` declares, in the order of
/// `own_fields`: those of the declaration writing its struct literal, `ty`'s
/// own or, through aliases, the one it stands for. Empty for a struct literal
/// outside a declaration, and for `type B A`, which declares no fields.
fn declared_field_docs<'db>(
    db: &'db dyn salsa::Database,
    mut ty: Ty<'db>,
) -> &'db [Option<Arc<str>>] {
    for _ in 0..MAX_DEPTH {
        let TyKind::Named { def, .. } = ty.kind(db) else {
            break;
        };
        let docs = def.field_docs(db);
        if !docs.is_empty() {
            return docs;
        }
        match alias_target(db, ty) {
            Some(target) => ty = target,
            None => break,
        }
    }
    &[]
}

pub(crate) fn type_ref<'db>(db: &'db dyn salsa::Database, def: Def<'db>) -> TypeRef {
    TypeRef {
        package: def.package(db).import_path(db).to_string(),
        name: def.key(db).name.to_string(),
    }
}

fn def_name<'db>(db: &'db dyn salsa::Database, def: Def<'db>) -> String {
    def.key(db).name.to_string()
}

/// One field of a struct as `encoding/json/v2` sees it, promoted out of
/// embedded structs where it was declared in one.
#[derive(Debug, Clone)]
pub struct JsonField<'db> {
    /// Its JSON name: the tag's, or the Go name.
    pub json_name: String,
    pub go_name: String,
    pub ty: Ty<'db>,
    /// The struct type declaring it.
    pub owner: Ty<'db>,
    /// The field's whole struct tag.
    pub tag: Option<String>,
    pub json: JsonTag,
    /// Whether it is promoted out of an embedded pointer, absent when that
    /// is nil.
    pub via_pointer: bool,
    /// Whether a marshaled value may leave it out whatever it holds:
    /// `omitzero`, or promoted out of an embedded pointer. `omitempty` leaves
    /// it out only when it encodes as an empty JSON value; see
    /// [`JsonField::may_be_omitted`].
    pub optional: bool,
    /// Its doc comment (or the comment ending its line), when the struct is
    /// a named type's struct literal.
    pub doc: Option<String>,
}

impl<'db> JsonField<'db> {
    /// Whether a marshaled value may leave the field out: [`Self::optional`],
    /// or `omitempty` on a type that can encode as an empty JSON value.
    pub fn may_be_omitted(&self, db: &'db dyn salsa::Database) -> bool {
        self.optional || (self.json.omit_empty && can_encode_empty(db, self.ty, 0))
    }
}

/// Whether `encoding/json/v2` may encode a value of `ty` as an empty JSON
/// value — `null`, `""`, `{}` or `[]` — which is what `omitempty` leaves out.
/// True where it cannot tell: a type whose own methods encode it, a type
/// parameter, a type the analysis cannot see.
fn can_encode_empty<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>, depth: usize) -> bool {
    if depth >= MAX_DEPTH {
        return true;
    }
    let ty = unalias(db, ty);
    if let TyKind::Named { def, .. } = ty.kind(db) {
        // RFC 3339 text and a UUID's 36 characters, never empty.
        if let ("time", "Time") | ("github.com/google/uuid", "UUID") =
            (&**def.package(db).import_path(db), &*def.key(db).name)
        {
            return false;
        }
    }
    if encoded_by_methods(db, ty).is_some() {
        return true;
    }
    match underlying(db, ty).kind(db) {
        // A string may be "", an interface nil.
        TyKind::Basic(Basic::String | Basic::Any | Basic::Error | Basic::Comparable) => true,
        TyKind::Basic(_) => false,
        // nil is null; an empty slice or map [] or {}.
        TyKind::Pointer(_) | TyKind::Interface(_) | TyKind::Slice(_) | TyKind::Map { .. } => true,
        // Exactly its length: base64 or elements, empty only when that is 0.
        TyKind::Array { len, .. } => len.is_none_or(|n| n == 0),
        // {} when every member may be left out.
        TyKind::Struct(_) => struct_fields(db, ty, |_| false)
            .fields
            .iter()
            .all(|f| f.optional || (f.json.omit_empty && can_encode_empty(db, f.ty, depth + 1))),
        TyKind::Named { .. }
        | TyKind::Param { .. }
        | TyKind::Chan(_)
        | TyKind::Signature(_)
        | TyKind::Invalid(_) => true,
    }
}

/// A struct's JSON fields, its embedded fallback and what is wrong with it.
pub struct StructFields<'db> {
    /// The JSON fields, in depth-first order, as `encoding/json/v2` encodes
    /// them, then any field `keep` kept although `json:"-"` drops it.
    pub fields: Vec<JsonField<'db>>,
    /// The embedded fields whose members are promoted: structs, and
    /// fallbacks.
    pub embedded: Vec<JsonField<'db>>,
    /// The embedded fallback taking every other member, if any: the value
    /// type of a `map[string]T`, or `None` for `jsontext.Value`.
    pub fallback: Option<Option<Ty<'db>>>,
    /// What `encoding/json/v2` refuses in the struct, and embedded structs
    /// nested deeper than this follows.
    pub problems: Vec<StructProblem<'db>>,
}

/// Something `encoding/json/v2` refuses in a struct, at one of its fields or
/// the struct as a whole. Displays as its message.
#[derive(Debug, Clone)]
pub struct StructProblem<'db> {
    /// The struct type it is in.
    pub owner: Ty<'db>,
    /// The Go field it is at, if any.
    pub field: Option<Arc<str>>,
    pub message: String,
}

impl std::fmt::Display for StructProblem<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The JSON fields of struct type `ty`, as `encoding/json/v2`'s
/// `makeStructFields` finds them (see the module docs). A field `keep`
/// accepts survives a `json:"-"` tag: one that travels outside the body,
/// which its JSON name does not concern.
pub fn struct_fields<'db>(
    db: &'db dyn salsa::Database,
    ty: Ty<'db>,
    keep: impl Fn(Option<&str>) -> bool,
) -> StructFields<'db> {
    struct Candidate<'db> {
        field: JsonField<'db>,
        index: Vec<usize>,
        has_name: bool,
    }
    struct Fallback<'db> {
        value: Option<Ty<'db>>,
        depth: usize,
    }
    struct Entry<'db> {
        ty: Ty<'db>,
        index: Vec<usize>,
        visit_children: bool,
        via_pointer: bool,
    }

    let mut problems: Vec<StructProblem<'db>> = Vec::new();
    let mut candidates: Vec<Candidate<'db>> = Vec::new();
    let mut kept: Vec<JsonField<'db>> = Vec::new();
    let mut embedded: Vec<JsonField<'db>> = Vec::new();
    let mut fallbacks: Vec<Fallback<'db>> = Vec::new();
    let mut seen: HashSet<Ty<'db>> = HashSet::from([ty]);
    let mut queue: Vec<Entry<'db>> = vec![Entry {
        ty,
        index: Vec::new(),
        visit_children: true,
        via_pointer: false,
    }];
    let mut at = 0;
    while at < queue.len() {
        let (cur, parent_index, visit_children, via_pointer) = {
            let e = &queue[at];
            (e.ty, e.index.clone(), e.visit_children, e.via_pointer)
        };
        at += 1;
        let fields = own_fields(db, cur);
        let docs = declared_field_docs(db, cur);
        let mut has_any_tag = false;
        let mut has_any_field = false;
        let mut names: HashMap<String, Arc<str>> = HashMap::new();
        let mut fallback_here: Option<Arc<str>> = None;
        for (i, sf) in fields.iter().enumerate() {
            let problem = |message: String| StructProblem {
                owner: cur,
                field: Some(sf.name.clone()),
                message,
            };
            let tag = sf.tag.as_deref().map(str::to_string);
            let json = JsonTag::parse(tag.as_deref());
            has_any_tag |= json.present;
            for p in &json.problems {
                problems.push(problem(format!("the field {}: {p}", sf.name)));
            }
            let exported = is_exported(&sf.name);
            let field = JsonField {
                json_name: sf.name.to_string(),
                go_name: sf.name.to_string(),
                ty: sf.ty,
                owner: cur,
                tag,
                json,
                via_pointer,
                optional: via_pointer,
                doc: docs
                    .get(i)
                    .and_then(|d| crate::endpoint::doc_text(d.as_deref())),
            };
            if field.json.skips() {
                if exported && keep(field.tag.as_deref()) {
                    kept.push(JsonField {
                        optional: true,
                        ..field
                    });
                }
                continue;
            }
            let json = &field.json;
            if !exported && !sf.embedded {
                if json.present {
                    problems.push(problem(format!(
                        "the unexported field {} has a json tag, which encoding/json/v2 \
                         refuses unless it is \"-\"",
                        sf.name
                    )));
                }
                continue;
            }
            has_any_field = true;
            let index: Vec<usize> = parent_index.iter().copied().chain([i]).collect();
            let target = indirect(db, sf.ty);
            let target_is_struct = matches!(underlying(db, target).kind(db), TyKind::Struct(_));
            let mut embed = json.embed;
            if sf.embedded && json.name.is_none() {
                if target_is_struct {
                    embed = true;
                } else {
                    problems.push(problem(format!(
                        "the embedded field {} is not a struct, so encoding/json/v2 needs a \
                         JSON name for it",
                        sf.name
                    )));
                }
            }

            // As a regular field: one member.
            let mut as_field = |problems: &mut Vec<StructProblem<'db>>| {
                if !exported {
                    if !(sf.embedded && target_is_struct) {
                        problems.push(problem(format!("the field {} is not exported", sf.name)));
                        return;
                    }
                    if encoded_by_methods(db, target).is_some() {
                        problems.push(problem(format!(
                            "the field {} is not exported, so its type's JSON methods cannot \
                             be called",
                            sf.name
                        )));
                        return;
                    }
                }
                let name = json.name.clone().unwrap_or_else(|| sf.name.to_string());
                if let Some(other) = names.get(&name) {
                    problems.push(problem(format!(
                        "the fields {other} and {} have the same JSON name {name:?}",
                        sf.name
                    )));
                }
                names.insert(name.clone(), sf.name.clone());
                candidates.push(Candidate {
                    has_name: json.name.is_some(),
                    index: index.clone(),
                    field: JsonField {
                        json_name: name,
                        optional: json.omit_zero || via_pointer,
                        ..field.clone()
                    },
                });
            };

            if !embed {
                as_field(&mut problems);
                continue;
            }
            // Embedded: its members are promoted.
            if json.has_options_besides_embed() {
                problems.push(problem(format!(
                    "the embedded field {} takes no json tag options besides embed",
                    sf.name
                )));
                if json.name.is_some() {
                    as_field(&mut problems);
                    continue;
                }
            }
            let is_value = is_jsontext_value(db, target);
            if encoded_by_methods(db, target).is_some() && !is_value {
                problems.push(problem(format!(
                    "the embedded field {} has a type with JSON or text methods, so \
                     encoding/json/v2 cannot tell which members it holds",
                    sf.name
                )));
            }
            if target_is_struct && !is_value {
                embedded.push(field.clone());
                if index.len() >= MAX_DEPTH {
                    problems.push(problem("the embedded structs nest too deeply".into()));
                } else if visit_children {
                    queue.push(Entry {
                        ty: target,
                        index,
                        visit_children: !seen.contains(&target),
                        via_pointer: via_pointer || matches!(sf.ty.kind(db), TyKind::Pointer(_)),
                    });
                }
                seen.insert(target);
                continue;
            }
            if !exported {
                problems.push(problem(format!(
                    "the embedded field {} is not exported",
                    sf.name
                )));
                continue;
            }
            let value = if is_value {
                None
            } else {
                match underlying(db, target).kind(db) {
                    TyKind::Map { key, value }
                        if matches!(underlying(db, key).kind(db), TyKind::Basic(Basic::String)) =>
                    {
                        if encoded_by_methods(db, key).is_some() {
                            problems.push(problem(format!(
                                "the embedded map {}'s keys have JSON or text methods, which \
                                 encoding/json/v2 refuses",
                                sf.name
                            )));
                            as_field(&mut problems);
                            continue;
                        }
                        Some(value)
                    }
                    _ => {
                        problems.push(problem(format!(
                            "the embedded field {} must be a struct, a map with string keys or \
                             a jsontext.Value",
                            sf.name
                        )));
                        as_field(&mut problems);
                        continue;
                    }
                }
            };
            if let Some(other) = &fallback_here {
                problems.push(problem(format!(
                    "embedded fields `{other}` and `{}` cannot both act as catch-all \
                     fallbacks for extra JSON fields",
                    sf.name
                )));
            }
            fallback_here = Some(sf.name.clone());
            embedded.push(field.clone());
            fallbacks.push(Fallback {
                value,
                depth: index.len(),
            });
        }
        if !fields.is_empty() && !has_any_tag && !has_any_field {
            problems.push(StructProblem {
                owner: cur,
                field: None,
                message: "struct has no exported fields, which encoding/json/v2 rejects; add an \
                          exported field or a `json:\"-\"` tag to encode as `{}`"
                    .into(),
            });
        }
    }

    // Of the candidates sharing a name, the dominant one, if any: alone at
    // the shallowest depth, or the one tagged with the name there.
    let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, c) in candidates.iter().enumerate() {
        by_name
            .entry(c.field.json_name.clone())
            .or_default()
            .push(i);
    }
    let mut dominant: Vec<usize> = Vec::new();
    for (_, mut group) in by_name {
        group.sort_by_key(|&i| (candidates[i].index.len(), !candidates[i].has_name));
        let first = &candidates[group[0]];
        let wins = match group.get(1) {
            None => true,
            Some(&j) => {
                first.index.len() != candidates[j].index.len()
                    || first.has_name != candidates[j].has_name
            }
        };
        if wins {
            dominant.push(group[0]);
        }
    }
    // Depth-first, as fields are encoded.
    dominant.sort_by(|&a, &b| candidates[a].index.cmp(&candidates[b].index));
    let mut slots: Vec<Option<Candidate<'db>>> = candidates.into_iter().map(Some).collect();
    let mut fields: Vec<JsonField<'db>> = dominant
        .into_iter()
        .filter_map(|i| slots[i].take().map(|c| c.field))
        .collect();
    fields.extend(kept);

    let fallback = match fallbacks.as_slice() {
        [only] => Some(only.value),
        [first, second, ..] if first.depth != second.depth => Some(first.value),
        _ => None,
    };
    StructFields {
        fields,
        embedded,
        fallback,
        problems,
    }
}

/// `t` with one level of unnamed pointer removed, as Go allows embedding
/// `T` or `*T`.
fn indirect<'db>(db: &'db dyn salsa::Database, t: Ty<'db>) -> Ty<'db> {
    match t.kind(db) {
        TyKind::Pointer(inner) => inner,
        _ => t,
    }
}

fn is_jsontext_value<'db>(db: &'db dyn salsa::Database, t: Ty<'db>) -> bool {
    match unalias(db, t).kind(db) {
        TyKind::Named { def, .. } => {
            &**def.package(db).import_path(db) == "encoding/json/jsontext"
                && &*def.key(db).name == "Value"
        }
        _ => false,
    }
}

/// Whether a Go identifier is exported.
pub(crate) fn is_exported(name: &str) -> bool {
    name.chars().next().is_some_and(char::is_uppercase)
}
