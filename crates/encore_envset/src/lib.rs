//! Environment set expressions (`envset`): a small composable expression
//! language for selecting sets of Encore environments, modeled on `svcset`.
//!
//! # Examples
//!
//! - `production` — all production environments (shorthand for `type(production)`)
//! - `production | development` — production and development environments
//! - `type(production, development)` — same, using multi-arg predicate form
//! - `production | name(staging)` — production environments plus the `staging` env
//! - `deployed ~ preview` — all deployed cloud environments except previews
//! - `all` / `none` — every environment / no environment
//!
//! # Operators
//!
//! Precedence from lowest to highest (matching `svcset`):
//!
//! 1. Union: `a | b` or `a, b` (comma is union outside function argument lists)
//! 2. Intersection: `a & b`
//! 3. Difference: `a ~ b`
//! 4. Complement: `~a`
//! 5. Grouping: `(a)`

mod parse;

use std::fmt;

pub use parse::ParseError;

/// The kind of an Encore environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EnvType {
    /// Cloud production environment.
    Production,
    /// Cloud long-lived non-production environment (e.g. development, staging).
    Development,
    /// Cloud ephemeral / PR preview environment.
    Preview,
    /// Local developer environment (`encore run`).
    Local,
    /// Automated test environment (`encore test`).
    Test,
}

impl EnvType {
    /// Every environment type, in canonical order.
    pub const ALL: [EnvType; 5] = [
        EnvType::Production,
        EnvType::Development,
        EnvType::Preview,
        EnvType::Local,
        EnvType::Test,
    ];

    /// Every cloud-deployed environment type (excluding `local` and `test`).
    pub const DEPLOYED: [EnvType; 3] =
        [EnvType::Production, EnvType::Development, EnvType::Preview];

    /// Parses a canonical environment type name.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "production" => Some(Self::Production),
            "development" => Some(Self::Development),
            "preview" => Some(Self::Preview),
            "local" => Some(Self::Local),
            "test" => Some(Self::Test),
            _ => None,
        }
    }

    /// The canonical spelling of this environment type.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Development => "development",
            Self::Preview => "preview",
            Self::Local => "local",
            Self::Test => "test",
        }
    }
}

impl fmt::Display for EnvType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A parsed environment set expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    All,
    None,
    Union(Vec<Expr>),
    Intersect(Vec<Expr>),
    Diff(Box<Expr>, Box<Expr>),
    Complement(Box<Expr>),
    Type(EnvType),
    Name(String),
    NameGlob(String),
}

/// Properties of an environment to test against an [`EnvSet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvInfo<'a> {
    /// The environment's name (e.g. `"production"`, `"staging"`, `"pr-42"`).
    pub name: &'a str,
    /// The environment's type.
    pub env_type: EnvType,
}

/// A parsed and validated environment set expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvSet {
    source: String,
    expr: Expr,
}

impl EnvSet {
    /// Parses an envset expression string.
    pub fn parse(source: &str) -> Result<Self, ParseError> {
        let expr = parse::parse(source)?;
        Ok(Self {
            source: source.to_string(),
            expr,
        })
    }

    /// Constructs an [`EnvSet`] from an already-parsed [`Expr`] and its source text.
    pub fn from_expr(source: String, expr: Expr) -> Self {
        Self { source, expr }
    }

    /// The original source text as written.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The parsed AST.
    pub fn expr(&self) -> &Expr {
        &self.expr
    }

    /// Reports whether `env` belongs to this environment set.
    pub fn matches(&self, env: &EnvInfo<'_>) -> bool {
        eval(&self.expr, env)
    }

    /// Reports whether at least one environment of type `env_type` could match
    /// this set when the environment's name is unknown.
    ///
    /// Evaluates the expression with Kleene three-valued logic so selectors
    /// such as `name(staging)` are treated conservatively as potentially
    /// matching rather than silently dropped.
    pub fn may_match_type(&self, env_type: EnvType) -> bool {
        self.may_match_type_excluding_names(env_type, &[])
    }

    /// Like [`Self::may_match_type`], except environments whose name is in
    /// `covered_names` are treated as already satisfied (excluded from the
    /// universe of uncovered environments). For example, `name(staging)`
    /// returns `false` once `"staging"` is in `covered_names`.
    pub fn may_match_type_excluding_names(
        &self,
        env_type: EnvType,
        covered_names: &[&str],
    ) -> bool {
        eval_for_type(&self.expr, env_type, covered_names) != Some(false)
    }
}

/// Evaluates `expr` against an uncovered environment whose `env_type` is known
/// while its name is unknown (other than not being in `covered_names`). Returns
/// `Some(true)` if every such environment matches, `Some(false)` if none can,
/// and `None` if matching depends on the environment's name.
fn eval_for_type(expr: &Expr, env_type: EnvType, covered_names: &[&str]) -> Option<bool> {
    match expr {
        Expr::All => Some(true),
        Expr::None => Some(false),
        Expr::Type(t) => Some(*t == env_type),
        Expr::Name(name) => {
            if covered_names.contains(&name.as_str()) {
                Some(false)
            } else {
                None
            }
        }
        Expr::NameGlob(pattern) => {
            if pattern.chars().all(|c| c == '*') {
                Some(true)
            } else {
                None
            }
        }
        Expr::Complement(inner) => eval_for_type(inner, env_type, covered_names).map(|b| !b),
        Expr::Diff(left, right) => and3(
            eval_for_type(left, env_type, covered_names),
            eval_for_type(right, env_type, covered_names).map(|b| !b),
        ),
        Expr::Union(items) => {
            let mut result = Some(false);
            for item in items {
                result = or3(result, eval_for_type(item, env_type, covered_names));
                if result == Some(true) {
                    return Some(true);
                }
            }
            result
        }
        Expr::Intersect(items) => {
            let mut result = Some(true);
            for item in items {
                result = and3(result, eval_for_type(item, env_type, covered_names));
                if result == Some(false) {
                    return Some(false);
                }
            }
            result
        }
    }
}

fn and3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

fn or3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// Evaluates `expr` against `env`.
pub fn eval(expr: &Expr, env: &EnvInfo<'_>) -> bool {
    match expr {
        Expr::All => true,
        Expr::None => false,
        Expr::Union(items) => items.iter().any(|e| eval(e, env)),
        Expr::Intersect(items) => items.iter().all(|e| eval(e, env)),
        Expr::Diff(left, right) => eval(left, env) && !eval(right, env),
        Expr::Complement(inner) => !eval(inner, env),
        Expr::Type(t) => env.env_type == *t,
        Expr::Name(name) => env.name == name,
        Expr::NameGlob(pattern) => glob_match(pattern, env.name),
    }
}

/// Matches `text` against a glob `pattern` supporting `*` (zero or more chars)
/// and `?` (any single char).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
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
    use super::*;

    fn env(name: &str, env_type: EnvType) -> EnvInfo<'_> {
        EnvInfo { name, env_type }
    }

    #[test]
    fn parses_bare_env_types_and_presets() {
        let prod = EnvSet::parse("production").unwrap();
        assert_eq!(prod.expr(), &Expr::Type(EnvType::Production));
        assert!(prod.matches(&env("prod", EnvType::Production)));
        assert!(!prod.matches(&env("production", EnvType::Development)));

        let deployed = EnvSet::parse("deployed").unwrap();
        assert!(deployed.may_match_type(EnvType::Production));
        assert!(deployed.may_match_type(EnvType::Development));
        assert!(deployed.may_match_type(EnvType::Preview));
        assert!(!deployed.may_match_type(EnvType::Local));
        assert!(!deployed.may_match_type(EnvType::Test));

        let all = EnvSet::parse("all").unwrap();
        for t in EnvType::ALL {
            assert!(all.may_match_type(t));
        }
        assert_eq!(EnvSet::parse("all()").unwrap().expr(), &Expr::All);

        let none = EnvSet::parse("none").unwrap();
        for t in EnvType::ALL {
            assert!(!none.may_match_type(t));
        }
        assert_eq!(EnvSet::parse("none()").unwrap().expr(), &Expr::None);
    }

    #[test]
    fn parses_predicates_and_multi_arg_forms() {
        let s = EnvSet::parse("type(production, development)").unwrap();
        assert!(s.may_match_type(EnvType::Production));
        assert!(s.may_match_type(EnvType::Development));
        assert!(!s.may_match_type(EnvType::Preview));

        let named = EnvSet::parse("production | name(staging, eu-prod)").unwrap();
        assert!(named.matches(&env("main", EnvType::Production)));
        assert!(named.matches(&env("staging", EnvType::Development)));
        assert!(named.matches(&env("eu-prod", EnvType::Development)));
        assert!(!named.matches(&env("dev", EnvType::Development)));
    }

    #[test]
    fn parses_operators_and_precedence() {
        // Difference & complement
        let s = EnvSet::parse("deployed ~ preview").unwrap();
        assert!(s.may_match_type(EnvType::Production));
        assert!(s.may_match_type(EnvType::Development));
        assert!(!s.may_match_type(EnvType::Preview));
        assert!(!s.may_match_type(EnvType::Local));

        // Complement
        let s = EnvSet::parse("~local & ~test").unwrap();
        assert!(s.may_match_type(EnvType::Production));
        assert!(s.may_match_type(EnvType::Development));
        assert!(s.may_match_type(EnvType::Preview));
        assert!(!s.may_match_type(EnvType::Local));
        assert!(!s.may_match_type(EnvType::Test));

        // Precedence: & binds tighter than |, ~ binds tighter than &
        let s = EnvSet::parse("production | development & ~name(sandbox)").unwrap();
        assert!(s.matches(&env("sandbox", EnvType::Production)));
        assert!(s.matches(&env("staging", EnvType::Development)));
        assert!(!s.matches(&env("sandbox", EnvType::Development)));

        // Comma as union at top level and inside grouped parentheses
        let s = EnvSet::parse("production, name(staging)").unwrap();
        assert!(s.matches(&env("main", EnvType::Production)));
        assert!(s.matches(&env("staging", EnvType::Development)));

        let s = EnvSet::parse("(production, development)").unwrap();
        assert!(s.may_match_type(EnvType::Production));
        assert!(s.may_match_type(EnvType::Development));
        assert!(!s.may_match_type(EnvType::Preview));

        let s = EnvSet::parse("deployed & (production, name(staging))").unwrap();
        assert!(s.matches(&env("main", EnvType::Production)));
        assert!(s.matches(&env("staging", EnvType::Development)));
        assert!(!s.matches(&env("dev", EnvType::Development)));
        assert!(!s.matches(&env("staging", EnvType::Local)));

        // Glob on env names
        let s = EnvSet::parse(r#"name(glob:"pr-*")"#).unwrap();
        assert!(s.matches(&env("pr-123", EnvType::Preview)));
        assert!(!s.matches(&env("staging", EnvType::Development)));
    }

    #[test]
    fn rejects_invalid_expressions_with_helpful_messages() {
        let err = EnvSet::parse("").unwrap_err().to_string();
        assert!(err.contains("empty"), "{err}");

        let err = EnvSet::parse("prod").unwrap_err().to_string();
        assert!(err.contains("production"), "{err}");

        let err = EnvSet::parse("dev").unwrap_err().to_string();
        assert!(err.contains("development"), "{err}");

        let err = EnvSet::parse("ephemeral").unwrap_err().to_string();
        assert!(err.contains("preview"), "{err}");

        let err = EnvSet::parse("staging").unwrap_err().to_string();
        assert!(err.contains("name(staging)"), "{err}");

        assert!(EnvSet::parse("type()").is_err());
        assert!(EnvSet::parse("name()").is_err());
        assert!(EnvSet::parse("cloud(aws)").is_err());
        assert!(EnvSet::parse("region(us-east-1)").is_err());
        assert!(EnvSet::parse("all(production)").is_err());
        assert!(EnvSet::parse("production |").is_err());
        assert!(EnvSet::parse("(production").is_err());
        assert!(EnvSet::parse(r#"name(glob:"")"#).is_err());
    }

    #[test]
    fn may_match_type_handles_unknown_name() {
        // Named environments could have any type unless restricted by type(...).
        let staging = EnvSet::parse("name(staging)").unwrap();
        assert!(staging.may_match_type(EnvType::Production));
        assert!(staging.may_match_type(EnvType::Development));
        assert!(staging.may_match_type(EnvType::Preview));

        let deployed_staging = EnvSet::parse("deployed & name(staging)").unwrap();
        assert!(deployed_staging.may_match_type(EnvType::Production));
        assert!(deployed_staging.may_match_type(EnvType::Development));
        assert!(!deployed_staging.may_match_type(EnvType::Local));

        // Negating a name still leaves other environments of the same type matching.
        let prod_except_canary = EnvSet::parse("production ~ name(canary)").unwrap();
        assert!(prod_except_canary.may_match_type(EnvType::Production));
        assert!(!prod_except_canary.may_match_type(EnvType::Development));

        // Covered specific environment names satisfy name(...) requirements.
        assert!(!staging.may_match_type_excluding_names(EnvType::Production, &["staging"]));
        assert!(!staging.may_match_type_excluding_names(EnvType::Development, &["staging"]));
        assert!(!staging.may_match_type_excluding_names(EnvType::Preview, &["staging"]));
        assert!(
            !deployed_staging.may_match_type_excluding_names(EnvType::Development, &["staging"])
        );

        // Partial coverage leaves uncovered names reported.
        let two_names = EnvSet::parse("name(staging, qa)").unwrap();
        assert!(two_names.may_match_type_excluding_names(EnvType::Development, &["staging"]));
        assert!(
            !two_names.may_match_type_excluding_names(EnvType::Development, &["staging", "qa"])
        );

        // Covering only an excluded name does not satisfy the rest of production.
        assert!(
            prod_except_canary.may_match_type_excluding_names(EnvType::Production, &["canary"])
        );
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("eu-*", "eu-west-1"));
        assert!(glob_match("eu-*", "eu-"));
        assert!(!glob_match("eu-*", "us-east-1"));
        assert!(glob_match("pr-??", "pr-42"));
        assert!(!glob_match("pr-??", "pr-420"));
        assert!(glob_match("*prod*", "eu-prod-1"));
        assert!(glob_match("*", ""));
    }
}
