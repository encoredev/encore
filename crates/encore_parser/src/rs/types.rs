//! A file's type definitions, reduced at parse time to plain data: what a
//! config's schema is derived from (see [`super::config`]).
//!
//! Every `struct`, `enum` and `type` alias is kept, inline modules included,
//! with what serde reads from it — its derives, its `#[serde(...)]` attributes
//! — and the `#[config(...)]` constraints of its fields. Whether a type is
//! ever used by a config is only known across files, so nothing is reported
//! here: an attribute Encore cannot model becomes a [`Problem`] on the item,
//! reported if a config reaches it.
//!
//! Unlike the rest of the bundle this carries byte ranges and doc comments, so
//! it is read through the `parse` query, which changes on every edit, rather
//! than the structural one, which backdates over comment edits.

use syn::spanned::Spanned;

use crate::ir::TypeExpr;

use super::usage::{UseItem, use_items_of};

/// A byte range in the file.
pub type Range = (u32, u32);

fn range(span: proc_macro2::Span) -> Range {
    let r = span.byte_range();
    (r.start as u32, r.end as u32)
}

/// A file's type definitions, and the `use` items each module in it has.
#[derive(Debug, Clone, Default)]
pub struct TypeTable {
    pub defs: Vec<TypeDef>,
    /// The `use` items of each module of the file: `[]` for the file's own,
    /// an inline module by its path (outermost first).
    pub uses: Vec<(Vec<String>, Vec<UseItem>)>,
}

impl TypeTable {
    /// The definition named `name` in inline module `module`.
    pub fn get(&self, module: &[String], name: &str) -> Option<(usize, &TypeDef)> {
        self.defs
            .iter()
            .enumerate()
            .find(|(_, d)| d.module == module && d.name == name)
    }

    /// The `use` items of inline module `module` (`[]` for the file's own).
    pub fn uses_of(&self, module: &[String]) -> &[UseItem] {
        self.uses
            .iter()
            .find(|(m, _)| m == module)
            .map(|(_, u)| u.as_slice())
            .unwrap_or_default()
    }
}

/// Something about an item Encore cannot model, found while reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub message: String,
    pub range: Range,
}

/// A `struct`, `enum` or `type` alias.
#[derive(Debug, Clone)]
pub struct TypeDef {
    /// The inline modules enclosing it, outermost first.
    pub module: Vec<String>,
    pub name: String,
    /// Its type parameters, by name; lifetimes and consts are not kept.
    pub generics: Vec<String>,
    /// The name's range.
    pub range: Range,
    pub doc: Option<String>,
    pub derives_deserialize: bool,
    pub serde: SerdeContainer,
    pub problems: Vec<Problem>,
    pub body: Body,
}

#[derive(Debug, Clone)]
pub enum Body {
    Struct(Fields),
    Enum(Vec<Variant>),
    Alias(TypeExpr, Range),
}

#[derive(Debug, Clone)]
pub enum Fields {
    Named(Vec<Field>),
    Tuple(Vec<Field>),
    Unit,
}

#[derive(Debug, Clone)]
pub struct Field {
    /// `None` for a tuple field.
    pub name: Option<String>,
    pub ty: TypeExpr,
    /// The whole field's range, and its type's.
    pub range: Range,
    pub ty_range: Range,
    pub doc: Option<String>,
    pub serde: SerdeField,
    pub config: ConfigAttrs,
    pub problems: Vec<Problem>,
}

#[derive(Debug, Clone)]
pub struct Variant {
    pub name: String,
    pub range: Range,
    pub doc: Option<String>,
    pub serde: SerdeVariant,
    pub fields: Fields,
    pub problems: Vec<Problem>,
}

/// What a type's `#[serde(...)]` says about deserializing it.
#[derive(Debug, Clone, Default)]
pub struct SerdeContainer {
    pub rename_all: Option<String>,
    pub rename_all_fields: Option<String>,
    pub default: bool,
    pub transparent: bool,
    pub tag: Option<String>,
    pub content: Option<String>,
    pub untagged: bool,
}

/// What a field's `#[serde(...)]` says about deserializing it.
#[derive(Debug, Clone, Default)]
pub struct SerdeField {
    pub rename: Option<String>,
    pub default: bool,
    pub skip: bool,
    pub flatten: bool,
}

/// What a variant's `#[serde(...)]` says about deserializing it.
#[derive(Debug, Clone, Default)]
pub struct SerdeVariant {
    pub rename: Option<String>,
    pub rename_all: Option<String>,
    pub skip: bool,
}

/// A number a `#[config(...)]` bound is written as.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Num {
    Int(i128),
    Float(f64),
}

/// A field's `#[config(...)]` constraints, each with where it is written.
#[derive(Debug, Clone, Default)]
pub struct ConfigAttrs {
    pub min: Option<(Num, Range)>,
    pub max: Option<(Num, Range)>,
    pub min_len: Option<(u64, Range)>,
    pub max_len: Option<(u64, Range)>,
    pub pattern: Option<(String, Range)>,
    pub min_items: Option<(u64, Range)>,
    pub max_items: Option<(u64, Range)>,
    pub secret: Option<(String, Range)>,
}

impl ConfigAttrs {
    /// Whether the field has any constraint besides `secret`.
    pub fn constrains(&self) -> bool {
        self.min.is_some()
            || self.max.is_some()
            || self.min_len.is_some()
            || self.max_len.is_some()
            || self.pattern.is_some()
            || self.min_items.is_some()
            || self.max_items.is_some()
    }
}

/// The file's type definitions.
pub(super) fn type_table(file: &syn::File) -> TypeTable {
    let mut table = TypeTable::default();
    collect(&file.items, &[], &mut table);
    table
}

fn collect(items: &[syn::Item], module: &[String], table: &mut TypeTable) {
    table.uses.push((module.to_vec(), use_items_of(items)));
    for item in items {
        match item {
            syn::Item::Struct(s) => {
                let mut problems = Vec::new();
                let serde = container_attrs(&s.attrs, &mut problems);
                let body = Body::Struct(fields(&s.fields));
                table.defs.push(TypeDef {
                    module: module.to_vec(),
                    name: s.ident.to_string(),
                    generics: type_params(&s.generics),
                    range: range(s.ident.span()),
                    doc: doc(&s.attrs),
                    derives_deserialize: derives(&s.attrs, "Deserialize"),
                    serde,
                    problems,
                    body,
                });
            }
            syn::Item::Enum(e) => {
                let mut problems = Vec::new();
                let serde = container_attrs(&e.attrs, &mut problems);
                let variants = e.variants.iter().map(variant).collect();
                table.defs.push(TypeDef {
                    module: module.to_vec(),
                    name: e.ident.to_string(),
                    generics: type_params(&e.generics),
                    range: range(e.ident.span()),
                    doc: doc(&e.attrs),
                    derives_deserialize: derives(&e.attrs, "Deserialize"),
                    serde,
                    problems,
                    body: Body::Enum(variants),
                });
            }
            syn::Item::Type(t) => table.defs.push(TypeDef {
                module: module.to_vec(),
                name: t.ident.to_string(),
                generics: type_params(&t.generics),
                range: range(t.ident.span()),
                doc: doc(&t.attrs),
                // An alias is whatever it names: that type's derives count.
                derives_deserialize: true,
                serde: SerdeContainer::default(),
                problems: Vec::new(),
                body: Body::Alias(type_expr(&t.ty), range(t.ty.span())),
            }),
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    let mut nested = module.to_vec();
                    nested.push(m.ident.to_string());
                    collect(inner, &nested, table);
                }
            }
            _ => {}
        }
    }
}

fn type_params(generics: &syn::Generics) -> Vec<String> {
    generics
        .type_params()
        .map(|p| p.ident.to_string())
        .collect()
}

fn fields(fields: &syn::Fields) -> Fields {
    let lower = |f: &syn::Field| {
        let mut problems = Vec::new();
        let serde = field_attrs(&f.attrs, &mut problems);
        let config = config_attrs(&f.attrs, &mut problems);
        Field {
            name: f.ident.as_ref().map(|i| i.to_string()),
            ty: type_expr(&f.ty),
            range: range(f.span()),
            ty_range: range(f.ty.span()),
            doc: doc(&f.attrs),
            serde,
            config,
            problems,
        }
    };
    match fields {
        syn::Fields::Named(named) => Fields::Named(named.named.iter().map(lower).collect()),
        syn::Fields::Unnamed(unnamed) => Fields::Tuple(unnamed.unnamed.iter().map(lower).collect()),
        syn::Fields::Unit => Fields::Unit,
    }
}

fn variant(v: &syn::Variant) -> Variant {
    let mut problems = Vec::new();
    let serde = variant_attrs(&v.attrs, &mut problems);
    Variant {
        name: v.ident.to_string(),
        range: range(v.ident.span()),
        doc: doc(&v.attrs),
        serde,
        fields: fields(&v.fields),
        problems,
    }
}

/// A type as written, as a [`TypeExpr`].
pub(super) fn type_expr(ty: &syn::Type) -> TypeExpr {
    match ty {
        syn::Type::Path(p) if p.qself.is_none() => {
            let segments = p
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let args = match p.path.segments.last().map(|s| &s.arguments) {
                Some(syn::PathArguments::AngleBracketed(a)) => a
                    .args
                    .iter()
                    .filter_map(|arg| match arg {
                        syn::GenericArgument::Type(t) => Some(type_expr(t)),
                        syn::GenericArgument::Lifetime(_) => None,
                        other => Some(TypeExpr::Other(token_text(other))),
                    })
                    .collect(),
                _ => Vec::new(),
            };
            TypeExpr::Path { segments, args }
        }
        syn::Type::Reference(r) => TypeExpr::Reference(Box::new(type_expr(&r.elem))),
        syn::Type::Tuple(t) => TypeExpr::Tuple(t.elems.iter().map(type_expr).collect()),
        syn::Type::Array(a) => TypeExpr::Array(Box::new(type_expr(&a.elem))),
        syn::Type::Slice(s) => TypeExpr::Array(Box::new(type_expr(&s.elem))),
        syn::Type::Paren(p) => type_expr(&p.elem),
        syn::Type::Group(g) => type_expr(&g.elem),
        other => TypeExpr::Other(token_text(other)),
    }
}

fn token_text(t: &impl quote::ToTokens) -> String {
    t.to_token_stream().to_string()
}

/// The doc comment, as rustdoc reads it: one line per `///`, each without the
/// space after the slashes.
fn doc(attrs: &[syn::Attribute]) -> Option<String> {
    let lines: Vec<String> = attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .filter_map(|a| match &a.meta {
            syn::Meta::NameValue(nv) => match &nv.value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                }) => Some(s.value()),
                _ => None,
            },
            _ => None,
        })
        .flat_map(|s| s.lines().map(str::to_string).collect::<Vec<_>>())
        .map(|l| l.strip_prefix(' ').unwrap_or(&l).trim_end().to_string())
        .collect();
    let text = lines.join("\n").trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Whether a `#[derive(...)]` names a derive whose last segment is `name`.
fn derives(attrs: &[syn::Attribute], name: &str) -> bool {
    let mut found = false;
    for attr in attrs.iter().filter(|a| a.path().is_ident("derive")) {
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.segments.last().is_some_and(|s| s.ident == name) {
                found = true;
            }
            Ok(())
        });
    }
    found
}

/// Reads and discards whatever a meta item holds: `= value` or `(...)`.
fn skip(meta: &syn::meta::ParseNestedMeta) -> syn::Result<()> {
    if meta.input.peek(syn::Token![=]) {
        meta.value()?.parse::<syn::Expr>()?;
    } else if meta.input.peek(syn::token::Paren) {
        meta.parse_nested_meta(|inner| skip(&inner))?;
    }
    Ok(())
}

/// A string-valued serde attribute that may also be split by direction:
/// `rename = "x"` or `rename(serialize = "a", deserialize = "x")`. The
/// deserializing one is what matters.
fn deserialize_name(meta: &syn::meta::ParseNestedMeta) -> syn::Result<Option<String>> {
    if meta.input.peek(syn::Token![=]) {
        return Ok(Some(meta.value()?.parse::<syn::LitStr>()?.value()));
    }
    let mut out = None;
    if meta.input.peek(syn::token::Paren) {
        meta.parse_nested_meta(|inner| {
            if inner.path.is_ident("deserialize") {
                out = Some(inner.value()?.parse::<syn::LitStr>()?.value());
            } else {
                skip(&inner)?;
            }
            Ok(())
        })?;
    }
    Ok(out)
}

fn key(meta: &syn::meta::ParseNestedMeta) -> String {
    meta.path
        .get_ident()
        .map(|i| i.to_string())
        .unwrap_or_default()
}

fn serde_attrs(
    attrs: &[syn::Attribute],
    problems: &mut Vec<Problem>,
    mut each: impl FnMut(&str, &syn::meta::ParseNestedMeta) -> syn::Result<Option<String>>,
) {
    for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        let result = attr.parse_nested_meta(|meta| {
            let k = key(&meta);
            if let Some(problem) = each(&k, &meta)? {
                problems.push(Problem {
                    message: problem,
                    range: range(meta.path.span()),
                });
            }
            Ok(())
        });
        if let Err(e) = result {
            problems.push(Problem {
                message: format!("Encore could not read this serde attribute: {e}"),
                range: range(attr.span()),
            });
        }
    }
}

fn container_attrs(attrs: &[syn::Attribute], problems: &mut Vec<Problem>) -> SerdeContainer {
    let mut out = SerdeContainer::default();
    serde_attrs(attrs, problems, |k, meta| {
        Ok(match k {
            "rename_all" => {
                out.rename_all = deserialize_name(meta)?;
                None
            }
            "rename_all_fields" => {
                out.rename_all_fields = deserialize_name(meta)?;
                None
            }
            "default" => {
                skip(meta)?;
                out.default = true;
                None
            }
            "transparent" => {
                out.transparent = true;
                None
            }
            "tag" => {
                out.tag = Some(meta.value()?.parse::<syn::LitStr>()?.value());
                None
            }
            "content" => {
                out.content = Some(meta.value()?.parse::<syn::LitStr>()?.value());
                None
            }
            "untagged" => {
                out.untagged = true;
                None
            }
            // What changes only serializing, or only error messages, or
            // which bounds the derive writes.
            "rename" | "deny_unknown_fields" | "bound" | "crate" | "expecting" | "into" => {
                skip(meta)?;
                None
            }
            "from" | "try_from" | "remote" => {
                skip(meta)?;
                Some(format!(
                    "`serde({k})` deserializes the type through another, which Encore cannot \
                     see through: describe the value with the type it is written as"
                ))
            }
            other => {
                skip(meta)?;
                Some(format!(
                    "Encore does not support `serde({other})` in a config's type"
                ))
            }
        })
    });
    out
}

fn field_attrs(attrs: &[syn::Attribute], problems: &mut Vec<Problem>) -> SerdeField {
    let mut out = SerdeField::default();
    serde_attrs(attrs, problems, |k, meta| {
        Ok(match k {
            "rename" => {
                out.rename = deserialize_name(meta)?;
                None
            }
            "default" => {
                skip(meta)?;
                out.default = true;
                None
            }
            "skip" | "skip_deserializing" => {
                out.skip = true;
                None
            }
            "flatten" => {
                out.flatten = true;
                None
            }
            "skip_serializing" | "skip_serializing_if" | "serialize_with" | "bound" | "getter" => {
                skip(meta)?;
                None
            }
            "alias" => {
                skip(meta)?;
                Some(
                    "`serde(alias)` lets a field be written under more than one name, which a \
                     config's schema cannot say: use the one name"
                        .to_string(),
                )
            }
            "with" | "deserialize_with" => {
                skip(meta)?;
                Some(format!(
                    "`serde({k})` deserializes the field with code Encore cannot see, so it cannot \
                     say which values it accepts"
                ))
            }
            other => {
                skip(meta)?;
                Some(format!(
                    "Encore does not support `serde({other})` in a config's type"
                ))
            }
        })
    });
    out
}

fn variant_attrs(attrs: &[syn::Attribute], problems: &mut Vec<Problem>) -> SerdeVariant {
    let mut out = SerdeVariant::default();
    serde_attrs(attrs, problems, |k, meta| {
        Ok(match k {
            "rename" => {
                out.rename = deserialize_name(meta)?;
                None
            }
            "rename_all" => {
                out.rename_all = deserialize_name(meta)?;
                None
            }
            "skip" | "skip_deserializing" => {
                out.skip = true;
                None
            }
            "skip_serializing" | "serialize_with" | "bound" => {
                skip(meta)?;
                None
            }
            "alias" => {
                skip(meta)?;
                Some(
                    "`serde(alias)` lets a variant be written under more than one name, which a \
                     config's schema cannot say: use the one name"
                        .to_string(),
                )
            }
            "other" => Some(
                "`serde(other)` accepts any unknown variant, which a config's schema cannot say"
                    .to_string(),
            ),
            "untagged" => Some(
                "an untagged variant is matched by trying it, which a config's schema cannot say"
                    .to_string(),
            ),
            "with" | "deserialize_with" => {
                skip(meta)?;
                Some(format!(
                    "`serde({k})` deserializes the variant with code Encore cannot see, so it \
                     cannot say which values it accepts"
                ))
            }
            other => {
                skip(meta)?;
                Some(format!(
                    "Encore does not support `serde({other})` in a config's type"
                ))
            }
        })
    });
    out
}

fn config_attrs(attrs: &[syn::Attribute], problems: &mut Vec<Problem>) -> ConfigAttrs {
    let mut out = ConfigAttrs::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("config")) {
        let result = attr.parse_nested_meta(|meta| {
            let k = key(&meta);
            let at = range(meta.path.span());
            let count = |meta: &syn::meta::ParseNestedMeta| -> syn::Result<u64> {
                meta.value()?.parse::<syn::LitInt>()?.base10_parse::<u64>()
            };
            match k.as_str() {
                "min" => out.min = Some((number(&meta)?, at)),
                "max" => out.max = Some((number(&meta)?, at)),
                "min_len" => out.min_len = Some((count(&meta)?, at)),
                "max_len" => out.max_len = Some((count(&meta)?, at)),
                "min_items" => out.min_items = Some((count(&meta)?, at)),
                "max_items" => out.max_items = Some((count(&meta)?, at)),
                "pattern" => {
                    let lit = meta.value()?.parse::<syn::LitStr>()?;
                    out.pattern = Some((lit.value(), range(lit.span())));
                }
                "secret" => {
                    let lit = meta.value()?.parse::<syn::LitStr>()?;
                    out.secret = Some((lit.value(), range(lit.span())));
                }
                other => {
                    skip(&meta)?;
                    problems.push(Problem {
                        message: format!(
                            "`{other}` is not a config constraint: the constraints are `min`, \
                             `max`, `min_len`, `max_len`, `pattern`, `min_items`, `max_items` \
                             and `secret`"
                        ),
                        range: at,
                    });
                }
            }
            Ok(())
        });
        if let Err(e) = result {
            problems.push(Problem {
                message: format!("Encore could not read this attribute: {e}"),
                range: range(attr.span()),
            });
        }
    }
    out
}

/// A bound: an integer or float literal, possibly negated.
fn number(meta: &syn::meta::ParseNestedMeta) -> syn::Result<Num> {
    let expr: syn::Expr = meta.value()?.parse()?;
    let (negative, lit) = match &expr {
        syn::Expr::Unary(syn::ExprUnary {
            op: syn::UnOp::Neg(_),
            expr,
            ..
        }) => (true, expr.as_ref()),
        e => (false, e),
    };
    let syn::Expr::Lit(syn::ExprLit { lit, .. }) = lit else {
        return Err(syn::Error::new(expr.span(), "expected a number"));
    };
    match lit {
        syn::Lit::Int(i) => {
            let n: i128 = i.base10_parse()?;
            Ok(Num::Int(if negative { -n } else { n }))
        }
        syn::Lit::Float(f) => {
            let n: f64 = f.base10_parse()?;
            Ok(Num::Float(if negative { -n } else { n }))
        }
        _ => Err(syn::Error::new(lit.span(), "expected a number")),
    }
}
