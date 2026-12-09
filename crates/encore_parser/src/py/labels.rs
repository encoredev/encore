//! Metric label types: the `TypedDict` classes and dataclasses a module
//! declares, and the one a metric group names, resolved across modules as a
//! Bind is (see [`super::uses`]).

use std::collections::BTreeMap;

use ruff_python_ast::{Expr, Stmt};

use crate::Db;
use crate::ir::{LabelValue, MetricLabel, SymbolRef};
use crate::queries::{FileRole, SourceFile, StructuralModule, Workspace, structure};

use super::deps::{resolve_import, split_specifier};
use super::usage::module_symbol;
use super::uses::reimport_of;

/// A module-scope class that is, or may be, a label type.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct LabelClass {
    /// A label per annotated field of its own.
    labels: Vec<MetricLabel>,
    /// Its bases other than `TypedDict`, as its module names them: those
    /// that are label types give their labels first.
    bases: Vec<SymbolRef>,
    /// Whether it is a label type whatever its bases: a dataclass, or a
    /// class deriving from `TypedDict`.
    direct: bool,
}

/// The module-scope classes of `body` that are, or may be through a base,
/// `TypedDict` classes or dataclasses, by name: a label per annotated field
/// (a dataclass's `ClassVar`s are none), keyed by its name in snake_case,
/// described by the string that follows it.
pub(super) fn label_types(body: &[Stmt]) -> BTreeMap<String, LabelClass> {
    let mut out = BTreeMap::new();
    for stmt in body {
        let Stmt::ClassDef(class) = stmt else {
            continue;
        };
        let dataclass = class
            .decorator_list
            .iter()
            .any(|d| is_dataclass(&d.expression));
        let mut direct = dataclass;
        let mut bases = Vec::new();
        for base in class.bases() {
            match base {
                Expr::Name(n) if n.id.as_str() == "TypedDict" => direct = true,
                Expr::Attribute(a) if a.attr.as_str() == "TypedDict" => direct = true,
                _ => {
                    if let Some(base) = dotted(base).and_then(|s| module_symbol(body, &s)) {
                        bases.push(base);
                    }
                }
            }
        }
        if !direct && bases.is_empty() {
            continue;
        }
        let mut labels = Vec::new();
        let mut fields = class.body.iter().peekable();
        while let Some(field) = fields.next() {
            let Stmt::AnnAssign(a) = field else {
                continue;
            };
            let Expr::Name(target) = a.target.as_ref() else {
                continue;
            };
            if dataclass && is_class_var(&a.annotation) {
                continue;
            }
            let description = match fields.peek() {
                Some(Stmt::Expr(e)) => match e.value.as_ref() {
                    Expr::StringLiteral(s) => doc_text(s.value.to_str()),
                    _ => None,
                },
                _ => None,
            };
            labels.push(MetricLabel {
                key: snake_case(target.id.as_str()),
                description,
                value: label_value(&a.annotation),
            });
        }
        out.insert(
            class.name.to_string(),
            LabelClass {
                labels,
                bases,
                direct,
            },
        );
    }
    out
}

/// A name/attribute chain as dotted segments.
fn dotted(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Name(n) => Some(vec![n.id.to_string()]),
        Expr::Attribute(a) => {
            let mut segs = dotted(&a.value)?;
            segs.push(a.attr.to_string());
            Some(segs)
        }
        _ => None,
    }
}

/// What a field annotated `annotation` is as a label: `str`, `int`, `bool`,
/// or a `Literal` of one of them. `None` for any other annotation.
fn label_value(annotation: &Expr) -> Option<LabelValue> {
    let name = match annotation {
        Expr::Name(n) => n.id.as_str(),
        Expr::Attribute(a) => a.attr.as_str(),
        Expr::Subscript(s) => {
            let literal = match s.value.as_ref() {
                Expr::Name(n) => n.id.as_str() == "Literal",
                Expr::Attribute(a) => a.attr.as_str() == "Literal",
                _ => false,
            };
            if !literal {
                return None;
            }
            let elts: Vec<&Expr> = match s.slice.as_ref() {
                Expr::Tuple(t) => t.elts.iter().collect(),
                one => vec![one],
            };
            let mut values = elts.into_iter().map(|e| match e {
                Expr::StringLiteral(_) => Some(LabelValue::String),
                Expr::BooleanLiteral(_) => Some(LabelValue::Bool),
                Expr::NumberLiteral(_) => Some(LabelValue::Int),
                _ => None,
            });
            let first = values.next().flatten();
            return first.filter(|_| values.all(|v| v == first));
        }
        _ => return None,
    };
    match name {
        "str" => Some(LabelValue::String),
        "int" => Some(LabelValue::Int),
        "bool" => Some(LabelValue::Bool),
        _ => None,
    }
}

/// Whether `decorator` is `dataclass`, `dataclasses.dataclass`, or a call of
/// either.
fn is_dataclass(decorator: &Expr) -> bool {
    match decorator {
        Expr::Call(c) => is_dataclass(&c.func),
        Expr::Name(n) => n.id.as_str() == "dataclass",
        Expr::Attribute(a) => a.attr.as_str() == "dataclass",
        _ => false,
    }
}

/// Whether `annotation` is `ClassVar`, bare or subscripted.
fn is_class_var(annotation: &Expr) -> bool {
    match annotation {
        Expr::Subscript(s) => is_class_var(&s.value),
        Expr::Name(n) => n.id.as_str() == "ClassVar",
        Expr::Attribute(a) => a.attr.as_str() == "ClassVar",
        _ => false,
    }
}

/// A docstring's text, each line trimmed.
fn doc_text(s: &str) -> Option<String> {
    let text = s.lines().map(str::trim).collect::<Vec<_>>().join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// `key` in snake_case, as the SDK keys a label: an underscore where a word
/// starts with a capital (`regionName`, `HTTPStatus`), then lowercase.
pub fn snake_case(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    let mut out = String::with_capacity(key.len() + 4);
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

/// The classes a Python module declares that are, or may be through a base,
/// `TypedDict` classes or dataclasses, by name. Read from the structural
/// module, which a docstring's edit changes too.
#[salsa::tracked(returns(ref))]
pub fn py_file_label_types(db: &dyn Db, file: SourceFile) -> BTreeMap<String, LabelClass> {
    match structure(db, file) {
        Some(StructuralModule::Py(module)) => label_types(module.body()),
        _ => BTreeMap::new(),
    }
}

/// The labels of the `TypedDict` or dataclass `target` names, seen from
/// `file`. `None` if
/// it names none.
pub fn metric_labels(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    target: &SymbolRef,
) -> Option<Vec<MetricLabel>> {
    resolve(db, ws, file, target, 0)
}

fn resolve(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    target: &SymbolRef,
    depth: u32,
) -> Option<Vec<MetricLabel>> {
    // Bounds re-imports and base chains, cycles among them too.
    if depth >= 8 {
        return None;
    }
    let (declaring, name) = match target {
        SymbolRef::Local(name) => (file, name),
        SymbolRef::Import { specifier, name } => {
            let (level, module) = split_specifier(specifier);
            let declaring = resolve_import(db, ws, file, level, module)?.module;
            if !py_file_label_types(db, declaring).contains_key(name) {
                // A re-import of the name is the same class: follow it.
                let reexport = reimport_of(db, declaring, name)?;
                return resolve(db, ws, declaring, &reexport, depth + 1);
            }
            (declaring, name)
        }
    };
    let class = py_file_label_types(db, declaring).get(name)?;
    let mut labels = Vec::new();
    let mut is_label_type = class.direct;
    for base in &class.bases {
        if let Some(inherited) = resolve(db, ws, declaring, base, depth + 1) {
            labels.extend(inherited);
            is_label_type = true;
        }
    }
    if !is_label_type {
        return None;
    }
    labels.extend(class.labels.iter().cloned());
    Some(labels)
}

/// Why the labels of label type `name` cannot be recorded: two keyed alike.
pub fn duplicate_key(labels: &[MetricLabel], name: &str) -> Option<String> {
    labels.iter().enumerate().find_map(|(i, label)| {
        labels[..i]
            .iter()
            .any(|l| l.key == label.key)
            .then(|| format!("two labels of `{name}` are named `{}`", label.key))
    })
}

/// The Python files of the workspace declaring a label type named `name`,
/// for an error to point at.
pub fn label_type_files(db: &dyn Db, ws: Workspace, name: &str) -> Vec<String> {
    ws.files(db)
        .iter()
        .filter(|f| f.role(db) == FileRole::Python)
        .filter(|f| resolve(db, ws, **f, &SymbolRef::Local(name.to_string()), 0).is_some())
        .map(|f| f.path(db).clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::snake_case;

    #[test]
    fn keys_are_snake_case() {
        for (key, snake) in [
            ("region", "region"),
            ("region_name", "region_name"),
            ("regionName", "region_name"),
            ("HTTPStatus", "http_status"),
            ("userID", "user_id"),
            ("status2xx", "status2xx"),
            ("v2Name", "v2_name"),
        ] {
            assert_eq!(snake_case(key), snake, "{key}");
        }
    }
}
