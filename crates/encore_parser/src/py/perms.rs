//! The permission a Python reference asks for (ADR 0006): `bucket.ref(P)`,
//! `topic.ref(P)`.
//!
//! `ref` takes one permission. `P` names, through the module's imports, either
//! a permission `Protocol` of the SDK (`objects.Uploader`, `pubsub.Publisher`,
//! possibly with its message type, `pubsub.Publisher[Signup]`) or a `Protocol`
//! class of the app that combines them — Python has no intersection type, so a
//! declared `Protocol` is how a reference asks for several:
//!
//! ```python
//! class Cleaner(objects.Lister, objects.Remover, Protocol): ...
//!
//! cleaner = uploads.ref(Cleaner)
//! ```
//!
//! A combination's bases are resolved the same way, recursively, in the module
//! declaring it; it may list only permissions, other combinations and
//! `Protocol`, and its body may hold only `...`, `pass` or a docstring. Nothing
//! here is specific to a kind: which permissions a kind has is
//! [`super::uses::PY_TABLES`]'s `perms`.

use std::collections::BTreeSet;
use std::sync::Arc;

use ruff_python_ast::{Expr, Stmt, StmtClassDef};

use crate::Db;
use crate::ir::{PermExpr, PermSet, SdkName, SymbolRef};
use crate::queries::{SourceFile, StructuralModule, Workspace, structure};

use super::deps::{resolve_import, split_specifier};
use super::parse::ParsedPyModule;
use super::usage::module_symbol;
use super::uses::reimport_of;

/// What a reference's argument may be, for the diagnostics that reject it.
pub(super) const NOT_A_PERMISSION: &str = "a reference's argument must be a permission of the \
    SDK (`objects.Uploader`, `pubsub.Publisher`, …) or a `Protocol` class of the app combining \
    only them, declared as `class Name(objects.Uploader, objects.Lister, Protocol): ...`";

/// How deep a chain of combinations, imports and re-imports is followed.
const MAX_DEPTH: u32 = 16;

/// The modules whose `Protocol` a combination may list among its bases.
const PROTOCOL_MODULES: &[&str] = &["typing", "typing_extensions"];

/// The SDK's permissions `expr`, a reference's argument in `file`, asks for —
/// or why it names none.
pub(super) fn ref_perms(db: &dyn Db, ws: Workspace, file: SourceFile, expr: &PermExpr) -> PermSet {
    let (qualifier, name) = match expr {
        PermExpr::Name { qualifier, name } => (qualifier.as_deref(), name.as_str()),
        PermExpr::Intersection(parts) => {
            let written: Vec<String> = parts.iter().map(written).collect();
            return PermSet::Invalid(format!(
                "a reference takes one permission: to ask for several, declare \
                 `class Name({}, Protocol): ...` and pass `Name`",
                written.join(", ")
            ));
        }
        PermExpr::Unsupported => return PermSet::Invalid(NOT_A_PERMISSION.to_string()),
    };
    let segments: Vec<String> = qualifier
        .into_iter()
        .flat_map(|q| q.split('.'))
        .map(str::to_string)
        .chain(std::iter::once(name.to_string()))
        .collect();
    let mut expander = Expander {
        db,
        ws,
        seen: BTreeSet::new(),
        out: Vec::new(),
    };
    let what = format!("`{}`", written(expr));
    let result = match module(db, file).and_then(|m| module_symbol(m.body(), &segments)) {
        Some(symbol) => expander.symbol(file, symbol, &what, 0),
        None => Err(not_a_permission(&what)),
    };
    match result {
        Ok(()) if expander.out.is_empty() => {
            PermSet::Invalid("reference does not specify any permissions".to_string())
        }
        Ok(()) => {
            let mut out = expander.out;
            out.sort();
            out.dedup();
            PermSet::Perms(out)
        }
        Err(reason) => PermSet::Invalid(reason),
    }
}

/// A permission as the app wrote it, for diagnostics.
fn written(expr: &PermExpr) -> String {
    match expr {
        PermExpr::Name {
            qualifier: Some(q),
            name,
        } => format!("{q}.{name}"),
        PermExpr::Name {
            qualifier: None,
            name,
        } => name.clone(),
        PermExpr::Intersection(parts) => parts.iter().map(written).collect::<Vec<_>>().join(", "),
        PermExpr::Unsupported => "…".to_string(),
    }
}

/// `what`, as a diagnostic names it (`` `Notifier` ``, `` `Notifier`'s base
/// `Topic` ``), is not a permission.
fn not_a_permission(what: &str) -> String {
    format!("{what} is not a permission: {NOT_A_PERMISSION}")
}

/// A module, for its top-level statements; positions aside.
fn module(db: &dyn Db, file: SourceFile) -> Option<Arc<ParsedPyModule>> {
    match structure(db, file) {
        Some(StructuralModule::Py(module)) => Some(module),
        _ => None,
    }
}

/// Whether an import specifier is the SDK's: `encore` or a module of it.
fn is_sdk(specifier: &str) -> bool {
    specifier == "encore" || specifier.starts_with("encore.")
}

struct Expander<'a> {
    db: &'a dyn Db,
    ws: Workspace,
    /// The combinations already expanded, by module path and class name: a
    /// class reached twice (`class C(A, B)`, both listing `P`) adds nothing.
    seen: BTreeSet<(String, String)>,
    out: Vec<SdkName>,
}

impl Expander<'_> {
    /// Expands what `symbol` names in `file`: an SDK permission, or a class of
    /// the app combining them. `what` is how a diagnostic names it.
    fn symbol(
        &mut self,
        file: SourceFile,
        symbol: SymbolRef,
        what: &str,
        depth: u32,
    ) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(not_a_permission(what));
        }
        match symbol {
            SymbolRef::Import { specifier, name } if is_sdk(&specifier) => {
                // Whether it is a permission, and one of the reference's kind,
                // is the usage tables' to say.
                self.out.push(SdkName::new(specifier, name));
                Ok(())
            }
            SymbolRef::Import { specifier, name } => {
                let (level, module) = split_specifier(&specifier);
                let Some(declaring) = resolve_import(self.db, self.ws, file, level, module) else {
                    return Err(not_a_permission(what));
                };
                self.class(declaring.module, &name, what, depth + 1)
            }
            SymbolRef::Local(name) => self.class(file, &name, what, depth + 1),
        }
    }

    /// Expands the module-level class `name` of `file`, or follows the import
    /// it re-imports the name by.
    fn class(
        &mut self,
        file: SourceFile,
        name: &str,
        what: &str,
        depth: u32,
    ) -> Result<(), String> {
        let Some(module) = module(self.db, file) else {
            return Err(not_a_permission(what));
        };
        // The last binding wins, as when Python runs the module.
        let class = module.body().iter().rev().find_map(|stmt| match stmt {
            Stmt::ClassDef(c) if c.name.as_str() == name => Some(c),
            _ => None,
        });
        let Some(class) = class else {
            return match reimport_of(self.db, file, name) {
                Some(reimport) => self.symbol(file, reimport, what, depth + 1),
                None => Err(not_a_permission(what)),
            };
        };
        if !self
            .seen
            .insert((file.path(self.db).clone(), name.to_string()))
        {
            return Ok(());
        }
        self.combination(file, module.body(), class, depth)
    }

    /// Expands a class that must combine permissions: its bases, each a
    /// permission, another combination or `Protocol`.
    fn combination(
        &mut self,
        file: SourceFile,
        body: &[Stmt],
        class: &StmtClassDef,
        depth: u32,
    ) -> Result<(), String> {
        let name = class.name.as_str();
        let combine = "a `Protocol` combining permissions may list only permissions, other such \
             combinations and `Protocol` as its bases, and hold only `...`, `pass` or a \
             docstring";
        let not_protocol = || {
            format!(
                "`{name}` is not a `Protocol`: declare it `class {name}(…, Protocol): ...`, \
                 with `Protocol` from `typing`"
            )
        };
        let only_markers = class.body.iter().all(|stmt| match stmt {
            Stmt::Pass(_) => true,
            Stmt::Expr(e) => matches!(&*e.value, Expr::EllipsisLiteral(_) | Expr::StringLiteral(_)),
            _ => false,
        });
        if !only_markers {
            return Err(format!("`{name}` declares members of its own: {combine}"));
        }
        // `@runtime_checkable` changes no permission; any other decorator
        // could make the class anything.
        let runtime_checkable = |expr: &Expr| {
            dotted(expr).and_then(|segments| module_symbol(body, &segments)).is_some_and(
                |symbol| matches!(&symbol, SymbolRef::Import { specifier, name: imported }
                    if imported == "runtime_checkable" && PROTOCOL_MODULES.contains(&specifier.as_str())),
            )
        };
        if !class
            .decorator_list
            .iter()
            .all(|d| runtime_checkable(&d.expression))
        {
            return Err(format!("`{name}` is decorated: {combine}"));
        }
        let Some(arguments) = class.arguments.as_deref() else {
            return Err(not_protocol());
        };
        if !arguments.keywords.is_empty() {
            return Err(format!("`{name}` passes keywords to its class: {combine}"));
        }
        let mut protocol = false;
        let mut bases = Vec::new();
        for base in arguments.args.iter() {
            let base = match base {
                Expr::Subscript(s) => &*s.value,
                other => other,
            };
            let segments = dotted(base)
                .ok_or_else(|| format!("a base of `{name}` is not a name: {combine}"))?;
            let what = format!("`{name}`'s base `{}`", segments.join("."));
            let Some(symbol) = module_symbol(body, &segments) else {
                return Err(not_a_permission(&what));
            };
            match &symbol {
                SymbolRef::Import {
                    specifier,
                    name: imported,
                } if imported == "Protocol" && PROTOCOL_MODULES.contains(&specifier.as_str()) => {
                    protocol = true;
                }
                _ => bases.push((symbol, what)),
            }
        }
        if !protocol {
            return Err(not_protocol());
        }
        for (symbol, what) in bases {
            self.symbol(file, symbol, &what, depth + 1)?;
        }
        Ok(())
    }
}

/// A name or dotted name as its segments: `pubsub.Publisher` →
/// `["pubsub", "Publisher"]`.
pub(super) fn dotted(expr: &Expr) -> Option<Vec<String>> {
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
