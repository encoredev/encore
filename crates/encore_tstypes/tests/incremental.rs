//! The firewall: which edits re-run the semantic layer.
//!
//! The invariant mirrored from `encore_gotypes`: a whitespace or body-only edit
//! re-runs `parse` (it must — positions moved) but *backdates* at
//! `module_items`, so nothing semantic re-executes. A declaration edit flows
//! through — and so does a doc-comment edit, deliberately: docs are part of what
//! a declaration means to a consumer (they travel into the metadata), so the
//! item tree keeps them and an edit to one is not cosmetic.

use std::sync::Arc;

use salsa::Setter;

use encore_tstypes::testing::{TestDatabase, executed_queries, workspace};
use encore_tstypes::{RefName, Resolution, concrete, module_items, resolve_type_name, type_of_def};

fn resolve_user_ty(db: &TestDatabase, ws: encore_tstypes::TsWorkspace) {
    let m = encore_tstypes::testing::module(db, ws, "a.ts");
    let Resolution::Def(def) = resolve_type_name(db, ws, m, RefName::plain("User")) else {
        panic!("expected def");
    };
    let t = type_of_def(db, ws, def);
    let _ = concrete(db, ws, t);
    let _ = module_items(db, m);
}

#[test]
fn cosmetic_edits_backdate_declaration_edits_flow() {
    let mut db = TestDatabase::new();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            "export interface User { id: string }\nexport function handler() { return 1; }\n",
        )],
    );

    resolve_user_ty(&db, ws);
    db.take_events();

    let file = ws.files(&db)[0];

    // A body edit: parse re-runs, the semantic layer does not.
    file.set_text(&mut db).to(Arc::from(
        "export interface User { id: string }\nexport function handler() { return 2; }\n",
    ));
    resolve_user_ty(&db, ws);
    let ran = executed_queries(&db, &db.take_events());
    assert!(
        ran.iter().any(|q| q == "parse"),
        "parse must re-run on any edit: {ran:?}"
    );
    assert!(
        !ran.iter().any(|q| q == "type_of_def"),
        "a body edit must not re-run the type layer: {ran:?}"
    );

    // A doc-comment edit *does* flow through: the doc is part of the
    // declaration, and it is what the metadata reports.
    file.set_text(&mut db).to(Arc::from(
        "/** Who is asking. */\nexport interface User { id: string }\nexport function handler() { return 2; }\n",
    ));
    resolve_user_ty(&db, ws);
    let ran = executed_queries(&db, &db.take_events());
    assert!(
        ran.iter().any(|q| q == "type_of_def"),
        "a doc edit must reach the type layer: {ran:?}"
    );

    // A declaration edit: the type layer re-runs.
    file.set_text(&mut db)
        .to(Arc::from(
            "export interface User { id: string; age: number }\nexport function handler() { return 2; }\n",
        ));
    resolve_user_ty(&db, ws);
    let ran = executed_queries(&db, &db.take_events());
    assert!(
        ran.iter().any(|q| q == "type_of_def"),
        "a declaration edit must re-run the type layer: {ran:?}"
    );
}

#[test]
fn dynamic_imports_are_module_edges() {
    let db = TestDatabase::new();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            "import { x } from \"./x\";\n\
             export async function load() {\n\
               const m = await import(\"./lazy\");\n\
               const c = require(\"./cjs\");\n\
               const notLiteral = await import(name);\n\
               return [m, c, notLiteral, x];\n\
             }\n",
        )],
    );
    let m = encore_tstypes::testing::module(&db, ws, "a.ts");
    let items = module_items(&db, m);
    let dynamic: Vec<&str> = items.dynamic_imports.iter().map(|s| &**s).collect();
    assert_eq!(dynamic, vec!["./lazy", "./cjs"]);
    // Static imports stay where they were.
    assert_eq!(&*items.imports[0].specifier, "./x");
}
