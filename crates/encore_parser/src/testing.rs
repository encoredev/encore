//! Test helpers: for asserting salsa incremental behaviour, and for spelling
//! paths as the platform does.
//!
//! Two complementary primitives, both reading the structured `salsa::Event`s
//! recorded by [`Database::with_event_log`](crate::db::Database::with_event_log):
//!
//! - [`executed_queries`] — the ordered list of query *names* that ran, taken
//!   from salsa's `ingredient_debug_name` (not `Debug` formatting). Modeled on
//!   rust-analyzer's `log_executed`. Use it for "did query X run at all?" when
//!   the input is unambiguous.
//! - [`assert_query_ran`] / [`assert_query_not_run`] — type-safe assertions
//!   about a *specific* `(query, input)` pair, modeled on ruff/ty's
//!   `assert_function_query_was_run`. The query's identity comes from the
//!   function value you pass (`std::any::type_name`) and the input's from its
//!   salsa id, so a rename can't silently desync an assertion and you can assert
//!   about *one* resource rather than a count.
//!
//! [`native_path`] spells a test's `/`-separated path as the platform does.
//!
//! This module is `pub` (not `#[cfg(test)]`) because integration tests compile
//! against the crate as an external dependency, where `#[cfg(test)]` items are
//! invisible.

use salsa::plumbing::AsId;

/// The names of the queries that executed (`WillExecute`) in `events`, in order.
/// Names come from salsa's `ingredient_debug_name`, e.g. `"parse"`,
/// `"module_items"` — not the `Debug` form `"parse(Id(0))"`.
pub fn executed_queries(db: &dyn salsa::Database, events: &[salsa::Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            salsa::EventKind::WillExecute { database_key } => Some(
                db.ingredient_debug_name(database_key.ingredient_index())
                    .into_owned(),
            ),
            _ => None,
        })
        .collect()
}

/// The query function's name: the last `::`-segment of its fully-qualified type
/// name (e.g. `encore_parser::queries::parse` → `parse`). This is what salsa
/// reports as the ingredient's `debug_name`, so the two can be compared.
fn query_name<Q>(_query: &Q) -> &'static str {
    let full = std::any::type_name::<Q>();
    full.rsplit_once("::").map(|(_, name)| name).unwrap_or(full)
}

/// Whether `query(.., input)` executed in `events`, matched by the query's
/// ingredient name *and* the input's salsa id.
fn query_ran<Db, I>(db: &Db, query_name: &'static str, input: &I, events: &[salsa::Event]) -> bool
where
    Db: salsa::Database,
    I: AsId,
{
    let id = input.as_id();
    events.iter().any(|event| match &event.kind {
        salsa::EventKind::WillExecute { database_key } => {
            db.ingredient_debug_name(database_key.ingredient_index())
                .as_ref()
                == query_name
                && database_key.key_index() == id
        }
        _ => false,
    })
}

/// Assert that `query(.., input)` executed at least once within `events`.
///
/// `query` is the tracked function itself (e.g. `validate_resource`) and `input`
/// its salsa key (e.g. a specific `Item`). Both the query and the exact input
/// must match, so this distinguishes "ran for resource A" from "ran for B".
pub fn assert_query_ran<Db, Q, QDb, I, R>(db: &Db, query: Q, input: I, events: &[salsa::Event])
where
    Db: salsa::Database,
    Q: Fn(QDb, I) -> R,
    I: AsId,
{
    let name = query_name(&query);
    let id = input.as_id();
    assert!(
        query_ran(db, name, &input, events),
        "expected query `{name}({id:?})` to have run, but it did not:\n{events:#?}"
    );
}

/// Assert that `query(.., input)` did *not* execute within `events`. The mirror
/// of [`assert_query_ran`]; see it for the matching rules.
pub fn assert_query_not_run<Db, Q, QDb, I, R>(db: &Db, query: Q, input: I, events: &[salsa::Event])
where
    Db: salsa::Database,
    Q: Fn(QDb, I) -> R,
    I: AsId,
{
    let name = query_name(&query);
    let id = input.as_id();
    assert!(
        !query_ran(db, name, &input, events),
        "expected query `{name}({id:?})` not to have run, but it did:\n{events:#?}"
    );
}

/// `path`, written with `/` as the tests write it, spelled as the platform
/// spells it: as a [`ParseSession`](crate::ParseSession) names the files its
/// walk finds, and as the parser joins paths onto them. Unchanged on Unix; on
/// Windows its separators are `\`, and an absolute one is on drive `C:`.
pub fn native_path(path: &str) -> String {
    if cfg!(windows) {
        let path = path.replace('/', "\\");
        match path.starts_with('\\') {
            true => format!("C:{path}"),
            false => path,
        }
    } else {
        path.to_string()
    }
}
