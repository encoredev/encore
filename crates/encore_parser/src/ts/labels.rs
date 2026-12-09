//! Metric label types: the interface or type alias a metric group names as
//! its type argument (`new CounterGroup<Outcome>("…")`), resolved through
//! `encore_tstypes`. Each field is a label, keyed as the SDK keys it: the
//! field's name in snake_case. A `number` label is an integer: the SDK
//! floors its values.

use std::sync::Arc;

use encore_tstypes::{
    Basic, DeclKind, Lit, RefName, Resolution, TyKind, concrete, module_exports, resolve_module,
    resolve_type_name, type_of_def,
};

use crate::Db;
use crate::ir::{LabelValue, MetricLabel, SymbolRef};
use crate::queries::{SourceFile, Workspace};

/// The labels of the type `target` names, seen from `file`; why it names
/// no label type otherwise.
pub fn metric_labels(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    target: &SymbolRef,
) -> Result<Vec<MetricLabel>, String> {
    let name = match target {
        SymbolRef::Local(name) | SymbolRef::Import { name, .. } => name,
    };
    let unresolved = || format!("`{name}` names no interface or type alias");
    let tsws = ws.ts(db).ok_or_else(unresolved)?;
    let module = crate::ts_workspace::app_module(db, tsws, file).ok_or_else(unresolved)?;
    let def = match target {
        SymbolRef::Local(name) => {
            match resolve_type_name(db, tsws, module, RefName::plain(&**name)) {
                Resolution::Def(def) => def,
                _ => return Err(unresolved()),
            }
        }
        SymbolRef::Import { specifier, name } => {
            let target = resolve_module(db, tsws, module, Arc::from(specifier.as_str()))
                .ok_or_else(unresolved)?;
            *module_exports(db, tsws, target)
                .names
                .get(name.as_str())
                .ok_or_else(unresolved)?
        }
    };
    if !matches!(
        def.decl(db).map(|d| &d.kind),
        Some(DeclKind::Interface { .. } | DeclKind::TypeAlias { .. })
    ) {
        return Err(unresolved());
    }
    let TyKind::Object(obj) = concrete(db, tsws, type_of_def(db, tsws, def)).kind(db) else {
        return Err(format!("`{name}` is not an object type"));
    };
    let labels = obj
        .fields
        .iter()
        .map(|field| {
            if field.optional {
                return Err(format!(
                    "label `{}` of `{name}` is optional: every label has a value",
                    field.name
                ));
            }
            let Some(value) = label_value(db, tsws, concrete(db, tsws, field.typ)) else {
                return Err(format!(
                    "label `{}` of `{name}` is not a string, number or boolean",
                    field.name
                ));
            };
            Ok(MetricLabel {
                key: snake_case(&field.name),
                description: field.doc.as_deref().map(str::to_string),
                value,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    for (i, label) in labels.iter().enumerate() {
        if labels[..i].iter().any(|l| l.key == label.key) {
            return Err(format!("two labels of `{name}` are named `{}`", label.key));
        }
    }
    Ok(labels)
}

/// What `t` is as a label, if it can be one: a string, number or boolean, or
/// a union of their literals. `Some(None)` for a union of more than one.
fn label_value<'db>(
    db: &'db dyn Db,
    tsws: encore_tstypes::TsWorkspace,
    t: encore_tstypes::Ty<'db>,
) -> Option<Option<LabelValue>> {
    match t.kind(db) {
        TyKind::Basic(Basic::String) | TyKind::Literal(Lit::Str(_)) => {
            Some(Some(LabelValue::String))
        }
        // The SDK floors a number label's values.
        TyKind::Basic(Basic::Number) | TyKind::Literal(Lit::Num(_)) => Some(Some(LabelValue::Int)),
        TyKind::Basic(Basic::Boolean) | TyKind::Literal(Lit::Bool(_)) => {
            Some(Some(LabelValue::Bool))
        }
        TyKind::Union(parts) => {
            let mut values = parts
                .into_iter()
                .map(|p| label_value(db, tsws, concrete(db, tsws, p)))
                .collect::<Option<Vec<_>>>()?
                .into_iter();
            let first = values.next().flatten();
            Some(first.filter(|_| values.all(|v| v == first)))
        }
        _ => None,
    }
}

/// The SDK's label key for a field: `statusCode` is `status_code`,
/// `HTTPStatus` `http_status`.
pub fn snake_case(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            if prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next_lower)
            {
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
        for (field, key) in [
            ("method", "method"),
            ("statusCode", "status_code"),
            ("HTTPStatus", "http_status"),
            ("aBCDe", "a_bc_de"),
            ("v2Name", "v2_name"),
            ("already_snake", "already_snake"),
        ] {
            assert_eq!(snake_case(field), key, "{field}");
        }
    }
}
