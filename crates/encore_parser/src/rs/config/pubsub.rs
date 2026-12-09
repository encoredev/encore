//! Outbound Serde shapes; the config lowerer models deserialization instead.

use std::collections::{BTreeMap, HashSet};

use encore_lib::schemapb::{
    self, Schema, float::FloatWidth, int::IntWidth, schema::Schema as Kind,
};
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::{Attribute, GenericArgument, Item, LitStr, PathArguments, Token, Type};

use crate::db::Db;
use crate::queries::{ParsedModule, SourceFile, Workspace, file_index, parse};
use crate::rs::deps::{ModuleLoc, rs_module_tree};
use crate::rs::usage::use_items_of;
use crate::schema_redaction::{array, field, map, object, scalar};

use super::apply_field_rule;

#[derive(Debug, Default)]
pub(in crate::rs) struct MessageTypes {
    modules: BTreeMap<Vec<String>, Module>,
    binds: BTreeMap<String, Option<(Vec<String>, WireType)>>,
}

#[derive(Debug, Default)]
struct Module {
    names: BTreeMap<String, Binding>,
    glob: bool,
}

#[derive(Debug)]
enum Binding {
    Import(Path),
    Module { inline: bool },
    Alias(WireType),
    Struct(Message),
    Unknown,
}

#[derive(Debug)]
struct Message {
    derives: Vec<Path>,
    fields: Vec<Field>,
}

#[derive(Debug)]
struct Field {
    name: String,
    optional: bool,
    sensitive: bool,
    ty: WireType,
}

#[derive(Debug)]
enum WireType {
    Named(Path, Vec<WireType>),
    Array(Box<WireType>, Option<u64>),
    Unit,
    Unknown,
}

#[derive(Debug)]
struct Path {
    absolute: bool,
    names: Vec<String>,
}

impl Path {
    fn plain(path: &syn::Path) -> Self {
        Self {
            absolute: path.leading_colon.is_some(),
            names: path
                .segments
                .iter()
                .map(|s| s.ident.unraw().to_string())
                .collect(),
        }
    }
}

impl WireType {
    fn of(ty: &Type) -> Self {
        match ty {
            Type::Path(p) if p.qself.is_none() => {
                let Some(last) = p.path.segments.last() else {
                    return Self::Unknown;
                };
                if p.path
                    .segments
                    .iter()
                    .take(p.path.segments.len() - 1)
                    .any(|s| !s.arguments.is_none())
                {
                    return Self::Unknown;
                }
                let args = match &last.arguments {
                    PathArguments::None => Vec::new(),
                    PathArguments::AngleBracketed(args) => {
                        let Some(types) = args
                            .args
                            .iter()
                            .map(|a| match a {
                                GenericArgument::Type(t) => Some(Self::of(t)),
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>()
                        else {
                            return Self::Unknown;
                        };
                        types
                    }
                    _ => return Self::Unknown,
                };
                Self::Named(Path::plain(&p.path), args)
            }
            Type::Array(a) => Self::Array(Box::new(Self::of(&a.elem)), array_len(&a.len)),
            Type::Group(g) => Self::of(&g.elem),
            Type::Paren(p) => Self::of(&p.elem),
            Type::Tuple(t) if t.elems.is_empty() => Self::Unit,
            _ => Self::Unknown,
        }
    }
}

fn array_len(len: &syn::Expr) -> Option<u64> {
    match len {
        syn::Expr::Lit(lit) => match &lit.lit {
            syn::Lit::Int(n) => n.base10_parse().ok(),
            _ => None,
        },
        syn::Expr::Group(g) => array_len(&g.expr),
        syn::Expr::Paren(p) => array_len(&p.expr),
        _ => None,
    }
}

pub(in crate::rs) fn message_types(file: &syn::File) -> MessageTypes {
    let mut types = MessageTypes::default();
    types.collect(&file.items, Vec::new(), inert(&file.attrs));
    types
}

impl MessageTypes {
    fn collect(&mut self, items: &[Item], scope: Vec<String>, supported: bool) {
        // Item macros can inject names into the scope.
        let supported = supported
            && !items
                .iter()
                .any(|item| matches!(item, Item::Macro(m) if !m.mac.path.is_ident("macro_rules")));
        let mut module = Module::default();
        for item in items {
            let (name, attrs, ty) = match item {
                Item::Static(s) => (&s.ident, &s.attrs, &s.ty),
                Item::Const(c) => (&c.ident, &c.attrs, &c.ty),
                Item::Mod(m) => {
                    if let Some((_, items)) = &m.content {
                        let mut child = scope.clone();
                        child.push(m.ident.unraw().to_string());
                        self.collect(items, child, supported && inert(&m.attrs));
                    }
                    if supported {
                        module.insert(
                            m.ident.unraw().to_string(),
                            if inert(&m.attrs) {
                                Binding::Module {
                                    inline: m.content.is_some(),
                                }
                            } else {
                                Binding::Unknown
                            },
                        );
                    }
                    continue;
                }
                _ if !supported => continue,
                _ => {
                    Self::collect_name(&mut module, item);
                    continue;
                }
            };
            self.binds
                .entry(name.to_string())
                .and_modify(|b| *b = None)
                .or_insert_with(|| {
                    (supported && inert(attrs)).then(|| (scope.clone(), WireType::of(ty)))
                });
        }
        if supported {
            self.modules.insert(scope, module);
        }
    }

    fn collect_name(module: &mut Module, item: &Item) {
        match item {
            Item::Use(u) => {
                for import in use_items_of(std::slice::from_ref(item)) {
                    if import.local == "*" {
                        module.glob = true;
                        continue;
                    }
                    let binding = if inert(&u.attrs) {
                        Binding::Import(Path {
                            absolute: u.leading_colon.is_some(),
                            names: import.path.iter().map(|s| unraw(s).to_string()).collect(),
                        })
                    } else {
                        Binding::Unknown
                    };
                    module.insert(unraw(&import.local).to_string(), binding);
                }
            }
            Item::Struct(s) => {
                let binding = if s.generics.params.is_empty() {
                    read_struct(s).map_or(Binding::Unknown, Binding::Struct)
                } else {
                    Binding::Unknown
                };
                module.insert(s.ident.unraw().to_string(), binding);
            }
            Item::Type(t) => {
                let binding = if inert(&t.attrs) && t.generics.params.is_empty() {
                    Binding::Alias(WireType::of(&t.ty))
                } else {
                    Binding::Unknown
                };
                module.insert(t.ident.unraw().to_string(), binding);
            }
            Item::Enum(e) => module.insert(e.ident.unraw().to_string(), Binding::Unknown),
            Item::Union(u) => module.insert(u.ident.unraw().to_string(), Binding::Unknown),
            Item::Trait(t) => module.insert(t.ident.unraw().to_string(), Binding::Unknown),
            Item::TraitAlias(t) => module.insert(t.ident.unraw().to_string(), Binding::Unknown),
            Item::ExternCrate(e) => {
                let name = e.rename.as_ref().map_or(&e.ident, |(_, name)| name);
                module.insert(name.unraw().to_string(), Binding::Unknown);
            }
            Item::Macro(m) => {
                if let Some(name) = &m.ident {
                    module.insert(name.unraw().to_string(), Binding::Unknown);
                }
            }
            _ => {}
        }
    }
}

impl Module {
    fn insert(&mut self, name: String, binding: Binding) {
        self.names
            .entry(name)
            .and_modify(|b| *b = Binding::Unknown)
            .or_insert(binding);
    }
}

fn unraw(name: &str) -> &str {
    name.strip_prefix("r#").unwrap_or(name)
}

fn inert(attrs: &[Attribute]) -> bool {
    attrs.iter().all(inert_attr)
}

fn inert_attr(attr: &Attribute) -> bool {
    attr.path().get_ident().is_some_and(|ident| {
        matches!(
            ident.to_string().as_str(),
            "doc"
                | "allow"
                | "expect"
                | "deny"
                | "warn"
                | "forbid"
                | "deprecated"
                | "repr"
                | "must_use"
        )
    })
}

fn read_struct(item: &syn::ItemStruct) -> Option<Message> {
    let syn::Fields::Named(fields) = &item.fields else {
        return None;
    };
    let mut derives = Vec::new();
    let mut rename_all = None;
    for attr in &item.attrs {
        if attr.path().is_ident("derive") {
            let paths = attr
                .parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
                .ok()?;
            derives.extend(paths.iter().map(Path::plain));
        } else if attr.path().is_ident("serde") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename_all") {
                    rename_all = serialize_name(&meta)?.or(rename_all.take());
                } else if meta.path.is_ident("rename") {
                    // The struct name is not a JSON member.
                    serialize_name(&meta)?;
                } else if meta.path.is_ident("deny_unknown_fields") {
                } else if meta.path.is_ident("default")
                    || meta.path.is_ident("from")
                    || meta.path.is_ident("try_from")
                {
                    if !meta.path.is_ident("default") || meta.input.peek(Token![=]) {
                        meta.value()?.parse::<LitStr>()?;
                    }
                } else {
                    return Err(meta.error("unmodeled Serde container attribute"));
                }
                Ok(())
            })
            .ok()?;
        } else if !inert_attr(attr) {
            return None;
        }
    }
    let mut emitted = Vec::new();
    let mut names = HashSet::new();
    for field in &fields.named {
        let mut rename = None;
        let mut skip = false;
        let mut optional = false;
        let mut sensitive = false;
        for attr in &field.attrs {
            if attr.path().is_ident("encore") {
                if attr.parse_args::<syn::Ident>().ok()? != "sensitive" {
                    return None;
                }
                sensitive = true;
            } else if attr.path().is_ident("serde") {
                attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("rename") {
                        rename = serialize_name(&meta)?.or(rename.take());
                    } else if meta.path.is_ident("skip") || meta.path.is_ident("skip_serializing") {
                        skip = true;
                    } else if meta.path.is_ident("skip_deserializing") {
                    } else if meta.path.is_ident("skip_serializing_if") {
                        meta.value()?.parse::<LitStr>()?;
                        optional = true;
                    } else if meta.path.is_ident("alias") || meta.path.is_ident("deserialize_with")
                    {
                        meta.value()?.parse::<LitStr>()?;
                    } else if meta.path.is_ident("default") || meta.path.is_ident("borrow") {
                        if meta.input.peek(Token![=]) {
                            meta.value()?.parse::<LitStr>()?;
                        }
                    } else {
                        return Err(meta.error("unmodeled Serde field attribute"));
                    }
                    Ok(())
                })
                .ok()?;
            } else if !inert_attr(attr) {
                return None;
            }
        }
        if skip {
            continue;
        }
        let ident = field.ident.as_ref()?.unraw().to_string();
        let name = match rename {
            Some(rename) => rename,
            None => apply_field_rule(rename_all.as_deref(), &ident)?,
        };
        if !names.insert(name.clone()) {
            return None;
        }
        emitted.push(Field {
            name,
            optional,
            sensitive,
            ty: WireType::of(&field.ty),
        });
    }
    Some(Message {
        derives,
        fields: emitted,
    })
}

/// Reads `rename = "..."` or `rename(serialize = "...", deserialize = "...")`.
fn serialize_name(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<Option<String>> {
    if meta.input.peek(Token![=]) {
        return Ok(Some(meta.value()?.parse::<LitStr>()?.value()));
    }
    let mut name = None;
    meta.parse_nested_meta(|m| {
        let value = m.value()?.parse::<LitStr>()?;
        if m.path.is_ident("serialize") && name.is_none() {
            name = Some(value.value());
        } else if !m.path.is_ident("deserialize") {
            return Err(m.error("unknown or duplicate rename direction"));
        }
        Ok(())
    })?;
    Ok(name)
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Scope {
    file: SourceFile,
    inline: Vec<String>,
}

impl Scope {
    fn file(file: SourceFile) -> Self {
        Self {
            file,
            inline: Vec::new(),
        }
    }
}

enum Name {
    Builtin(String),
    Definition(Scope, String),
}

struct Resolver<'db> {
    db: &'db dyn Db,
    ws: Workspace,
    active: HashSet<(Scope, String)>,
    remaining: u32,
}

const MAX_DEPTH: u32 = 64;

pub(super) fn schema(db: &dyn Db, ws: Workspace, file: SourceFile, bind: &str) -> Option<Schema> {
    let mut resolver = Resolver {
        db,
        ws,
        active: HashSet::new(),
        remaining: 10_000,
    };
    let parsed = resolver.parsed(file)?;
    // The shared key has no inline-module path. Never choose between two Binds.
    let (inline, ty) = parsed.message_types.binds.get(bind)?.as_ref()?;
    let scope = Scope {
        file,
        inline: inline.clone(),
    };
    let WireType::Named(path, args) = ty else {
        return None;
    };
    let Name::Builtin(topic) = resolver.resolve(&scope, path, MAX_DEPTH)? else {
        return None;
    };
    let max_args = match topic.as_str() {
        "encore::pubsub::Topic" => 3,
        "encore::pubsub::OrderedTopic" => 2,
        _ => return None,
    };
    if args.len() > max_args {
        return None;
    }
    if let Some(encoding) = args.get(1) {
        let WireType::Named(path, args) = encoding else {
            return None;
        };
        if !args.is_empty() || !resolver.is_builtin(&scope, path, "encore::pubsub::Json") {
            return None;
        }
    }
    resolver.lower(&scope, args.first()?, true, MAX_DEPTH)
}

impl Resolver<'_> {
    fn parsed(&self, file: SourceFile) -> Option<std::sync::Arc<crate::rs::ParsedRsModule>> {
        match parse(self.db, file)? {
            ParsedModule::Rs(parsed) => Some(parsed),
            _ => None,
        }
    }

    fn loc(&self, scope: &Scope) -> Option<ModuleLoc> {
        let tree = rs_module_tree(self.db, self.ws);
        let path = scope.file.path(self.db);
        let mut locations = tree.modules.iter().filter(|(_, file)| *file == path);
        let ((root, module), _) = locations.next()?;
        if locations.next().is_some() {
            return None;
        }
        Some(ModuleLoc {
            root: root.clone(),
            module: module.iter().chain(&scope.inline).cloned().collect(),
        })
    }

    fn child(&self, scope: &Scope, name: &str, inline: bool) -> Option<Scope> {
        if inline {
            let mut child = scope.clone();
            child.inline.push(name.to_owned());
            return Some(child);
        }
        let mut loc = self.loc(scope)?;
        loc.module.push(name.to_owned());
        let path = rs_module_tree(self.db, self.ws)
            .modules
            .get(&(loc.root, loc.module))?;
        Some(Scope::file(*file_index(self.db, self.ws).get(path)?))
    }

    /// Rewalk the explicit module declarations: the general module tree does
    /// not account for cfg, duplicate declarations or module attributes.
    fn ancestor(&self, scope: &Scope, up: usize) -> Option<Scope> {
        if up > 0 && up <= scope.inline.len() {
            let mut parent = scope.clone();
            parent.inline.truncate(scope.inline.len() - up);
            return Some(parent);
        }
        let loc = self.loc(scope)?;
        let wanted = if up == 0 {
            0
        } else {
            loc.module.len().checked_sub(up)?
        };
        let mut current = Scope::file(*file_index(self.db, self.ws).get(&loc.root)?);
        let mut result = current.clone();
        for (i, part) in loc.module.iter().enumerate() {
            let parsed = self.parsed(current.file)?;
            let module = parsed.message_types.modules.get(&current.inline)?;
            let Binding::Module { inline } = module.names.get(part)? else {
                return None;
            };
            current = self.child(&current, part, *inline)?;
            if i + 1 == wanted {
                result = current.clone();
            }
        }
        (&current == scope).then_some(result)
    }

    fn is_builtin(&self, scope: &Scope, path: &Path, name: &str) -> bool {
        matches!(self.resolve(scope, path, MAX_DEPTH), Some(Name::Builtin(found)) if found == name)
    }

    fn resolve(&self, scope: &Scope, path: &Path, depth: u32) -> Option<Name> {
        let depth = depth.checked_sub(1)?;
        let (first, rest) = path.names.split_first()?;
        if path.absolute {
            return external(&path.names);
        }
        match first.as_str() {
            "crate" => self.members(&self.ancestor(scope, 0)?, rest, depth),
            "self" => self.members(scope, rest, depth),
            "super" => {
                let up = 1 + rest.iter().take_while(|p| p.as_str() == "super").count();
                self.members(&self.ancestor(scope, up)?, &path.names[up..], depth)
            }
            _ => {
                let parsed = self.parsed(scope.file)?;
                let module = parsed.message_types.modules.get(&scope.inline)?;
                if let Some(binding) = module.names.get(first) {
                    self.follow(scope, first, binding, rest, depth)
                } else if module.glob {
                    None
                } else if rest.is_empty() && super::primitive(first).is_some() {
                    Some(Name::Builtin(first.clone()))
                } else {
                    external(&path.names)
                }
            }
        }
    }

    fn members(&self, scope: &Scope, path: &[String], depth: u32) -> Option<Name> {
        let (first, rest) = path.split_first()?;
        let parsed = self.parsed(scope.file)?;
        let module = parsed.message_types.modules.get(&scope.inline)?;
        self.follow(scope, first, module.names.get(first)?, rest, depth)
    }

    fn follow(
        &self,
        scope: &Scope,
        first: &str,
        binding: &Binding,
        rest: &[String],
        depth: u32,
    ) -> Option<Name> {
        let depth = depth.checked_sub(1)?;
        match binding {
            Binding::Module { inline } => {
                self.members(&self.child(scope, first, *inline)?, rest, depth)
            }
            Binding::Import(path) => {
                // A `use a::X` cannot resolve `a` through itself.
                if !path.absolute && path.names.first().is_some_and(|p| p == first) {
                    let parsed = self.parsed(scope.file)?;
                    if parsed.message_types.modules.get(&scope.inline)?.glob {
                        return None;
                    }
                    let mut names = path.names.clone();
                    names.extend_from_slice(rest);
                    return external(&names);
                }
                let path = Path {
                    absolute: path.absolute,
                    names: path.names.iter().chain(rest).cloned().collect(),
                };
                self.resolve(scope, &path, depth)
            }
            Binding::Struct(_) | Binding::Alias(_) if rest.is_empty() => {
                Some(Name::Definition(scope.clone(), first.to_owned()))
            }
            _ => None,
        }
    }

    fn lower(&mut self, scope: &Scope, ty: &WireType, root: bool, depth: u32) -> Option<Schema> {
        let depth = depth.checked_sub(1)?;
        self.remaining = self.remaining.checked_sub(1)?;
        match ty {
            WireType::Named(name, args) => match self.resolve(scope, name, MAX_DEPTH)? {
                Name::Definition(def, name) if args.is_empty() => {
                    let parsed = self.parsed(def.file)?;
                    let binding = parsed
                        .message_types
                        .modules
                        .get(&def.inline)?
                        .names
                        .get(&name)?;
                    if !self.active.insert((def.clone(), name.clone())) {
                        return None;
                    }
                    let lowered = match binding {
                        Binding::Alias(ty) => self.lower(&def, ty, root, depth),
                        Binding::Struct(message) => self.lower_struct(&def, message, root, depth),
                        _ => None,
                    };
                    self.active.remove(&(def, name));
                    lowered
                }
                Name::Builtin(name) if !root => self.lower_builtin(scope, &name, args, depth),
                _ => None,
            },
            WireType::Array(elem, length) if !root => {
                let mut schema = array(self.lower(scope, elem, false, depth)?);
                if let Some(Kind::Array(array)) = &mut schema.schema {
                    array.length = *length;
                }
                Some(schema)
            }
            WireType::Unit if !root => Some(scalar(Kind::Null(schemapb::Null {}))),
            _ => None,
        }
    }

    fn lower_struct(
        &mut self,
        scope: &Scope,
        message: &Message,
        root: bool,
        depth: u32,
    ) -> Option<Schema> {
        let derives = |name| {
            message
                .derives
                .iter()
                .any(|p| self.is_builtin(scope, p, name))
        };
        if !derives("serde::Serialize") {
            return None;
        }
        let annotated = derives("encore::Schema");
        if !annotated && (root || message.fields.iter().any(|f| f.sensitive)) {
            return None;
        }
        let mut fields = Vec::with_capacity(message.fields.len());
        for member in &message.fields {
            // A whole-value mark does not make an unknown type a known shape.
            let mut schema = self.lower(scope, &member.ty, false, depth)?;
            schema.sensitive |= member.sensitive;
            fields.push(field(&member.name, schema, member.optional));
        }
        Some(object(fields))
    }

    fn lower_builtin(
        &mut self,
        scope: &Scope,
        name: &str,
        args: &[WireType],
        depth: u32,
    ) -> Option<Schema> {
        use super::Known;
        let known = super::primitive(name).or_else(|| super::known_path(name))?;
        Some(match (known, args) {
            (Known::Option, [elem]) => {
                let mut schema = self.lower(scope, elem, false, depth)?;
                schema.nullable = true;
                schema
            }
            (Known::Vec | Known::Set, [elem]) => array(self.lower(scope, elem, false, depth)?),
            (Known::Transparent, [elem]) => self.lower(scope, elem, false, depth)?,
            (Known::Map, [WireType::Named(key, args), elem]) if args.is_empty() => {
                let Name::Builtin(key) = self.resolve(scope, key, MAX_DEPTH)? else {
                    return None;
                };
                if !matches!(
                    super::primitive(&key).or_else(|| super::known_path(&key)),
                    Some(Known::String)
                ) {
                    return None;
                }
                map(self.lower(scope, elem, false, depth)?)
            }
            (Known::Bool, []) => scalar(Kind::Bool(schemapb::Bool {})),
            (Known::Int(min, max), []) => {
                let unsigned = min == 0;
                let bits = i128::BITS - max.leading_zeros() + u32::from(!unsigned);
                let width = match bits {
                    8 => IntWidth::Width8,
                    16 => IntWidth::Width16,
                    32 => IntWidth::Width32,
                    64 => IntWidth::Width64,
                    _ => return None,
                };
                integer(width, unsigned)
            }
            (Known::Float32 | Known::Float64, []) => {
                let width = if known == Known::Float32 {
                    FloatWidth::Width32
                } else {
                    FloatWidth::Width64
                };
                let mut schema = scalar(Kind::Float(schemapb::Float {
                    width: width as i32,
                    stringified: false,
                }));
                // serde_json emits null for non-finite floats.
                schema.nullable = true;
                schema
            }
            (Known::String | Known::Str | Known::Char | Known::PathBuf, []) => {
                scalar(Kind::String(schemapb::String::default()))
            }
            (Known::StdDuration, []) => object(vec![
                field("secs", integer(IntWidth::Width64, true), false),
                field("nanos", integer(IntWidth::Width32, true), false),
            ]),
            // Includes 128-bit integers, for which Schema has no integer width.
            _ => return None,
        })
    }
}

fn integer(width: IntWidth, unsigned: bool) -> Schema {
    scalar(Kind::Int(schemapb::Int {
        width: width as i32,
        unsigned,
        stringified: false,
    }))
}

fn external(names: &[String]) -> Option<Name> {
    match names.first()?.as_str() {
        "std" | "alloc" | "core" | "serde" | "encore" => Some(Name::Builtin(names.join("::"))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;
    use crate::queries::FileRole;
    use crate::schema_redaction::json_rules;
    use encore_runtimecfg::scrub::{self, Path as ScrubPath};

    fn topic_schema(main: &str, models: &str) -> Option<Schema> {
        let db = Database::new();
        let manifest = SourceFile::new(
            &db,
            crate::testing::native_path("/app/Cargo.toml"),
            "[package]\nname = \"events\"\nversion = \"0.0.0\"\nedition = \"2021\"".into(),
            FileRole::CargoToml,
            0,
        );
        let main = SourceFile::new(
            &db,
            crate::testing::native_path("/app/src/lib.rs"),
            main.into(),
            FileRole::Rust,
            1,
        );
        let models = SourceFile::new(
            &db,
            crate::testing::native_path("/app/src/models.rs"),
            models.into(),
            FileRole::Rust,
            2,
        );
        let ws = Workspace::new(&db, vec![manifest, main, models], None);
        super::super::pubsub_schema(&db, ws, main, "EVENTS")
    }

    fn rules(main: &str, models: &str) -> Option<Vec<ScrubPath>> {
        Some(json_rules(&topic_schema(main, models)?)?.paths)
    }

    fn string() -> Schema {
        scalar(Kind::String(schemapb::String::default()))
    }

    fn sensitive(mut schema: Schema) -> Schema {
        schema.sensitive = true;
        schema
    }

    #[test]
    fn serialized_names_through_aliases_arrays_and_maps() {
        let main = r#"
            mod models;
            mod events {
                use encore::pubsub::{Json as Encoding, OrderedTopic as Topic};
                use super::models::Message as Payload;
                static EVENTS: Topic<Payload, Encoding> = Topic::new("events");
            }
        "#;
        let models = r#"
            use std::collections::HashMap as Map;
            use serde::Serialize as ToJson;
            use encore::Schema as Trace;

            pub type Message = Event;
            #[derive(ToJson, serde::Deserialize, Trace)]
            #[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
            pub struct Event {
                #[encore(sensitive)]
                #[serde(rename(deserialize = "read_name"))]
                user_id: String,
                by_account: Map<String, Option<Vec<[Item; 2]>>>,
                #[serde(skip_serializing)]
                never_emitted: Opaque,
            }
            #[derive(serde::Deserialize)]
            enum Opaque { Value }
            #[derive(serde::Serialize, serde::Deserialize, encore::Schema)]
            struct Item {
                #[encore(sensitive)]
                #[serde(rename(serialize = "wire-token", deserialize = "in_token"), skip_deserializing)]
                token: String,
                #[encore(sensitive)]
                r#type: String,
            }
        "#;
        let schema = topic_schema(main, models).unwrap();
        let item = object(vec![
            field("wire-token", sensitive(string()), false),
            field("type", sensitive(string()), false),
        ]);
        let fixed = scalar(Kind::Array(Box::new(schemapb::Array {
            items: Some(Box::new(item)),
            length: Some(2),
        })));
        let mut list = array(fixed);
        list.nullable = true;
        assert_eq!(
            schema,
            object(vec![
                field("userId", sensitive(string()), false),
                field("byAccount", map(list), false),
            ])
        );
        assert_eq!(
            json_rules(&schema).unwrap().paths,
            vec![
                scrub::fields(&["userId"]),
                ScrubPath {
                    entries: vec![
                        scrub::field("byAccount"),
                        scrub::map_value(),
                        scrub::field("wire-token")
                    ]
                },
                ScrubPath {
                    entries: vec![
                        scrub::field("byAccount"),
                        scrub::map_value(),
                        scrub::field("type")
                    ]
                },
            ]
        );
    }

    #[test]
    fn whole_value_mark_preserves_the_inner_schema() {
        let main = r#"
            #[derive(serde::Serialize, encore::Schema)]
            struct Detail {
                label: String,
                #[encore(sensitive)]
                token: String,
            }
            #[derive(serde::Serialize, encore::Schema)]
            struct Msg {
                #[encore(sensitive)]
                #[serde(skip_serializing_if = "Option::is_none")]
                hidden: Option<Vec<Box<Detail>>>,
                visible: Option<Vec<Box<Detail>>>,
            }
            static EVENTS: encore::pubsub::Topic<Msg> = encore::pubsub::Topic::new("events");
        "#;
        let schema = topic_schema(main, "").unwrap();
        let mut list = array(object(vec![
            field("label", string(), false),
            field("token", sensitive(string()), false),
        ]));
        list.nullable = true;
        assert_eq!(
            schema,
            object(vec![
                field("hidden", sensitive(list.clone()), true),
                field("visible", list, false),
            ])
        );
        assert_eq!(
            json_rules(&schema).unwrap().paths,
            vec![
                scrub::fields(&["hidden"]),
                scrub::fields(&["visible", "token"])
            ]
        );
    }

    #[test]
    fn scalar_and_builtin_wire_shapes() {
        let main = r#"
            #[derive(serde::Serialize, encore::Schema)]
            struct Msg {
                ok: bool,
                number: i16,
                ratio: f32,
                unit: (),
                byte_values: std::collections::BTreeSet<u8>,
                elapsed: std::time::Duration,
            }
            static EVENTS: encore::pubsub::Topic<Msg> = encore::pubsub::Topic::new("events");
        "#;
        let schema = topic_schema(main, "").unwrap();
        let mut ratio = scalar(Kind::Float(schemapb::Float {
            width: FloatWidth::Width32 as i32,
            stringified: false,
        }));
        ratio.nullable = true;
        assert_eq!(
            schema,
            object(vec![
                field("ok", scalar(Kind::Bool(schemapb::Bool {})), false),
                field("number", integer(IntWidth::Width16, false), false),
                field("ratio", ratio, false),
                field("unit", scalar(Kind::Null(schemapb::Null {})), false),
                field("byte_values", array(integer(IntWidth::Width8, true)), false),
                field(
                    "elapsed",
                    object(vec![
                        field("secs", integer(IntWidth::Width64, true), false),
                        field("nanos", integer(IntWidth::Width32, true), false),
                    ]),
                    false
                ),
            ])
        );
        assert!(json_rules(&schema).unwrap().paths.is_empty());
    }

    #[test]
    fn only_verified_json_is_recorded() {
        let module = |ty: &str, shape: &str| {
            format!(
                r#"
            use encore::pubsub::{{Topic, Raw, Protobuf}};
            #[derive(serde::Serialize, serde::Deserialize, encore::Schema)]
            struct Msg {{ {shape} }}
            static EVENTS: Topic<{ty}> = Topic::new("events");
        "#
            )
        };
        assert_eq!(rules(&module("Msg", "text: String"), ""), Some(vec![]));
        for (ty, shape) in [
            ("Msg, Raw", "text: String"),
            ("Msg, Protobuf", "text: String"),
            ("Msg, OtherEncoding", "text: String"),
            ("OtherMessage", "text: String"),
            ("Msg", "opaque: Other"),
            ("Msg", "wide: u128"),
            ("Msg", "#[encore(sensitive)] opaque: Option<Vec<Other>>"),
            ("Msg", "next: Option<Box<Msg>>"),
            ("Msg", "#[encore(sensitive)] #[serde(flatten)] extra: Extra"),
            (
                "Msg",
                "#[encore(sensitive)] #[serde(serialize_with = \"manual\")] token: String",
            ),
            (
                "Msg",
                "#[cfg_attr(feature = \"a\", serde(rename = \"secret\"))] token: String",
            ),
            (
                "Msg",
                "#[serde(rename = \"same\")] one: String, #[serde(rename = \"same\")] two: String",
            ),
        ] {
            assert_eq!(topic_schema(&module(ty, shape), ""), None, "{ty}: {shape}");
        }
        for derives in ["serde::Serialize", "encore::Schema"] {
            let main = format!(
                r#"
                #[derive({derives})]
                struct Msg {{ text: String }}
                static EVENTS: encore::pubsub::Topic<Msg> = encore::pubsub::Topic::new("events");
            "#
            );
            assert_eq!(rules(&main, ""), None, "{derives}");
        }
    }

    #[test]
    fn ambiguous_binds_and_shadowed_names_are_withheld() {
        let main = r#"
            #[derive(serde::Serialize, encore::Schema)]
            struct Msg { id: String }
            static EVENTS: encore::pubsub::Topic<Msg> = encore::pubsub::Topic::new("event-a");
        "#;
        let duplicate = r#"
            #[cfg(feature = "b")]
            mod other {
                static EVENTS: encore::pubsub::Topic<Vec<u8>, encore::pubsub::Raw> = encore::pubsub::Topic::new("event-b");
            }
        "#;
        assert_eq!(rules(&format!("{main}{duplicate}"), ""), None);
        assert_eq!(rules(&format!("{main}mod encore {{}}"), ""), None);
        assert_eq!(rules(&format!("{main}type String = Unknown;"), ""), None);
    }
}
