//! Metric label types: the struct a metric group's type argument names,
//! resolved through the Go semantic layer, whose fields are its labels.
//!
//! A label is keyed as the SDK keys it: the field's name in snake_case
//! (`HTTPStatus` is `http_status`). Its description is the field's doc
//! comment, else its line comment.

use std::sync::Arc;

use encore_goparser::flat::{Ast, Decl, Expr, FieldId, Spec};
use encore_gotypes::items::DeclSyntax;
use encore_gotypes::{Basic, Def, DefKind, PkgVariant, Resolution, TyKind};

use crate::Db;
use crate::ir::{LabelValue, MetricLabel, SymbolRef};
use crate::queries::{ParsedModule, SourceFile, Workspace, parse};

use super::ids::comment_text;
use super::queries::go_file_context;

/// The labels of the struct `target` names, seen from `file`; why not, when
/// it names none or one with a field that cannot be a label.
pub fn metric_labels(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    target: &SymbolRef,
) -> Result<Vec<MetricLabel>, String> {
    let name = match target {
        SymbolRef::Local(name) | SymbolRef::Import { name, .. } => name,
    };
    let context = go_file_context(db, ws).context_of(file.file_id(db));
    match (context, ws.go(db)) {
        (Some((pkg, gf)), Some(gws)) => {
            let def = match target {
                SymbolRef::Local(name) => {
                    let scope = encore_gotypes::file_scope(db, gws, pkg, gf);
                    match encore_gotypes::resolve_name(db, gws, pkg, scope, name) {
                        Resolution::Def(def) => Some(def),
                        _ => None,
                    }
                }
                SymbolRef::Import { specifier, name } => encore_gotypes::package_by_path(
                    db,
                    gws,
                    Arc::from(specifier.as_str()),
                    PkgVariant::Normal,
                )
                .and_then(|p| {
                    encore_gotypes::package_scope(db, p)
                        .get(name.as_str())
                        .copied()
                }),
            };
            let Some(def) = def.filter(|d| d.key(db).kind == DefKind::Type) else {
                return Err(format!("`{name}` is not a visible type in this package"));
            };
            let ty = encore_gotypes::def_type(db, def);
            if !matches!(
                encore_gotypes::underlying(db, ty).kind(db),
                TyKind::Struct(_)
            ) {
                return Err(format!("`{name}` is not a struct type"));
            }
            let mut values = Vec::new();
            for field in encore_gotypes::own_fields(db, ty) {
                if field.embedded {
                    return Err(format!(
                        "metric label struct `{name}` cannot embed `{}`; declare label fields directly",
                        field.name
                    ));
                }
                let Some(value) = label_value(db, field.ty) else {
                    return Err(format!(
                        "label `{}` of `{name}` is not a string, a bool or an integer",
                        field.name
                    ));
                };
                values.push((field.name.clone(), value));
            }
            let def = struct_def(db, def);
            let decl = encore_gotypes::parse(db, def.file(db)).file;
            let ast = decl
                .as_deref()
                .ok_or_else(|| format!("`{name}` is not a struct type"))?;
            let fields = struct_fields(ast, &def.key(db).name)
                .ok_or_else(|| format!("`{name}` is not a struct type"))?;
            let mut labels = labels(ast, fields, name)?;
            // The fields in declaration order, as `labels` keys them.
            for (label, (_, value)) in labels.iter_mut().zip(values) {
                label.value = Some(value);
            }
            Ok(labels)
        }
        // A file outside any known module: its own declarations.
        _ => {
            let Some(ParsedModule::Go(module)) = parse(db, file) else {
                return Err(format!("`{name}` is not a visible type in this package"));
            };
            let SymbolRef::Local(name) = target else {
                return Err(format!("`{name}` is not a visible type in this package"));
            };
            let fields = struct_fields(&module.file, name)
                .ok_or_else(|| format!("`{name}` is not a struct type of this file"))?;
            labels(&module.file, fields, name)
        }
    }
}

/// What a field of type `ty` is as a label, if it can be one: a string, a
/// bool or an integer, or a type defined as one.
fn label_value(db: &dyn Db, ty: encore_gotypes::Ty<'_>) -> Option<LabelValue> {
    match encore_gotypes::underlying(db, ty).kind(db) {
        TyKind::Basic(Basic::String) => Some(LabelValue::String),
        TyKind::Basic(Basic::Bool) => Some(LabelValue::Bool),
        TyKind::Basic(
            Basic::Int
            | Basic::Int8
            | Basic::Int16
            | Basic::Int32
            | Basic::Int64
            | Basic::Uint
            | Basic::Uint8
            | Basic::Uint16
            | Basic::Uint32
            | Basic::Uint64,
        ) => Some(LabelValue::Int),
        _ => None,
    }
}

/// The type declaration whose right-hand side is the struct `def` is
/// defined as: `def`'s own, or that of the type it is defined as or aliases,
/// followed (`type Outcome Base`).
fn struct_def<'db>(db: &'db dyn Db, mut def: Def<'db>) -> Def<'db> {
    // Bounds a cycle, which `underlying` has already reported as no struct.
    for _ in 0..16 {
        let DeclSyntax::Type(t) = &**def.syntax(db) else {
            break;
        };
        let params: Vec<Arc<str>> = t.type_params.iter().map(|p| p.name.clone()).collect();
        let rhs = encore_gotypes::ty::lower_type_expr(db, def, &params, &t.rhs);
        match rhs.kind(db) {
            TyKind::Named { def: next, .. } => def = next,
            _ => break,
        }
    }
    def
}

/// The fields of the struct type `name` a file declares.
fn struct_fields<'a>(ast: &'a Ast, name: &str) -> Option<&'a [FieldId]> {
    ast.list(ast.file.decls).iter().find_map(|&decl| {
        let Decl::Gen(gen_decl) = ast.decl(decl) else {
            return None;
        };
        ast.list(gen_decl.specs).iter().find_map(|&spec| {
            let Spec::Type(ts) = ast.spec(spec) else {
                return None;
            };
            if ast.str(ts.name.name) != name {
                return None;
            }
            match ast.expr(ts.typ?) {
                Expr::Struct(st) => Some(ast.list(ast.field_list(st.fields).list)),
                _ => None,
            }
        })
    })
}

/// A label per named field, described by its comments.
fn labels(ast: &Ast, fields: &[FieldId], name: &str) -> Result<Vec<MetricLabel>, String> {
    let mut labels: Vec<MetricLabel> = Vec::new();
    for &field in fields {
        let field = ast.field(field);
        let names = ast.list(field.names);
        if names.is_empty() {
            return Err(format!(
                "metric label struct `{name}` cannot embed other types; declare label fields directly"
            ));
        }
        let description = comment_text(ast, field.doc).or_else(|| comment_text(ast, field.comment));
        for ident in names {
            let key = snake_case(ast.str(ident.name));
            if labels.iter().any(|l| l.key == key) {
                return Err(format!("two labels of `{name}` are named `{key}`"));
            }
            labels.push(MetricLabel {
                key,
                description: description.clone(),
                value: None,
            });
        }
    }
    Ok(labels)
}

/// A Go field name in snake_case, as the SDK keys a label: `UserID` is
/// `user_id`, `HTTPStatus` `http_status`.
pub fn snake_case(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        if c.is_uppercase() && i > 0 {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev.is_lowercase() || prev.is_numeric() || prev.is_uppercase() && next_lower {
                out.push('_');
            }
        }
        out.extend(c.to_lowercase());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::snake_case;

    #[test]
    fn snake_case_matches_the_sdk() {
        for (name, key) in [
            ("Method", "method"),
            ("HTTPStatus", "http_status"),
            ("UserID", "user_id"),
            ("ID", "id"),
            ("region", "region"),
            ("Tier2Plan", "tier2_plan"),
            ("already_ok", "already_ok"),
        ] {
            assert_eq!(snake_case(name), key);
        }
    }
}
