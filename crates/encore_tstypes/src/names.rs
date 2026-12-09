//! Name resolution: modules, exports, and what a type name refers to.
//!
//! Resolution follows the ES module graph: local declarations first, then
//! imported names (followed to their exporting module through re-export
//! chains), then namespace imports for qualified names. Everything is keyed
//! by [`TsModule`], so dependency `.d.ts` files resolve exactly like app
//! files once the resolver hands back their path.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::file::{ModuleOrigin, TsModule, module_items};
use crate::input::{SourceFile, TsWorkspace};
use crate::items::{DeclKind, ImportBinding, Reexport, RefName};

/// A named top-level declaration: the identity types resolve to.
///
/// Interned on (module, name) — a TypeScript module's top-level namespace is
/// flat, so this is a stable identity across edits elsewhere.
#[salsa::interned(debug)]
pub struct Def<'db> {
    pub module: TsModule<'db>,
    #[returns(ref)]
    pub name: Arc<str>,
}

impl<'db> Def<'db> {
    /// The declaration behind this def, if the module (still) declares it.
    ///
    /// A name can be declared twice in one module — once in the value
    /// namespace and once in the type namespace, which TypeScript keeps apart
    /// (`export const HttpStatus = ...` beside `export type HttpStatus = ...`).
    /// A def *is* a type reference, so the type declaration wins however the
    /// two are ordered; a value-only name still resolves, to be reported as a
    /// value used in type position.
    pub fn decl(self, db: &'db dyn salsa::Database) -> Option<&'db crate::items::Decl> {
        let items = module_items(db, self.module(db));
        let named = || items.decls.iter().filter(|d| d.name == *self.name(db));
        named()
            .find(|d| {
                matches!(
                    d.kind,
                    DeclKind::Interface { .. }
                        | DeclKind::TypeAlias { .. }
                        | DeclKind::Enum { .. }
                        | DeclKind::Class { .. }
                )
            })
            .or_else(|| named().next())
    }
}

/// What a name resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::Update)]
pub enum Resolution<'db> {
    /// A top-level declaration.
    Def(Def<'db>),
    /// A namespace import (`import * as ns`): the module it names.
    Module(TsModule<'db>),
    /// Not resolvable in this workspace: a global (lib.dom / lib.es), an
    /// unresolvable import, or simply undeclared. The consumer decides what
    /// that means (`Date` is a builtin; an unknown name is a diagnostic).
    Unresolved,
}

/// The interned module for an app file path, if it is part of the workspace.
#[salsa::tracked]
pub fn app_module<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    path: Arc<str>,
) -> Option<TsModule<'db>> {
    let file = app_files_by_path(db, ws).get(&path)?;
    Some(TsModule::new(db, ModuleOrigin::App(*file)))
}

/// The workspace's app files by path: what [`app_module`] looks a path up in,
/// once per path rather than across every file.
#[salsa::tracked(returns(ref))]
fn app_files_by_path(
    db: &dyn salsa::Database,
    ws: TsWorkspace,
) -> std::collections::HashMap<Arc<str>, SourceFile> {
    let mut by_path = std::collections::HashMap::new();
    for file in ws.files(db) {
        // The first file by a path, as a scan would find.
        by_path.entry(file.path(db).clone()).or_insert(*file);
    }
    by_path
}

/// Resolves an import specifier from a module to the module it names.
///
/// The resolution itself is a memoized impure read through the toolchain's
/// resolver (epoch-gated, see [`crate::input::Toolchain`]); the resolved
/// path is then classified: under an app root → that app file's module,
/// anywhere else → a dependency module read through the loader.
#[salsa::tracked]
pub fn resolve_module<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    importer: TsModule<'db>,
    specifier: Arc<str>,
) -> Option<TsModule<'db>> {
    let resolved = resolve_specifier(db, ws, importer.dir(db), specifier)?;

    if let Some(module) = app_module(db, ws, resolved.clone()) {
        return Some(module);
    }

    // Outside the app roots: a dependency module.
    Some(TsModule::new(
        db,
        ModuleOrigin::Dep {
            toolchain: ws.toolchain(db),
            path: resolved,
        },
    ))
}

/// The raw resolver call: (importer dir, specifier) → path. Memoized and
/// epoch-gated; see the INVARIANT on [`crate::input::Toolchain::resolver`].
#[salsa::tracked]
pub fn resolve_specifier(
    db: &dyn salsa::Database,
    ws: TsWorkspace,
    importer_dir: Arc<str>,
    specifier: Arc<str>,
) -> Option<Arc<str>> {
    let toolchain = ws.toolchain(db);
    let _ = toolchain.epoch(db);
    toolchain.resolver(db).0.resolve(&importer_dir, &specifier)
}

/// One exported name's target: the module and local name that declare it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::Update)]
pub struct ExportTarget<'db> {
    pub def: Def<'db>,
}

/// A module's export map: exported name → the def it ultimately names,
/// following re-export chains.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExportMap<'db> {
    /// A member of an exported namespace declaration is here under its
    /// qualified name, `Ns.Member`, as it is declared.
    pub names: BTreeMap<Arc<str>, Def<'db>>,
    /// The modules exported whole, as namespaces: `export * as ns from "…"`.
    pub namespaces: BTreeMap<Arc<str>, TsModule<'db>>,
}

// SAFETY: value-compared container of salsa-Update leaves; standard replace-
// on-inequality (BTreeMap of interned handles cannot be updated in place).
unsafe impl<'db> salsa::Update for ExportMap<'db> {
    unsafe fn maybe_update(old_pointer: *mut Self, new_value: Self) -> bool {
        let old = unsafe { &mut *old_pointer };
        if *old == new_value {
            false
        } else {
            *old = new_value;
            true
        }
    }
}

/// Everything a module exports, with re-exports followed to the defs they
/// name. Cycle-safe: `export *` cycles converge on the fallback.
#[salsa::tracked(returns(ref), cycle_result = export_cycle)]
pub fn module_exports<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    module: TsModule<'db>,
) -> ExportMap<'db> {
    let items = module_items(db, module);
    let mut map = ExportMap::default();

    // Directly-exported declarations.
    for decl in &items.decls {
        if decl.exported {
            map.names
                .insert(decl.name.clone(), Def::new(db, module, decl.name.clone()));
        }
    }

    // `export { local as exported }` clauses. The local may itself be an
    // imported name; follow it.
    for clause in &items.export_clauses {
        match resolve_local(db, ws, module, &clause.local) {
            Resolution::Def(def) => {
                map.names.insert(clause.exported.clone(), def);
            }
            // A namespace import, exported as one.
            Resolution::Module(target) => {
                map.namespaces.insert(clause.exported.clone(), target);
            }
            Resolution::Unresolved => {}
        }
        // A namespace declared here, exported by its name: its members.
        let prefix = format!("{}.", clause.local);
        for decl in &items.decls {
            if let Some(member) = decl.name.strip_prefix(&prefix) {
                map.names.insert(
                    format!("{}.{member}", clause.exported).into(),
                    Def::new(db, module, decl.name.clone()),
                );
            }
        }
    }

    // Re-exports from other modules.
    for reexport in &items.reexports {
        match reexport {
            Reexport::Named {
                specifier,
                imported,
                exported,
            } => {
                if let Some(target) = resolve_module(db, ws, module, specifier.clone()) {
                    let exports = module_exports(db, ws, target);
                    if let Some(def) = exports.names.get(imported) {
                        map.names.insert(exported.clone(), *def);
                    }
                    // A namespace: the module it stands for, or its members.
                    if let Some(ns) = exports.namespaces.get(imported) {
                        map.namespaces.insert(exported.clone(), *ns);
                    }
                    let prefix = format!("{imported}.");
                    for (name, def) in &exports.names {
                        if let Some(member) = name.strip_prefix(&prefix) {
                            map.names
                                .insert(format!("{exported}.{member}").into(), *def);
                        }
                    }
                }
            }
            Reexport::Star { specifier } => {
                if let Some(target) = resolve_module(db, ws, module, specifier.clone()) {
                    let exports = module_exports(db, ws, target);
                    for (name, def) in &exports.names {
                        // Local exports win over star re-exports, and earlier
                        // stars win over later ones — the ES module rule that
                        // ambiguous star exports are simply not exported is
                        // approximated by first-wins.
                        map.names.entry(name.clone()).or_insert(*def);
                    }
                    for (name, ns) in &exports.namespaces {
                        map.namespaces.entry(name.clone()).or_insert(*ns);
                    }
                }
            }
            // `export * as ns`: the module, as a namespace.
            Reexport::StarAs { specifier, name } => {
                if let Some(target) = resolve_module(db, ws, module, specifier.clone()) {
                    map.namespaces.insert(name.clone(), target);
                }
            }
        }
    }

    map
}

fn export_cycle<'db>(
    _db: &'db dyn salsa::Database,
    _id: salsa::Id,
    _ws: TsWorkspace,
    _module: TsModule<'db>,
) -> ExportMap<'db> {
    ExportMap::default()
}

/// Resolves a bare (unqualified) name in a module: local declarations, then
/// imports.
fn resolve_local<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    module: TsModule<'db>,
    name: &str,
) -> Resolution<'db> {
    let items = module_items(db, module);

    // A local declaration wins. Note: `import` bindings cannot collide with
    // local declarations in valid TS, so order doesn't matter.
    if let Some(decl) = items.decls.iter().find(|d| *d.name == *name) {
        // A local type alias of an import? No — the decl itself is the def.
        let _ = decl;
        return Resolution::Def(Def::new(db, module, Arc::<str>::from(name)));
    }

    for import in &items.imports {
        for binding in &import.bindings {
            match binding {
                ImportBinding::Named { local, imported } if **local == *name => {
                    let Some(target) = resolve_module(db, ws, module, import.specifier.clone())
                    else {
                        return Resolution::Unresolved;
                    };
                    let exports = module_exports(db, ws, target);
                    return match exports.names.get(imported) {
                        Some(def) => Resolution::Def(*def),
                        None => Resolution::Unresolved,
                    };
                }
                ImportBinding::Namespace { local } if **local == *name => {
                    return match resolve_module(db, ws, module, import.specifier.clone()) {
                        Some(target) => Resolution::Module(target),
                        None => Resolution::Unresolved,
                    };
                }
                ImportBinding::Default { local } if **local == *name => {
                    // The target's export named `default`.
                    let Some(target) = resolve_module(db, ws, module, import.specifier.clone())
                    else {
                        return Resolution::Unresolved;
                    };
                    return match module_exports(db, ws, target).names.get("default") {
                        Some(def) => Resolution::Def(*def),
                        None => Resolution::Unresolved,
                    };
                }
                _ => {}
            }
        }
    }

    Resolution::Unresolved
}

/// Resolves a (possibly qualified) type name in a module.
///
/// `Foo` → local decl or import. `ns.Foo` → `Foo` among what the namespace
/// `ns` holds, where a namespace is a module (`import * as ns`, or one
/// exported whole with `export * as ns`) or a namespace declaration
/// (`namespace ns { … }`, whose members are declared as `ns.Foo`), in this
/// module or imported by name. Qualifiers nest: `a.b.Foo`.
#[salsa::tracked]
pub fn resolve_type_name<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    module: TsModule<'db>,
    name: RefName,
) -> Resolution<'db> {
    let Some((first, rest)) = name.qualifiers.split_first() else {
        return resolve_local(db, ws, module, &name.name);
    };

    // A namespace declared in this module.
    let mut dotted = String::new();
    for q in &name.qualifiers {
        dotted.push_str(q);
        dotted.push('.');
    }
    dotted.push_str(&name.name);
    let items = module_items(db, module);
    if items.decls.iter().any(|d| *d.name == *dotted) {
        return Resolution::Def(Def::new(db, module, Arc::<str>::from(dotted)));
    }

    // An imported one: a module and, within its exports, a prefix.
    let Some((mut scope, mut prefix)) = imported_namespace(db, ws, module, first) else {
        return Resolution::Unresolved;
    };
    for q in rest {
        let exports = module_exports(db, ws, scope);
        match exports.namespaces.get(&*format!("{prefix}{q}")) {
            Some(inner) => {
                scope = *inner;
                prefix.clear();
            }
            None => {
                prefix.push_str(q);
                prefix.push('.');
            }
        }
    }
    match module_exports(db, ws, scope)
        .names
        .get(&*format!("{prefix}{}", name.name))
    {
        Some(def) => Resolution::Def(*def),
        None => Resolution::Unresolved,
    }
}

/// The namespace the import binding `local` of `module` names: the module
/// whose exports hold its members, and the prefix they have there (none for
/// a module taken whole, `Ns.` for a namespace declaration).
fn imported_namespace<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    module: TsModule<'db>,
    local: &str,
) -> Option<(TsModule<'db>, String)> {
    let items = module_items(db, module);
    for import in &items.imports {
        for binding in &import.bindings {
            match binding {
                ImportBinding::Namespace { local: l } if **l == *local => {
                    let target = resolve_module(db, ws, module, import.specifier.clone())?;
                    return Some((target, String::new()));
                }
                ImportBinding::Named { local: l, imported } if **l == *local => {
                    let target = resolve_module(db, ws, module, import.specifier.clone())?;
                    return Some(
                        match module_exports(db, ws, target).namespaces.get(imported) {
                            Some(ns) => (*ns, String::new()),
                            None => (target, format!("{imported}.")),
                        },
                    );
                }
                _ => {}
            }
        }
    }
    None
}

/// Whether `name` is bound by an import of `module`: a name that then
/// resolves to nothing is an import this layer cannot follow (an installed
/// package's), not a name nothing declares.
pub fn is_imported<'db>(db: &'db dyn salsa::Database, module: TsModule<'db>, name: &str) -> bool {
    module_items(db, module).imports.iter().any(|import| {
        import.bindings.iter().any(|b| match b {
            ImportBinding::Named { local, .. }
            | ImportBinding::Default { local }
            | ImportBinding::Namespace { local } => **local == *name,
        })
    })
}

/// Whether a declaration is a *type* declaration (usable in type position).
pub fn is_type_decl(kind: &DeclKind) -> bool {
    matches!(
        kind,
        DeclKind::Interface { .. }
            | DeclKind::TypeAlias { .. }
            | DeclKind::Enum { .. }
            | DeclKind::Class { .. }
    )
}
