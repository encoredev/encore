//! Metric label types: the `#[derive(Labels)]` structs a file declares, and
//! the one a metric group names, resolved through its crate's module tree as a
//! Bind is (see [`super::uses`]).

use std::collections::BTreeMap;

use syn::ext::IdentExt;

use crate::Db;
use crate::ir::{LabelValue, MetricLabel, SymbolRef};
use crate::queries::{ParsedModule, SourceFile, Workspace, parse};

use super::deps::rs_module_tree;
use super::ids::doc_text;

/// A label type a file declares: a `#[derive(Labels)]` struct, or a type
/// with a hand-written `impl Labels`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelType {
    /// Its name, with the inline modules it is declared in: `inner::Outcome`.
    pub name: String,
    /// A label per field, keyed as the derive keys it: by the field's name,
    /// without the `r#` of a raw one. `None` for a hand-written
    /// `impl Labels`, whose labels its code alone knows.
    pub labels: Option<Vec<MetricLabel>>,
}

/// The file's label types, its inline modules' too.
pub(super) fn label_types(file: &syn::File) -> Vec<LabelType> {
    let mut out = Vec::new();
    collect(&file.items, "", &mut out);
    out
}

fn collect(items: &[syn::Item], module: &str, out: &mut Vec<LabelType>) {
    for item in items {
        match item {
            syn::Item::Struct(s) if derives_labels(&s.attrs) => {
                let syn::Fields::Named(fields) = &s.fields else {
                    continue;
                };
                let labels = fields
                    .named
                    .iter()
                    .filter_map(|field| {
                        Some(MetricLabel {
                            key: field.ident.as_ref()?.unraw().to_string(),
                            description: doc_text(&field.attrs),
                            value: label_value(&field.ty),
                        })
                    })
                    .collect();
                out.push(LabelType {
                    name: format!("{module}{}", s.ident),
                    labels: Some(labels),
                });
            }
            syn::Item::Impl(imp) => {
                let implements_labels = imp
                    .trait_
                    .as_ref()
                    .and_then(|(_, path, _)| path.segments.last())
                    .is_some_and(|s| s.ident == "Labels");
                let syn::Type::Path(ty) = imp.self_ty.as_ref() else {
                    continue;
                };
                if let (true, Some(last)) = (implements_labels, ty.path.segments.last()) {
                    out.push(LabelType {
                        name: format!("{module}{}", last.ident),
                        labels: None,
                    });
                }
            }
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    collect(inner, &format!("{module}{}::", m.ident), out);
                }
            }
            _ => {}
        }
    }
}

/// What a field of type `ty` is as a label: a string (`&str`, `String`,
/// `char`), an integer or a `bool`. `None` for any other type, which
/// implements `LabelValue` its own way.
fn label_value(ty: &syn::Type) -> Option<LabelValue> {
    match ty {
        syn::Type::Reference(r) => label_value(&r.elem),
        syn::Type::Paren(p) => label_value(&p.elem),
        syn::Type::Path(p) if p.qself.is_none() => {
            match p.path.segments.last()?.ident.to_string().as_str() {
                "str" | "String" | "char" => Some(LabelValue::String),
                "bool" => Some(LabelValue::Bool),
                "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64"
                | "u128" | "usize" => Some(LabelValue::Int),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether `#[derive(…)]` lists `Labels`, by any path.
fn derives_labels(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("derive"))
        .any(|a| {
            a.parse_args_with(
                syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|paths| {
                paths
                    .iter()
                    .any(|p| p.segments.last().is_some_and(|s| s.ident == "Labels"))
            })
        })
}

/// The `#[derive(Labels)]` structs a Rust file declares, by name with
/// their inline modules, with their labels. Read from the parse, which a doc
/// comment's edit changes too.
#[salsa::tracked(returns(ref))]
pub fn rs_file_label_types(db: &dyn Db, file: SourceFile) -> BTreeMap<String, Vec<MetricLabel>> {
    match parse(db, file) {
        Some(ParsedModule::Rs(module)) => module
            .label_types
            .iter()
            .filter_map(|t| Some((t.name.clone(), t.labels.clone()?)))
            .collect(),
        _ => BTreeMap::new(),
    }
}

/// The types a Rust file implements `Labels` for by hand, by name with their
/// inline modules.
#[salsa::tracked(returns(ref))]
pub fn rs_file_hand_label_types(db: &dyn Db, file: SourceFile) -> Vec<String> {
    match parse(db, file) {
        Some(ParsedModule::Rs(module)) => module
            .label_types
            .iter()
            .filter(|t| t.labels.is_none())
            .map(|t| t.name.clone())
            .collect(),
        _ => Vec::new(),
    }
}

/// The `#[derive(Labels)]` struct `name` of `file`: declared at its top
/// level, or else the one of that name in an inline module. A path through
/// inline modules resolves to their file alone (see [`super::uses`]).
fn file_label_type(db: &dyn Db, file: SourceFile, name: &str) -> Option<Vec<MetricLabel>> {
    let types = rs_file_label_types(db, file);
    if let Some(labels) = types.get(name) {
        return Some(labels.clone());
    }
    let suffix = format!("::{name}");
    let mut nested = types.iter().filter(|(n, _)| n.ends_with(&suffix));
    match (nested.next(), nested.next()) {
        (Some((_, labels)), None) => Some(labels.clone()),
        _ => None,
    }
}

/// The labels of the `#[derive(Labels)]` struct `target` names, seen from
/// `file`. `None` if it names none.
pub fn metric_labels(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    target: &SymbolRef,
) -> Option<Vec<MetricLabel>> {
    // A path through the file's own inline modules: `labels::Outcome`.
    if let SymbolRef::Import { specifier, name } = target {
        let module = specifier.strip_prefix("self::").unwrap_or(specifier);
        if let Some(labels) = rs_file_label_types(db, file).get(&format!("{module}::{name}")) {
            return Some(labels.clone());
        }
    }
    let loc = rs_module_tree(db, ws).files.get(file.path(db)).cloned();
    super::uses::resolve(db, ws, file, loc.as_ref(), target, 0, &file_label_type)
}

/// The files of the workspace declaring a `#[derive(Labels)]` struct named
/// `name`, for an error to point at.
pub fn label_type_files(db: &dyn Db, ws: Workspace, name: &str) -> Vec<String> {
    ws.files(db)
        .iter()
        .filter(|f| file_label_type(db, **f, name).is_some())
        .map(|f| f.path(db).clone())
        .collect()
}

/// The files of the workspace implementing `Labels` by hand for a type named
/// `name`, for an error to point at.
pub fn hand_label_type_files(db: &dyn Db, ws: Workspace, name: &str) -> Vec<String> {
    let suffix = format!("::{name}");
    ws.files(db)
        .iter()
        .filter(|f| {
            rs_file_hand_label_types(db, **f)
                .iter()
                .any(|n| n == name || n.ends_with(&suffix))
        })
        .map(|f| f.path(db).clone())
        .collect()
}
