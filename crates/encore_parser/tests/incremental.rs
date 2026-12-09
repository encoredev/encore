//! Proves the salsa incrementality story on two levels: the `structure` query
//! keeps the expensive resolver (`resolved_items`) off the whitespace path, and
//! the span-free `Item` summary stops span churn from cascading into per-resource
//! work. Together: a cosmetic edit re-runs at most `parse`/`positions`/the join.
//!
//! We drive the queries against a long-lived `Database` with salsa event
//! recording enabled, edit the source between runs, and assert exactly which
//! queries (re-)executed — using the helpers in `encore_parser::testing`:
//!   * [`assert_query_ran`]/[`assert_query_not_run`] pin an assertion to a
//!     specific `(query, input)` pair, so we can say "the *new* resource
//!     re-validated, the existing ones did not" rather than counting.
//!   * [`executed_queries`] gives the ordered query-name list, used for the
//!     ref-returning queries (`module_items`) whose handles can't be passed by
//!     value as cleanly.

use encore_parser::db::Database;
use encore_parser::ir::{DeliveryGuarantee, Resource};
use encore_parser::queries::{self, AppMetadata, FileRole, SourceFile, Workspace};
use encore_parser::testing::{assert_query_not_run, assert_query_ran, executed_queries};
use encore_parser::validate::{validate_app, validate_resource, validate_services};
use salsa::Setter;

fn topics(names: &[&str]) -> String {
    let mut s = String::from("import { Topic } from \"@encore.dev/sdk/pubsub\";\n");
    for (i, n) in names.iter().enumerate() {
        s.push_str(&format!("export const t{i} = new Topic(\"{n}\", {{}});\n"));
    }
    s
}

fn metrics(names: &[&str]) -> String {
    let mut s = String::from("import { Counter } from \"@encore.dev/sdk/metrics\";\n");
    for (i, n) in names.iter().enumerate() {
        s.push_str(&format!(
            "export const m{i} = new Counter(\"{n}\", {{ scope: \"global\" }});\n"
        ));
    }
    s
}

/// Whether a query of the given name ran at all in `events` (input-agnostic).
fn ran(db: &Database, events: &[salsa::Event], name: &str) -> bool {
    executed_queries(db, events).iter().any(|q| q == name)
}

/// Two named topics, `a` then `b`, in source order.
fn two_topics() -> String {
    "import { Topic } from \"@encore.dev/sdk/pubsub\";\n\
     export const a = new Topic(\"topic_a\", {});\n\
     export const b = new Topic(\"topic_b\", {});\n"
        .to_string()
}

/// The doc comment recorded for the topic named `name` in the metadata (the
/// outer `Option` is "is there such a topic", the inner is "does it have a doc").
fn topic_doc(md: &AppMetadata, name: &str) -> Option<String> {
    md.resources
        .iter()
        .find_map(|r| match &r.resource {
            Resource::PubSubTopic(t) if t.name == name => Some(r.doc.clone()),
            _ => None,
        })
        .expect("topic present")
}

#[test]
fn incremental_recomputation() {
    let mut db = Database::with_event_log();
    let base = topics(&["t1"]);
    let file = SourceFile::new(
        &db,
        "app.ts".to_string(),
        base.clone(),
        FileRole::TypeScript,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    // Prime the cache, then start observing.
    let _ = queries::app_metadata(&db, ws);
    let _ = db.take_events();

    // --- Scenario 1: edit a trailing comment (AST unchanged) ---------------
    // `parse` re-executes but backdates (equal AST), so nothing downstream runs.
    file.set_text(&mut db)
        .to(format!("{base}// a trailing comment\n"));
    let _ = queries::app_metadata(&db, ws);
    let events = db.take_events();
    let t1 = queries::module_items(&db, ws, file)[0];
    assert_query_ran(&db, queries::parse, file, &events);
    assert!(
        !ran(&db, &events, "module_items"),
        "module_items must be skipped (parse backdated): {:?}",
        executed_queries(&db, &events)
    );
    assert_query_not_run(&db, queries::resource, t1, &events);
    assert_query_not_run(&db, queries::app_metadata, ws, &events);

    // --- Scenario 2: insert a blank line above (spans shift) ---------------
    // `parse` can't backdate (spans changed) and the `module_items` join re-runs
    // to refresh positions, but the span-free summary is unchanged, so `resource`
    // and `app_metadata` are skipped. (The resolver itself is also skipped here;
    // that firewall is asserted directly in `firewall_skips_resolver_on_whitespace`.)
    file.set_text(&mut db)
        .to(format!("\n{base}// a trailing comment\n"));
    let _ = queries::app_metadata(&db, ws);
    let events = db.take_events();
    let t1 = queries::module_items(&db, ws, file)[0];
    assert_query_ran(&db, queries::parse, file, &events);
    assert!(
        ran(&db, &events, "module_items"),
        "the join re-runs: {:?}",
        executed_queries(&db, &events)
    );
    assert_query_not_run(&db, queries::resource, t1, &events);
    assert_query_not_run(&db, queries::app_metadata, ws, &events);

    // --- Scenario 3: add a new resource ------------------------------------
    // Only the new item's `resource` runs; the existing topic is reused.
    file.set_text(&mut db).to(topics(&["t1", "t2"]));
    let _ = queries::app_metadata(&db, ws);
    let events = db.take_events();
    let items = queries::module_items(&db, ws, file);
    assert_eq!(items.len(), 2, "both topics present");
    assert_query_ran(&db, queries::parse, file, &events);
    assert!(ran(&db, &events, "module_items"), "the join re-runs");
    assert_query_not_run(&db, queries::resource, items[0], &events); // existing t1 reused
    assert_query_ran(&db, queries::resource, items[1], &events); // only the new t2
    assert_query_ran(&db, queries::app_metadata, ws, &events);
}

/// Changing one resource's *config* re-runs only that resource — the strict
/// per-item-isolation case. This differs from the cosmetic edits above: a changed
/// config literal alters the AST body, so `structure` does NOT backdate and the
/// resolver (`resolved_items`) genuinely re-runs and re-walks *every* resource in
/// the file. Isolation therefore comes entirely from the `Item`-field firewall:
/// `a`'s `data` changed so `resource(a)` re-runs, while `b`'s `data` is untouched,
/// so `resource(b)` backdates — even though it was just re-discovered by the same
/// `resolved_items` pass. (Identity is stable: only `delivery_guarantee` moves, not
/// the topic name, so neither Item is replaced.)
#[test]
fn config_edit_reevaluates_only_the_changed_resource() {
    let src = |a_guarantee: &str| {
        format!(
            "import {{ Topic }} from \"@encore.dev/sdk/pubsub\";\n\
             export const a = new Topic(\"topic_a\", {{ deliveryGuarantee: \"{a_guarantee}\" }});\n\
             export const b = new Topic(\"topic_b\", {{ deliveryGuarantee: \"at-least-once\" }});\n"
        )
    };
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "app.ts".to_string(),
        src("at-least-once"),
        FileRole::TypeScript,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    let _ = queries::app_metadata(&db, ws);
    let _ = db.take_events();

    // Change only `a`'s delivery guarantee.
    file.set_text(&mut db).to(src("exactly-once"));
    let md = queries::app_metadata(&db, ws);
    let events = db.take_events();
    let items = queries::module_items(&db, ws, file);
    let (a, b) = (items[0], items[1]);

    // The config literal changed, so `structure` can't backdate and the resolver
    // re-walks the whole file — both topics are re-discovered.
    assert_query_ran(&db, queries::structure, file, &events);
    assert_query_ran(&db, queries::resolved_items, file, &events);

    // ...but only `a`'s `data` actually changed, so the Item-field firewall keeps
    // `resource(b)` cached while `resource(a)` re-runs. This is the proof that a
    // whole-file resolver pass does not cascade into per-resource work.
    assert_query_ran(&db, queries::resource, a, &events);
    assert_query_not_run(&db, queries::resource, b, &events);

    // And the new value really landed on `a` (and only `a`).
    let guarantee = |name: &str| {
        md.resources.iter().find_map(|r| match &r.resource {
            Resource::PubSubTopic(t) if t.name == name => Some(t.delivery_guarantee),
            _ => None,
        })
    };
    assert_eq!(guarantee("topic_a"), Some(DeliveryGuarantee::ExactlyOnce));
    assert_eq!(guarantee("topic_b"), Some(DeliveryGuarantee::AtLeastOnce));
}

/// The validation step (`crate::validate`) is itself incremental: editing one
/// resource re-validates only that resource, and cosmetic edits re-validate
/// nothing. We drive `diagnostics` (rooted at the `check` query) and assert on
/// the per-resource `validate_resource` (keyed on a specific `Item`) and the
/// cross-resource `validate_app` (keyed on the `Workspace`).
#[test]
fn validation_is_incremental() {
    let mut db = Database::with_event_log();
    let base = metrics(&["one_total", "two_total"]);
    let file = SourceFile::new(
        &db,
        "app.ts".to_string(),
        base.clone(),
        FileRole::TypeScript,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    // Prime the cache.
    let _ = queries::diagnostics(&db, ws);
    let _ = db.take_events();

    // --- Cosmetic edit: nothing re-validates ------------------------------
    // `parse` backdates, so neither validation query is consulted for any item.
    file.set_text(&mut db).to(format!("{base}// trailing\n"));
    let _ = queries::diagnostics(&db, ws);
    let events = db.take_events();
    let items = queries::module_items(&db, ws, file);
    assert_query_not_run(&db, validate_resource, items[0], &events);
    assert_query_not_run(&db, validate_resource, items[1], &events);
    assert_query_not_run(&db, validate_app, ws, &events);

    // --- Span shift: validation still skipped -----------------------------
    // Insert a blank line above so every span shifts. Now `parse` can't backdate
    // and the `module_items` join re-runs (unlike the cosmetic edit above, which
    // died at `parse`) — yet the span-free summary (identity + data) is unchanged,
    // so no validation re-runs. This is the real guarantee: validation depends on
    // the summary, not on the spans that churn underneath it.
    file.set_text(&mut db).to(format!("\n{base}// trailing\n"));
    let _ = queries::diagnostics(&db, ws);
    let events = db.take_events();
    assert!(
        ran(&db, &events, "module_items"),
        "the join must re-run on a span shift: {:?}",
        executed_queries(&db, &events)
    );
    let items = queries::module_items(&db, ws, file);
    assert_query_not_run(&db, validate_resource, items[0], &events);
    assert_query_not_run(&db, validate_resource, items[1], &events);
    assert_query_not_run(&db, validate_app, ws, &events);

    // --- Add a resource: only the new one re-validates --------------------
    // The two existing metrics' `validate_resource` backdate (identity + name
    // unchanged); only the new metric validates. `validate_app` re-runs once
    // because the set of resources changed.
    file.set_text(&mut db)
        .to(metrics(&["one_total", "two_total", "three_total"]));
    let _ = queries::diagnostics(&db, ws);
    let events = db.take_events();
    let items = queries::module_items(&db, ws, file);
    assert_eq!(items.len(), 3, "all three metrics present");
    assert_query_not_run(&db, validate_resource, items[0], &events); // existing, backdated
    assert_query_not_run(&db, validate_resource, items[1], &events); // existing, backdated
    assert_query_ran(&db, validate_resource, items[2], &events); // only the new metric
    assert_query_ran(&db, validate_app, ws, &events); // set changed

    // --- Rename one resource: only it re-validates, neighbours stay put ----
    // Renaming a metric changes its identity (the name is part of `(kind, name,
    // disambiguator)`), so the renamed metric is a fresh `Item` that validates,
    // while the two untouched metrics keep their identity and backdate. This is
    // the in-place-edit counterpart to the addition above: touching one resource
    // must not cascade validation onto its siblings. `validate_app` re-runs
    // because the set of names changed.
    file.set_text(&mut db)
        .to(metrics(&["uno_total", "two_total", "three_total"]));
    let _ = queries::diagnostics(&db, ws);
    let events = db.take_events();
    let items = queries::module_items(&db, ws, file);
    assert_eq!(items.len(), 3, "still three metrics");
    assert_query_ran(&db, validate_resource, items[0], &events); // renamed → new identity
    assert_query_not_run(&db, validate_resource, items[1], &events); // untouched neighbour
    assert_query_not_run(&db, validate_resource, items[2], &events); // untouched neighbour
    assert_query_ran(&db, validate_app, ws, &events); // name set changed
}

/// The firewall's deliberate exception: a resource carrying an *outstanding
/// diagnostic* does read `item.range` (to position that diagnostic), so it is no
/// longer span-insensitive while the error stands. This pins that boundary from
/// both sides:
///   * a span shift re-runs `validate_resource` for the errored item (it depends
///     on `range`) *and* the diagnostic's reported position tracks the edit — a
///     stale squiggle here would be a correctness bug, not just a perf one;
///   * a cosmetic edit that backdates `parse` re-runs nothing and leaves the
///     (still-correct) position untouched;
///   * the span shift must NOT cascade to `validate_app`, which never reads
///     `range` for a uniquely-named resource — so only the range-reading query
///     re-runs, not the whole validation pass.
///
/// If someone makes `resource`/`app_metadata` read `range`, the cosmetic-edit
/// assertions below start failing — that's the regression guard.
#[test]
fn errored_resource_diagnostic_tracks_span() {
    // An invalid metric name (must start with a letter) → one diagnostic positioned
    // at the resource span.
    let src = |lead: &str| {
        format!(
            "{lead}import {{ Counter }} from \"@encore.dev/sdk/metrics\";\n\
             export const m0 = new Counter(\"7_days\", {{ scope: \"global\" }});\n"
        )
    };

    // The single error diagnostic's `lo` byte offset.
    fn error_lo(db: &Database, ws: Workspace) -> u32 {
        let diags = queries::diagnostics(db, ws);
        assert_eq!(diags.len(), 1, "exactly one diagnostic: {diags:?}");
        diags[0].range.expect("diagnostic has a range").lo
    }

    let mut db = Database::with_event_log();
    let file = SourceFile::new(&db, "app.ts".to_string(), src(""), FileRole::TypeScript, 0);
    let ws = Workspace::new(&db, vec![file], None);

    let lo_before = error_lo(&db, ws);
    let _ = db.take_events();

    // --- Cosmetic edit: parse backdates, nothing re-validates, range stable ---
    file.set_text(&mut db)
        .to(format!("{}// trailing\n", src("")));
    let lo_cosmetic = error_lo(&db, ws);
    let events = db.take_events();
    let item = queries::module_items(&db, ws, file)[0];
    assert!(
        !ran(&db, &events, "module_items"),
        "cosmetic edit must die at parse: {:?}",
        executed_queries(&db, &events)
    );
    assert_query_not_run(&db, validate_resource, item, &events);
    assert_eq!(
        lo_cosmetic, lo_before,
        "nothing moved, so the range is unchanged"
    );

    // --- Span shift: validate_resource re-runs and the range moves with it ----
    // Prepend a newline: every span shifts by one byte. The errored item reads
    // `range`, so it re-validates; `validate_app` does not (no duplicate).
    file.set_text(&mut db).to(src("\n"));
    let lo_after = error_lo(&db, ws);
    let events = db.take_events();
    let item = queries::module_items(&db, ws, file)[0];
    assert!(
        ran(&db, &events, "module_items"),
        "span shift re-runs the join: {:?}",
        executed_queries(&db, &events)
    );
    assert_query_ran(&db, validate_resource, item, &events); // reads range → re-runs
    assert_query_not_run(&db, validate_app, ws, &events); // never reads range here
    assert_eq!(
        lo_after,
        lo_before + 1,
        "the diagnostic must follow the one-byte shift, not go stale"
    );
}

/// Inserting a comment on the line *immediately above* `b` attaches as `b`'s doc
/// comment. Docs are positional (recovered by `positions`, not the resolver), so
/// this is the subtle case: the comment shifts `b`'s span but leaves the tree
/// *structure* unchanged, so `resolved_items` (the resolver) backdates — yet
/// `b`'s doc still refreshes through `positions`, re-running `resource(b)` and
/// `app_metadata`. The untouched sibling `a` keeps its identity and is fully
/// reused: proof that one changed statement doesn't re-run the whole file.
#[test]
fn comment_above_statement_attaches_as_doc() {
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "app.ts".to_string(),
        two_topics(),
        FileRole::TypeScript,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    let md = queries::app_metadata(&db, ws);
    assert_eq!(topic_doc(&md, "topic_b"), None, "b starts undocumented");
    let _ = db.take_events();

    // Doc comment directly above the second topic (no blank line between).
    file.set_text(&mut db)
        .to("import { Topic } from \"@encore.dev/sdk/pubsub\";\n\
         export const a = new Topic(\"topic_a\", {});\n\
         // docs for b\n\
         export const b = new Topic(\"topic_b\", {});\n"
            .to_string());
    let md = queries::app_metadata(&db, ws);
    let events = db.take_events();
    let items = queries::module_items(&db, ws, file);
    let (a, b) = (items[0], items[1]);

    // Premise: the comment really did attach as b's documentation.
    assert_eq!(topic_doc(&md, "topic_b"), Some("docs for b".to_string()));

    // Structure is unchanged (the comment isn't in the AST; the shifted span is
    // ignored), so the resolver backdates — only parse + positions + the join run.
    // `structure` re-executes (parse changed) but backdates via `eq_ignore_span`,
    // so `resolved_items` is reused without running: it never reaches WillExecute.
    assert_query_ran(&db, queries::parse, file, &events);
    assert_query_ran(&db, queries::structure, file, &events);
    assert_query_not_run(&db, queries::resolved_items, file, &events);
    assert!(
        ran(&db, &events, "module_items"),
        "the join re-runs: {:?}",
        executed_queries(&db, &events)
    );

    // Only b's doc (positional) changed: `a` is reused, while b's doc propagates
    // through `resource(b)` into `app_metadata`.
    assert_query_not_run(&db, queries::resource, a, &events); // untouched sibling
    assert_query_ran(&db, queries::resource, b, &events); // doc refreshed
    assert_query_ran(&db, queries::app_metadata, ws, &events); // b's metadata changed
}

/// The mirror: a comment separated from `b` by a blank line is NOT a doc comment,
/// so nothing `b`'s resource reads changes. The span still shifts — `parse`
/// re-runs and the `module_items` join refreshes ranges — but the resolver
/// backdates and no per-resource query runs, for the shifted resource or its
/// sibling. If comment attachment ever regressed to cross the blank line, the doc
/// assertion and the `resource(b)` assertion would both fire.
#[test]
fn comment_between_statements_is_not_a_doc() {
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "app.ts".to_string(),
        two_topics(),
        FileRole::TypeScript,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    let _ = queries::app_metadata(&db, ws);
    let _ = db.take_events();

    // Floating comment with a blank line before the second topic.
    file.set_text(&mut db)
        .to("import { Topic } from \"@encore.dev/sdk/pubsub\";\n\
         export const a = new Topic(\"topic_a\", {});\n\
         // floating note\n\
         \n\
         export const b = new Topic(\"topic_b\", {});\n"
            .to_string());
    let md = queries::app_metadata(&db, ws);
    let events = db.take_events();
    let items = queries::module_items(&db, ws, file);
    let (a, b) = (items[0], items[1]);

    // Premise: the comment did NOT attach (blank-line gap).
    assert_eq!(topic_doc(&md, "topic_b"), None);

    // Span shifted → parse + positions + the join re-run, but the resolver backdates:
    // `structure` re-executes yet compares equal (`eq_ignore_span`), so `resolved_items`
    // is reused without running.
    assert_query_ran(&db, queries::parse, file, &events);
    assert_query_ran(&db, queries::structure, file, &events);
    assert_query_not_run(&db, queries::resolved_items, file, &events);
    assert!(
        ran(&db, &events, "module_items"),
        "the join re-runs: {:?}",
        executed_queries(&db, &events)
    );

    // ...and nothing a resource reads changed, so no per-resource query runs.
    assert_query_not_run(&db, queries::resource, a, &events);
    assert_query_not_run(&db, queries::resource, b, &events);
    assert_query_not_run(&db, queries::app_metadata, ws, &events);
}

/// The Option C firewall: a whitespace edit re-runs `parse`/`positions`/the
/// `module_items` join (all cheap), but the expensive resolver in
/// `resolved_items` is skipped because `structure` (whose equality ignores spans)
/// backdates. The per-resource queries downstream backdate too — yet `Item.name_range`
/// still refreshes from the fresh positions. This is the proof that the resolver
/// is off the whitespace path.
#[test]
fn firewall_skips_resolver_on_whitespace() {
    let base = "import { Topic } from \"@encore.dev/sdk/pubsub\";\n\
                export const a = new Topic(\"topic_a\", {});\n";
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "app.ts".to_string(),
        base.to_string(),
        FileRole::TypeScript,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    let _ = queries::app_metadata(&db, ws);
    let lo_before = queries::module_items(&db, ws, file)[0].name_range(&db).lo;
    let _ = db.take_events();

    // Blank line above: every span shifts by one byte, but the structure (tokens
    // and values, ignoring spans) is identical.
    file.set_text(&mut db).to(format!("\n{base}"));
    let _ = queries::app_metadata(&db, ws);
    let events = db.take_events();
    let item = queries::module_items(&db, ws, file)[0];

    // parse + positions + the join re-run...
    assert_query_ran(&db, queries::parse, file, &events);
    assert!(
        ran(&db, &events, "positions"),
        "positions must refresh: {:?}",
        executed_queries(&db, &events)
    );
    assert!(ran(&db, &events, "module_items"), "the join re-runs");
    // ...but the resolver is firewalled by `structure` backdating. `structure`
    // itself *re-executes* (its input `parse` changed) — yet because its
    // span-ignoring equality finds the body unchanged, it backdates, so
    // `resolved_items` is verified-and-reused without its body ever running.
    // The two assertions together are the "execute vs. verify" split made
    // visible: `structure` appears in the WillExecute log, `resolved_items` does
    // not.
    assert_query_ran(&db, queries::structure, file, &events);
    assert_query_not_run(&db, queries::resolved_items, file, &events);
    // Span-free downstream backdates.
    assert_query_not_run(&db, queries::resource, item, &events);
    assert_query_not_run(&db, queries::app_metadata, ws, &events);
    // And the range really did move with the edit.
    assert_eq!(
        item.name_range(&db).lo,
        lo_before + 1,
        "Item.name_range follows the one-byte shift even though the resolver didn't run"
    );
}

/// Decision 1(b): discovery diagnostics keep sub-expression precision across an
/// edit *inside* the resource. Reformatting the config object shifts the bad
/// value's bytes but not the tree shape, so `resolved_items` backdates (the
/// diagnostic descriptor still names the same `NodeId`) while `positions`
/// re-resolves that id to the value's new range — the squiggle tracks `"bogus"`
/// precisely, not the whole constructor.
#[test]
fn diagnostic_sub_span_survives_intra_node_reformat() {
    let base = "import { Database } from \"@encore.dev/sdk/storage/redis\";\n\
                export const c = new Database(\"primary\", { persistent: \"bogus\" });\n";
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "app.ts".to_string(),
        base.to_string(),
        FileRole::TypeScript,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    // Before: the one diagnostic points exactly at the bad value.
    let diags = queries::diagnostics(&db, ws);
    assert_eq!(diags.len(), 1, "exactly one diagnostic: {diags:?}");
    let r = diags[0].range.expect("diagnostic has a range");
    assert_eq!(&base[r.lo as usize..r.hi as usize], "\"bogus\"");
    let _ = db.take_events();

    // Reindent the config object onto its own lines. Same tokens (structure
    // unchanged), but the added indentation shifts every following byte, so
    // `"bogus"` genuinely *moves* — a stale range would now slice the wrong text.
    // (NB: a space-for-newline swap of equal length would leave all offsets intact
    // and let `parse` itself backdate, testing nothing; the shift is the point.)
    let reformatted = concat!(
        "import { Database } from \"@encore.dev/sdk/storage/redis\";\n",
        "export const c = new Database(\"primary\", {\n",
        "    persistent: \"bogus\"\n",
        "});\n",
    );
    let r_before = diags[0].range.expect("diagnostic has a range");
    file.set_text(&mut db).to(reformatted.to_string());

    let diags = queries::diagnostics(&db, ws);
    let events = db.take_events();
    // `parse` re-runs (spans shifted) and `structure` re-runs but backdates via
    // `eq_ignore_span` (indentation isn't structure), so the resolver `resolved_items`
    // is reused without running and the DiagDescriptor keeps its NodeId...
    assert_query_ran(&db, queries::parse, file, &events);
    assert_query_ran(&db, queries::structure, file, &events);
    assert_query_not_run(&db, queries::resolved_items, file, &events);
    // ...while `positions` re-resolves that NodeId to the value's NEW range, so the
    // diagnostic follows `"bogus"` to its shifted offset — precisely, not stale and
    // not coarsened to the whole constructor.
    let r = diags[0].range.expect("diagnostic has a range");
    assert!(r.lo > r_before.lo, "the value really did shift forward");
    assert_eq!(
        &reformatted[r.lo as usize..r.hi as usize],
        "\"bogus\"",
        "the sub-span diagnostic must track the value, not go stale or coarsen"
    );
}

/// A *same-length* edit to a doc comment (`// foo` → `// bar`) shifts no statement
/// span, so the only thing that changes is the comment map. Comments are part of
/// `parse`'s equality, so `parse` must not backdate and the refreshed doc must
/// reach the metadata. (Before comments entered the equality this went stale: the
/// metadata kept the old `"foo"`.)
#[test]
fn same_length_doc_edit_refreshes() {
    let src = |doc: &str| {
        format!(
            "import {{ Topic }} from \"@encore.dev/sdk/pubsub\";\n\
             // {doc}\n\
             export const a = new Topic(\"topic_a\", {{}});\n"
        )
    };
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "app.ts".to_string(),
        src("foo"),
        FileRole::TypeScript,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    let md = queries::app_metadata(&db, ws);
    assert_eq!(topic_doc(&md, "topic_a"), Some("foo".to_string()));

    // foo -> bar: identical length, no span shifts anywhere.
    file.set_text(&mut db).to(src("bar"));
    let md = queries::app_metadata(&db, ws);
    assert_eq!(
        topic_doc(&md, "topic_a"),
        Some("bar".to_string()),
        "doc must refresh on a same-length comment edit, not go stale"
    );
}

/// Service validation is incremental too. A service is parsed from its own
/// `encore.service.json`, so editing one service file re-parses only that file:
///   * a whitespace-only edit re-parses but yields an equal `Service`, so it
///     backdates and neither `validate_services` nor the sibling service re-runs;
///   * a rename re-parses that file and re-runs `validate_services` (the name set
///     changed), but still never touches the sibling.
#[test]
fn service_validation_is_incremental() {
    let svc = |name: &str| format!(r#"{{ "name": "{name}", "lang": "go" }}"#);

    let mut db = Database::with_event_log();
    let svc_file = |db: &Database, path: &str, name: &str, id: u32| {
        SourceFile::new(db, path.to_string(), svc(name), FileRole::EncoreService, id)
    };
    let a = svc_file(&db, "a/encore.service.json", "users", 0);
    let b = svc_file(&db, "b/encore.service.json", "billing", 1);
    let ws = Workspace::new(&db, vec![a, b], None);

    // Prime the cache.
    let _ = queries::diagnostics(&db, ws);
    let _ = db.take_events();

    // --- Whitespace edit to b: re-parse backdates, nothing downstream runs ----
    // The trailing newline changes the file text (so `service(b)` re-executes)
    // but the parsed `Service` is identical, so it backdates.
    b.set_text(&mut db).to(format!("{}\n", svc("billing")));
    let _ = queries::diagnostics(&db, ws);
    let events = db.take_events();
    assert_query_ran(&db, queries::service, b, &events); // input changed → re-parses
    assert_query_not_run(&db, queries::service, a, &events); // sibling untouched
    assert_query_not_run(&db, validate_services, ws, &events); // parsed value unchanged

    // --- Rename b: re-parses and re-validates, but not the sibling -----------
    b.set_text(&mut db).to(svc("payments"));
    let _ = queries::diagnostics(&db, ws);
    let events = db.take_events();
    assert_query_ran(&db, queries::service, b, &events);
    assert_query_not_run(&db, queries::service, a, &events); // sibling still untouched
    assert_query_ran(&db, validate_services, ws, &events); // the name set changed
}

/// The firewall must stay open for `//encore:` directives.
///
/// `structure` deliberately ignores comments so that a doc edit does not re-run
/// the resolver. But an API Framework directive *is* a declaration — adding
/// `//encore:api` turns a function into an endpoint — so the two cases must be
/// told apart. This pins both halves: an ordinary comment edit still backdates,
/// and a directive edit does not.
#[test]
fn directive_edits_reopen_the_structural_firewall() {
    let go_src = |doc: &str| {
        format!(
            "package svc\n\nimport \"context\"\n\nvar _ = context.Background\n\n{doc}\nfunc Get(ctx context.Context) error {{ return nil }}\n"
        )
    };

    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "svc/svc.go".to_string(),
        go_src("// Get does a thing."),
        FileRole::Go,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);
    let _ = queries::resolved_items(&db, file);

    // An ordinary doc-comment edit: the structure is unchanged, so the resolver
    // below it backdates.
    let _ = db.take_events();
    file.set_text(&mut db)
        .to(go_src("// Get does another thing."));
    let _ = queries::resolved_items(&db, file);
    let events = db.take_events();
    assert_query_ran(&db, queries::parse, file, &events);
    assert_query_not_run(&db, queries::resolved_items, file, &events);

    // Adding a directive changes what the file declares, so it must not.
    let _ = db.take_events();
    file.set_text(&mut db)
        .to(go_src("// Get does another thing.\n//encore:api public"));
    let _ = queries::resolved_items(&db, file);
    let events = db.take_events();
    assert_query_ran(&db, queries::resolved_items, file, &events);

    // So does changing one that is already there.
    let _ = db.take_events();
    file.set_text(&mut db)
        .to(go_src("// Get does another thing.\n//encore:api private"));
    let _ = queries::resolved_items(&db, file);
    let events = db.take_events();
    assert_query_ran(&db, queries::resolved_items, file, &events);

    let _ = ws;
}
