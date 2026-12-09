//! Evaluates parsed svcset expressions against application metadata.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};

use super::Error;
use super::ast::Expr;
use crate::metapb::{Data, Lang};

/// An unordered set of service names.
type Set = HashSet<String>;

/// Evaluates a parsed svcset expression against application metadata.
///
/// The expression must already have its aliases resolved (which [`super::parse`]
/// does). Returns the matching service names in sorted order.
pub fn eval(expr: &Expr, md: &Data) -> Result<Vec<String>, Error> {
    eval_with_suites(expr, md, &[])
}

/// What [`eval_lenient`] selects.
#[derive(Debug)]
pub struct Selection {
    /// The matching service names, in sorted order.
    pub names: Vec<String>,
    /// An [`Error::UnknownService`] for each name in the expression that no
    /// service has, to report.
    pub unknown: Vec<Error>,
}

/// [`eval`], with a name no service has selecting nothing rather than failing
/// the evaluation, and returned to be reported. For `encore run`, which goes
/// on with the rest of a selection: a typo is said, and a service removed from
/// the app while a selection names it leaves the rest selecting what it does.
pub fn eval_lenient(expr: &Expr, md: &Data) -> Result<Selection, Error> {
    let mut ctx = Context::new(md);
    ctx.lenient = true;
    let result = ctx.eval(expr)?;
    let mut names: Vec<String> = result.into_iter().collect();
    names.sort();
    let unknown = ctx
        .unknown
        .take()
        .iter()
        .map(|name| ctx.unknown_service(name))
        .collect();
    Ok(Selection { names, unknown })
}

/// A system test suite, as a selection sees it: something `encore test` runs
/// beside the services' own tests, selected by the same expressions. A
/// frontend with tests of its own is selected the same way
/// ([`Suite::frontend`]).
#[derive(Debug, Clone)]
pub struct Suite<'a> {
    pub name: &'a str,
    pub lang: Lang,
    /// The services its tests can reach: it depends on each.
    pub services: &'a [String],
    /// Whether it is a frontend's own tests rather than a system test
    /// suite: `kind(frontend)` then, and no `kind(suite)`.
    pub frontend: bool,
}

/// [`eval`], over the services and `suites` together: what `encore test`
/// selects from. A suite is selected by its name, by `kind(suite)`, by
/// `lang(..)` and by a pattern, and `all()` holds them; it depends on the
/// services it reaches, so `::orders` holds the suites that test `orders`.
/// `has(..)` holds services only, as a suite is granted nothing. Returns the
/// matching names in sorted order.
pub fn eval_with_suites(
    expr: &Expr,
    md: &Data,
    suites: &[Suite<'_>],
) -> Result<Vec<String>, Error> {
    let mut ctx = Context::new(md);
    for suite in suites {
        ctx.all.insert(suite.name.to_string());
        ctx.suites.insert(suite.name.to_string(), suite.lang);
        if suite.frontend {
            ctx.frontends.insert(suite.name.to_string());
        }
        let reached: Set = suite
            .services
            .iter()
            .filter(|s| ctx.rdeps.contains_key(*s))
            .cloned()
            .collect();
        for service in &reached {
            ctx.rdeps
                .get_mut(service)
                .unwrap()
                .insert(suite.name.to_string());
        }
        ctx.deps.insert(suite.name.to_string(), reached);
        ctx.rdeps.entry(suite.name.to_string()).or_default();
    }
    let result = ctx.eval(expr)?;
    let mut names: Vec<String> = result.into_iter().collect();
    names.sort();
    Ok(names)
}

/// Precomputed data for evaluating expressions.
struct Context<'a> {
    md: &'a Data,
    /// All service names, and the suites' when there are any.
    all: Set,
    /// The system test suites, with their languages, and the frontends
    /// with tests of their own among them.
    suites: HashMap<String, Lang>,
    /// Which of [`suites`](Self::suites) are frontends.
    frontends: Set,
    /// service → services it calls.
    deps: HashMap<String, Set>,
    /// service → services that call it.
    rdeps: HashMap<String, Set>,
    /// Whether an unknown name selects nothing instead of being an error
    /// ([`eval_lenient`]), collected in [`unknown`](Self::unknown).
    lenient: bool,
    unknown: RefCell<BTreeSet<String>>,
}

impl<'a> Context<'a> {
    fn new(md: &'a Data) -> Self {
        let mut ctx = Context {
            md,
            all: Set::new(),
            suites: HashMap::new(),
            frontends: Set::new(),
            deps: HashMap::new(),
            rdeps: HashMap::new(),
            lenient: false,
            unknown: RefCell::default(),
        };

        let Some(resources) = md.resources.as_ref() else {
            return ctx;
        };

        for name in resources.services.keys() {
            ctx.all.insert(name.clone());
            ctx.deps.insert(name.clone(), Set::new());
            ctx.rdeps.insert(name.clone(), Set::new());
        }

        // Build the dependency graph from ServiceDef.resource_usage.services.
        for (name, svc) in &resources.services {
            let Some(usage) = svc.def.as_ref().and_then(|d| d.resource_usage.as_ref()) else {
                continue;
            };
            for su in &usage.services {
                let target = &su.service;
                if !target.is_empty() && ctx.all.contains(target) {
                    ctx.deps.get_mut(name).unwrap().insert(target.clone());
                    ctx.rdeps.get_mut(target).unwrap().insert(name.clone());
                }
            }
        }

        ctx
    }

    fn eval(&self, expr: &Expr) -> Result<Set, Error> {
        match expr {
            Expr::Union { left, right, .. } => {
                let l = self.eval(left)?;
                let r = self.eval(right)?;
                Ok(l.union(&r).cloned().collect())
            }
            Expr::Intersect { left, right, .. } => {
                let l = self.eval(left)?;
                let r = self.eval(right)?;
                Ok(l.intersection(&r).cloned().collect())
            }
            Expr::Diff { left, right, .. } => {
                let l = self.eval(left)?;
                let r = self.eval(right)?;
                Ok(l.difference(&r).cloned().collect())
            }
            Expr::Complement { operand, .. } => {
                let o = self.eval(operand)?;
                Ok(self.all.difference(&o).cloned().collect())
            }
            Expr::TransitiveDeps { operand, .. } => {
                let roots = self.eval(operand)?;
                Ok(transitive_closure(&roots, &self.deps))
            }
            Expr::TransitiveRDeps { operand, .. } => {
                let roots = self.eval(operand)?;
                Ok(transitive_closure(&roots, &self.rdeps))
            }
            Expr::DirectDeps { operand, .. } => {
                let o = self.eval(operand)?;
                Ok(self.direct(&o, &self.deps))
            }
            Expr::DirectRDeps { operand, .. } => {
                let o = self.eval(operand)?;
                Ok(self.direct(&o, &self.rdeps))
            }
            Expr::FuncCall { name, args, .. } => self.eval_func(name, args),
            Expr::Pattern {
                prefix, pattern, ..
            } => self.eval_pattern(prefix, pattern),
            // An unknown name is refused, or reported when lenient, rather
            // than silently selecting nothing: it is a typo far more often
            // than a service meant to be gone, and an empty selection only
            // shows up later, as nothing started.
            Expr::Name { name, .. } => {
                if self.all.contains(name) {
                    return Ok(Set::from([name.clone()]));
                }
                if self.lenient {
                    self.unknown.borrow_mut().insert(name.clone());
                    return Ok(Set::new());
                }
                Err(self.unknown_service(name))
            }
        }
    }

    /// The error for `name`, which no service has: how to write the built-in
    /// if it is one's name, else the closest name if there is one.
    fn unknown_service(&self, name: &str) -> Error {
        let hint = match super::builtin_usage(name) {
            Some(usage) => Some(format!("for the built-in, write `{usage}`")),
            None => closest(name, &self.all).map(|n| format!("did you mean `{n}`?")),
        };
        Error::UnknownService {
            name: name.to_string(),
            hint,
        }
    }

    /// Collects the direct neighbours of every service in `roots` (exclusive of
    /// the roots themselves), following `graph`.
    fn direct(&self, roots: &Set, graph: &HashMap<String, Set>) -> Set {
        let mut result = Set::new();
        for svc in roots {
            if let Some(neighbours) = graph.get(svc) {
                for n in neighbours {
                    result.insert(n.clone());
                }
            }
        }
        result
    }

    fn eval_func(&self, name: &str, args: &[Expr]) -> Result<Set, Error> {
        match name {
            "all" => {
                if !args.is_empty() {
                    return Err(Error::NoArgs {
                        func: "all",
                        got: args.len(),
                    });
                }
                Ok(self.all.clone())
            }
            "none" => {
                if !args.is_empty() {
                    return Err(Error::NoArgs {
                        func: "none",
                        got: args.len(),
                    });
                }
                Ok(Set::new())
            }
            "lang" => {
                let arg = self.single_name_arg("lang", args)?;
                self.eval_lang(arg)
            }
            "has" => {
                let arg = self.single_name_arg("has", args)?;
                self.eval_has(arg)
            }
            "kind" => match self.single_name_arg("kind", args)? {
                "suite" => Ok(self
                    .suites
                    .keys()
                    .filter(|name| !self.frontends.contains(*name))
                    .cloned()
                    .collect()),
                "frontend" => Ok(self.frontends.clone()),
                "service" => Ok(self
                    .all
                    .iter()
                    .filter(|name| !self.suites.contains_key(*name))
                    .cloned()
                    .collect()),
                kind => Err(Error::UnknownKind {
                    kind: kind.to_string(),
                }),
            },
            _ => Err(Error::UnknownFunction {
                name: name.to_string(),
            }),
        }
    }

    /// Validates that `func` was called with exactly one name argument.
    fn single_name_arg<'e>(&self, func: &'static str, args: &'e [Expr]) -> Result<&'e str, Error> {
        if args.len() != 1 {
            return Err(Error::OneArg {
                func,
                got: args.len(),
            });
        }
        name_arg(&args[0]).ok_or(Error::ArgMustBeName { func })
    }

    fn eval_lang(&self, lang: &str) -> Result<Set, Error> {
        let target = match lang {
            "go" => Lang::Go,
            "ts" | "typescript" => Lang::Typescript,
            "rust" | "rs" => Lang::Rust,
            "python" | "py" => Lang::Python,
            _ => {
                return Err(Error::UnknownLang {
                    lang: lang.to_string(),
                });
            }
        };

        let mut result: Set = self
            .suites
            .iter()
            .filter(|(_, lang)| **lang == target)
            .map(|(name, _)| name.clone())
            .collect();
        let Some(resources) = self.md.resources.as_ref() else {
            return Ok(result);
        };
        for (name, svc) in &resources.services {
            if let Some(def) = svc.def.as_ref()
                && def.language() == target
            {
                result.insert(name.clone());
            }
        }
        Ok(result)
    }

    fn eval_has(&self, kind: &str) -> Result<Set, Error> {
        let mut result = Set::new();
        let Some(resources) = self.md.resources.as_ref() else {
            return Ok(result);
        };

        // Helper: the resource usage of a service, if any.
        let usage =
            |svc: &crate::metapb::Service| svc.def.as_ref().and_then(|d| d.resource_usage.clone());

        match kind {
            "db" => {
                for (name, svc) in &resources.services {
                    if usage(svc).is_some_and(|u| !u.sql_databases.is_empty()) {
                        result.insert(name.clone());
                    }
                }
            }
            "clickhouse" => {
                for (name, svc) in &resources.services {
                    if usage(svc).is_some_and(|u| !u.clickhouse_databases.is_empty()) {
                        result.insert(name.clone());
                    }
                }
            }
            "pubsub" => {
                for (name, svc) in &resources.services {
                    if usage(svc).is_some_and(|u| {
                        !u.pubsub_topics.is_empty() || !u.pubsub_subscriptions.is_empty()
                    }) {
                        result.insert(name.clone());
                    }
                }
            }
            // A cache cluster is a Redis database: `cache` is what the SDKs
            // that declare those call it.
            "redis" | "cache" => {
                for (name, svc) in &resources.services {
                    if usage(svc).is_some_and(|u| !u.redis_databases.is_empty()) {
                        result.insert(name.clone());
                    }
                }
            }
            "cron" => {
                for name in resources.services.keys() {
                    for cj in resources.cron_jobs.values() {
                        if cj.def.as_ref().is_some_and(|d| d.target_service == *name) {
                            result.insert(name.clone());
                            break;
                        }
                    }
                }
            }
            "bucket" => {
                for (name, svc) in &resources.services {
                    if usage(svc).is_some_and(|u| !u.buckets.is_empty()) {
                        result.insert(name.clone());
                    }
                }
            }
            "secrets" => {
                for (name, svc) in &resources.services {
                    if usage(svc).is_some_and(|u| !u.secrets.is_empty()) {
                        result.insert(name.clone());
                    }
                }
            }
            _ => {
                return Err(Error::UnknownResourceKind {
                    kind: kind.to_string(),
                });
            }
        }
        Ok(result)
    }

    fn eval_pattern(&self, prefix: &str, pattern: &str) -> Result<Set, Error> {
        match prefix {
            "glob" => {
                let mut result = Set::new();
                for name in &self.all {
                    if glob_match(pattern, name) {
                        result.insert(name.clone());
                    }
                }
                Ok(result)
            }
            _ => Err(Error::UnknownPatternPrefix {
                prefix: prefix.to_string(),
            }),
        }
    }
}

/// Computes the transitive closure from `roots` following `graph`. The result
/// includes the roots themselves.
fn transitive_closure(roots: &Set, graph: &HashMap<String, Set>) -> Set {
    let mut result = Set::new();
    for root in roots {
        visit(root, graph, &mut result);
    }
    result
}

fn visit(name: &str, graph: &HashMap<String, Set>, result: &mut Set) {
    if result.contains(name) {
        return;
    }
    result.insert(name.to_string());
    if let Some(next) = graph.get(name) {
        for n in next {
            visit(n, graph, result);
        }
    }
}

/// The name in `names` close enough to `name` to be what was meant.
fn closest<'a>(name: &str, names: &'a Set) -> Option<&'a str> {
    names
        .iter()
        .map(|n| (distance(name, n), n.as_str()))
        .filter(|(d, n)| *d <= 2.max(n.len() / 4))
        .min()
        .map(|(_, n)| n)
}

/// The Levenshtein distance between `a` and `b`.
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// Returns the name of a bare-name argument, or `None` if it isn't one.
fn name_arg(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name { name, .. } => Some(name),
        _ => None,
    }
}

/// Reports whether `name` matches the wildcard `pattern`, supporting `*` (any
/// run of characters) and `?` (a single character). Service names contain no
/// path separators, so this covers the subset of Go's `filepath.Match`
/// semantics the svcset glob patterns rely on.
fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = name.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    // Backtracking point: (pattern index just after the last '*', name index).
    let mut star: Option<(usize, usize)> = None;

    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi + 1, si));
            pi += 1;
        } else if let Some((resume_pi, resume_si)) = star {
            // The most recent '*' absorbs one more character of the name.
            pi = resume_pi;
            si = resume_si + 1;
            star = Some((resume_pi, si));
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::metapb;

    fn svc_usage(service: &str) -> metapb::ServiceUsage {
        metapb::ServiceUsage {
            service: service.to_string(),
            ..Default::default()
        }
    }

    fn db_usage(database: &str) -> metapb::SqlDatabaseUsage {
        metapb::SqlDatabaseUsage {
            database: database.to_string(),
            ..Default::default()
        }
    }

    /// Builds a service with the given language and resource usage.
    fn service(name: &str, lang: metapb::Lang, usage: metapb::ResourceUsage) -> metapb::Service {
        metapb::Service {
            name: name.to_string(),
            def: Some(metapb::ServiceDef {
                language: lang as i32,
                resource_usage: Some(usage),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    // Builds Data matching this service graph:
    //
    //  frontend (ts) → users, billing
    //  users    (go) → billing, notifications  [has: db, secrets]
    //  billing  (go) → notifications           [has: db, cache]
    //  notifications (go)                       [has: pubsub]
    //  analytics (go)                           [has: db, bucket]
    //  test_worker (ts)                         [has: cron]
    fn fixture() -> metapb::Data {
        use metapb::Lang::{Go, Typescript};

        let frontend = service(
            "frontend",
            Typescript,
            metapb::ResourceUsage {
                services: vec![svc_usage("users"), svc_usage("billing")],
                ..Default::default()
            },
        );

        let users = service(
            "users",
            Go,
            metapb::ResourceUsage {
                services: vec![svc_usage("billing"), svc_usage("notifications")],
                sql_databases: vec![db_usage("users-db")],
                secrets: vec![metapb::SecretUsage {
                    secret: "api-key".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );

        let billing = service(
            "billing",
            Go,
            metapb::ResourceUsage {
                services: vec![svc_usage("notifications")],
                sql_databases: vec![db_usage("billing-db")],
                redis_databases: vec![metapb::RedisDatabaseUsage {
                    database: "main".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );

        let notifications = service(
            "notifications",
            Go,
            metapb::ResourceUsage {
                pubsub_topics: vec![metapb::PubSubTopicUsage {
                    topic: "alerts".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );

        let analytics = service(
            "analytics",
            Go,
            metapb::ResourceUsage {
                sql_databases: vec![db_usage("analytics-db")],
                buckets: vec![metapb::BucketUsage {
                    bucket: "reports".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );

        let test_worker = service("test_worker", Typescript, metapb::ResourceUsage::default());

        let services = BTreeMap::from([
            ("frontend".to_string(), frontend),
            ("users".to_string(), users),
            ("billing".to_string(), billing),
            ("notifications".to_string(), notifications),
            ("analytics".to_string(), analytics),
            ("test_worker".to_string(), test_worker),
        ]);

        let cron_jobs = BTreeMap::from([(
            "test-cron".to_string(),
            metapb::CronJob {
                name: "test-cron".to_string(),
                def: Some(metapb::CronJobDef {
                    target_service: "test_worker".to_string(),
                    target_path: "/run".to_string(),
                    ..Default::default()
                }),
            },
        )]);

        metapb::Data {
            resources: Some(metapb::Resources {
                services,
                cron_jobs,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn run(input: &str, md: &metapb::Data) -> Vec<String> {
        let expr = super::super::parse(input, &HashMap::new())
            .unwrap_or_else(|e| panic!("parse({input:?}): {e}"));
        eval(&expr, md).unwrap_or_else(|e| panic!("eval({input:?}): {e}"))
    }

    fn v(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn basic_names() {
        let md = fixture();
        assert_eq!(run("users", &md), v(&["users"]));
    }

    #[test]
    fn unknown_names() {
        let md = fixture();
        let cases = [
            (
                "billng",
                "unknown service `billng`; did you mean `billing`?",
            ),
            ("users | notifcations", "did you mean `notifications`?"),
            ("~userz::", "did you mean `users`?"),
            (
                "all",
                "unknown service `all`; for the built-in, write `all()`",
            ),
            ("users | lang", "for the built-in, write `lang(<language>)`"),
            ("glob", r#"for the built-in, write `glob:"<pattern>"`"#),
        ];
        for (input, want) in cases {
            let expr = super::super::parse(input, &HashMap::new()).unwrap();
            let err = eval(&expr, &md).expect_err(&format!("expected error for {input:?}"));
            assert!(
                err.to_string().ends_with(want),
                "input {input:?}: {err} does not end with {want:?}"
            );
        }
        // Nothing close enough is suggested.
        let expr = super::super::parse("nonexistent", &HashMap::new()).unwrap();
        assert_eq!(
            eval(&expr, &md).unwrap_err().to_string(),
            "unknown service `nonexistent`"
        );
    }

    #[test]
    fn lenient_unknown_names_select_nothing_and_are_reported() {
        let md = fixture();
        let run = |input: &str| {
            let expr = super::super::parse(input, &HashMap::new()).unwrap();
            let selection = eval_lenient(&expr, &md).unwrap();
            let unknown: Vec<String> = selection.unknown.iter().map(|e| e.to_string()).collect();
            (selection.names, unknown)
        };
        assert_eq!(run("users"), (v(&["users"]), vec![]));
        assert_eq!(
            run("removed | lang(ts)"),
            (
                v(&["frontend", "test_worker"]),
                v(&["unknown service `removed`"])
            )
        );
        assert_eq!(
            run("users | billng | billng::"),
            (
                v(&["users"]),
                v(&["unknown service `billng`; did you mean `billing`?"])
            )
        );
        assert_eq!(
            run("all ~ users"),
            (
                vec![],
                v(&["unknown service `all`; for the built-in, write `all()`"])
            )
        );
        // Other errors are errors still.
        let expr = super::super::parse("lang(ruby)", &HashMap::new()).unwrap();
        assert!(eval_lenient(&expr, &md).is_err());
    }

    #[test]
    fn selections_that_are_empty_are_not_errors() {
        let md = fixture();
        assert_eq!(run("none()", &md), Vec::<String>::new());
        assert_eq!(run("users & billing", &md), Vec::<String>::new());
        assert_eq!(run("analytics::frontend", &md), Vec::<String>::new());
    }

    #[test]
    fn union() {
        assert_eq!(run("users | billing", &fixture()), v(&["billing", "users"]));
    }

    #[test]
    fn intersect() {
        assert_eq!(
            run("lang(go) & has(db)", &fixture()),
            v(&["analytics", "billing", "users"])
        );
    }

    #[test]
    fn diff() {
        assert_eq!(
            run("has(db) ~ analytics", &fixture()),
            v(&["billing", "users"])
        );
    }

    #[test]
    fn complement() {
        assert_eq!(
            run("~lang(go)", &fixture()),
            v(&["frontend", "test_worker"])
        );
    }

    #[test]
    fn transitive_deps() {
        assert_eq!(
            run("frontend::", &fixture()),
            v(&["billing", "frontend", "notifications", "users"])
        );
    }

    #[test]
    fn transitive_rdeps() {
        assert_eq!(
            run("::notifications", &fixture()),
            v(&["billing", "frontend", "notifications", "users"])
        );
    }

    #[test]
    fn direct_deps() {
        assert_eq!(run("frontend+", &fixture()), v(&["billing", "users"]));
    }

    #[test]
    fn direct_rdeps() {
        assert_eq!(run("notifications-", &fixture()), v(&["billing", "users"]));
    }

    #[test]
    fn func_all() {
        assert_eq!(
            run("all()", &fixture()),
            v(&[
                "analytics",
                "billing",
                "frontend",
                "notifications",
                "test_worker",
                "users"
            ])
        );
    }

    #[test]
    fn func_none() {
        assert_eq!(run("none()", &fixture()), Vec::<String>::new());
    }

    #[test]
    fn func_lang() {
        let md = fixture();
        assert_eq!(
            run("lang(go)", &md),
            v(&["analytics", "billing", "notifications", "users"])
        );
        assert_eq!(run("lang(ts)", &md), v(&["frontend", "test_worker"]));
    }

    #[test]
    fn func_has() {
        let md = fixture();
        assert_eq!(run("has(db)", &md), v(&["analytics", "billing", "users"]));
        assert_eq!(run("has(pubsub)", &md), v(&["notifications"]));
        assert_eq!(run("has(cache)", &md), v(&["billing"]));
        assert_eq!(run("has(redis)", &md), v(&["billing"]));
        assert_eq!(run("has(cron)", &md), v(&["test_worker"]));
        assert_eq!(run("has(bucket)", &md), v(&["analytics"]));
        assert_eq!(run("has(secrets)", &md), v(&["users"]));
    }

    #[test]
    fn glob() {
        let md = fixture();
        assert_eq!(run(r#"glob:"*_worker""#, &md), v(&["test_worker"]));
        assert_eq!(run(r#"glob:"*ill*""#, &md), v(&["billing"]));
        assert_eq!(
            run(r#"glob:"*""#, &md),
            v(&[
                "analytics",
                "billing",
                "frontend",
                "notifications",
                "test_worker",
                "users"
            ])
        );
    }

    #[test]
    fn complex() {
        let md = fixture();
        assert_eq!(run("frontend:: & has(db)", &md), v(&["billing", "users"]));
        assert_eq!(
            run("all() ~ lang(ts)", &md),
            v(&["analytics", "billing", "notifications", "users"])
        );
    }

    #[test]
    fn infix_colon_colon() {
        let md = fixture();
        assert_eq!(run("billing::users", &md), Vec::<String>::new());
        assert_eq!(
            run("frontend::notifications", &md),
            v(&["billing", "frontend", "notifications", "users"])
        );
    }

    #[test]
    fn eval_errors() {
        let md = fixture();
        let cases = [
            ("foo()", "unknown function"),
            ("all(x)", "all() takes no arguments"),
            ("none(x)", "none() takes no arguments"),
            ("lang(go, ts)", "lang() takes exactly 1 argument"),
            ("lang(ruby)", "unknown language"),
            ("has()", "has() takes exactly 1 argument"),
            ("has(mongo)", "unknown resource kind"),
            ("kind(worker)", "unknown kind"),
            ("kind()", "kind() takes exactly 1 argument"),
            ("tag(public)", "unknown function"),
            ("exposed()", "unknown function"),
            (r#"regex:"foo""#, "unknown pattern prefix"),
        ];
        for (input, want) in cases {
            let expr = super::super::parse(input, &HashMap::new()).unwrap();
            let err = eval(&expr, &md).expect_err(&format!("expected error for {input:?}"));
            assert!(
                err.to_string().contains(want),
                "input {input:?}: {err:?} missing {want:?}"
            );
        }
    }

    #[test]
    fn suites_are_selected_beside_services() {
        let md = fixture();
        let reached = v(&["users", "billing"]);
        let suites = [
            Suite {
                name: "checkout",
                lang: metapb::Lang::Typescript,
                services: &reached,
                frontend: false,
            },
            Suite {
                name: "smoke",
                lang: metapb::Lang::Go,
                services: &[],
                frontend: false,
            },
            Suite {
                name: "web",
                lang: metapb::Lang::Typescript,
                services: &[],
                frontend: true,
            },
        ];
        let run = |input: &str| {
            let expr = super::super::parse(input, &HashMap::new()).unwrap();
            eval_with_suites(&expr, &md, &suites).unwrap()
        };
        assert_eq!(run("checkout"), v(&["checkout"]));
        assert_eq!(run("kind(suite)"), v(&["checkout", "smoke"]));
        assert_eq!(
            run("kind(service)"),
            v(&[
                "analytics",
                "billing",
                "frontend",
                "notifications",
                "test_worker",
                "users"
            ])
        );
        // A frontend with tests of its own is neither.
        assert_eq!(run("kind(frontend)"), v(&["web"]));
        assert_eq!(run("web"), v(&["web"]));
        assert_eq!(run("all()").len(), 9);
        assert_eq!(run("lang(ts) & kind(suite)"), v(&["checkout"]));
        assert_eq!(run("glob:\"s*\""), v(&["smoke"]));
        // A suite is granted nothing, so it has nothing.
        assert_eq!(run("has(db) & kind(suite)"), Vec::<String>::new());
        // It depends on what its tests reach: the suites that test billing,
        // and what one's tests can touch.
        assert_eq!(run("::billing & kind(suite)"), v(&["checkout"]));
        assert_eq!(
            run("checkout::"),
            v(&["billing", "checkout", "notifications", "users"])
        );
    }

    #[test]
    fn without_suites_every_kind_is_a_service() {
        let md = fixture();
        assert_eq!(run("kind(suite)", &md), Vec::<String>::new());
        assert_eq!(run("kind(service)", &md).len(), 6);
        let expr = super::super::parse("checkout", &HashMap::new()).unwrap();
        assert_eq!(
            eval(&expr, &md).unwrap_err().to_string(),
            "unknown service `checkout`"
        );
    }

    #[test]
    fn suites_are_suggested_beside_services() {
        let reached = v(&["users"]);
        let suites = [Suite {
            name: "checkout",
            lang: metapb::Lang::Typescript,
            services: &reached,
            frontend: false,
        }];
        let expr = super::super::parse("chekout", &HashMap::new()).unwrap();
        let err = eval_with_suites(&expr, &fixture(), &suites).unwrap_err();
        assert_eq!(
            err.to_string(),
            "unknown service `chekout`; did you mean `checkout`?"
        );
    }

    #[test]
    fn empty_metadata() {
        let md = metapb::Data::default();
        assert_eq!(run("all()", &md), Vec::<String>::new());
        assert_eq!(run("none()", &md), Vec::<String>::new());
    }
}
