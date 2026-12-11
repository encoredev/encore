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
//! - `production & cloud(aws)` — production environments hosted on AWS
//! - `production & region(glob:"eu-*")` — production environments in EU regions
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

/// The cloud provider hosting an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CloudProvider {
    Aws,
    Gcp,
    Azure,
    Encore,
    Local,
}

impl CloudProvider {
    /// Parses a cloud provider name (case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "aws" => Some(Self::Aws),
            "gcp" => Some(Self::Gcp),
            "azure" => Some(Self::Azure),
            "encore" => Some(Self::Encore),
            "local" => Some(Self::Local),
            _ => None,
        }
    }

    /// The canonical spelling of this cloud provider.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aws => "aws",
            Self::Gcp => "gcp",
            Self::Azure => "azure",
            Self::Encore => "encore",
            Self::Local => "local",
        }
    }
}

impl fmt::Display for CloudProvider {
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
    Cloud(CloudProvider),
    Region(String),
    RegionGlob(String),
}

/// Properties of an environment to test against an [`EnvSet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvInfo<'a> {
    /// The environment's name (e.g. `"production"`, `"staging"`, `"pr-42"`).
    pub name: &'a str,
    /// The environment's type.
    pub env_type: EnvType,
    /// The cloud provider hosting the environment, when known.
    pub cloud: Option<CloudProvider>,
    /// The cloud region hosting the environment, when known.
    pub region: Option<&'a str>,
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

    /// Reports whether an abstract environment of type `env_type` (with no
    /// specific name, cloud, or region) belongs to this set.
    pub fn matches_type(&self, env_type: EnvType) -> bool {
        self.matches(&EnvInfo {
            name: "",
            env_type,
            cloud: None,
            region: None,
        })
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
        Expr::Cloud(provider) => env.cloud == Some(*provider),
        Expr::Region(region) => env.region == Some(region.as_str()),
        Expr::RegionGlob(pattern) => env.region.is_some_and(|r| glob_match(pattern, r)),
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

    fn env<'a>(
        name: &'a str,
        env_type: EnvType,
        cloud: Option<CloudProvider>,
        region: Option<&'a str>,
    ) -> EnvInfo<'a> {
        EnvInfo {
            name,
            env_type,
            cloud,
            region,
        }
    }

    #[test]
    fn parses_bare_env_types_and_presets() {
        let prod = EnvSet::parse("production").unwrap();
        assert_eq!(prod.expr(), &Expr::Type(EnvType::Production));
        assert!(prod.matches(&env("prod", EnvType::Production, None, None)));
        assert!(!prod.matches(&env("production", EnvType::Development, None, None)));

        let deployed = EnvSet::parse("deployed").unwrap();
        assert!(deployed.matches_type(EnvType::Production));
        assert!(deployed.matches_type(EnvType::Development));
        assert!(deployed.matches_type(EnvType::Preview));
        assert!(!deployed.matches_type(EnvType::Local));
        assert!(!deployed.matches_type(EnvType::Test));

        let all = EnvSet::parse("all").unwrap();
        for t in EnvType::ALL {
            assert!(all.matches_type(t));
        }
        assert_eq!(EnvSet::parse("all()").unwrap().expr(), &Expr::All);

        let none = EnvSet::parse("none").unwrap();
        for t in EnvType::ALL {
            assert!(!none.matches_type(t));
        }
        assert_eq!(EnvSet::parse("none()").unwrap().expr(), &Expr::None);
    }

    #[test]
    fn parses_predicates_and_multi_arg_forms() {
        let s = EnvSet::parse("type(production, development)").unwrap();
        assert!(s.matches_type(EnvType::Production));
        assert!(s.matches_type(EnvType::Development));
        assert!(!s.matches_type(EnvType::Preview));

        let named = EnvSet::parse("production | name(staging, eu-prod)").unwrap();
        assert!(named.matches(&env("main", EnvType::Production, None, None)));
        assert!(named.matches(&env("staging", EnvType::Development, None, None)));
        assert!(named.matches(&env("eu-prod", EnvType::Development, None, None)));
        assert!(!named.matches(&env("dev", EnvType::Development, None, None)));

        let cloud = EnvSet::parse("production & cloud(aws, gcp)").unwrap();
        assert!(cloud.matches(&env(
            "prod",
            EnvType::Production,
            Some(CloudProvider::Aws),
            None
        )));
        assert!(cloud.matches(&env(
            "prod",
            EnvType::Production,
            Some(CloudProvider::Gcp),
            None
        )));
        assert!(!cloud.matches(&env(
            "prod",
            EnvType::Production,
            Some(CloudProvider::Azure),
            None
        )));
        assert!(!cloud.matches(&env("prod", EnvType::Production, None, None)));

        let region = EnvSet::parse(r#"production & region(us-east-1, glob:"eu-*")"#).unwrap();
        assert!(region.matches(&env("prod", EnvType::Production, None, Some("us-east-1"))));
        assert!(region.matches(&env("prod", EnvType::Production, None, Some("eu-west-1"))));
        assert!(!region.matches(&env("prod", EnvType::Production, None, Some("ap-south-1"))));
    }

    #[test]
    fn parses_operators_and_precedence() {
        // Difference & complement
        let s = EnvSet::parse("deployed ~ preview").unwrap();
        assert!(s.matches_type(EnvType::Production));
        assert!(s.matches_type(EnvType::Development));
        assert!(!s.matches_type(EnvType::Preview));
        assert!(!s.matches_type(EnvType::Local));

        // Complement
        let s = EnvSet::parse("~local & ~test").unwrap();
        assert!(s.matches_type(EnvType::Production));
        assert!(s.matches_type(EnvType::Development));
        assert!(s.matches_type(EnvType::Preview));
        assert!(!s.matches_type(EnvType::Local));
        assert!(!s.matches_type(EnvType::Test));

        // Precedence: & binds tighter than |, ~ binds tighter than &
        let s = EnvSet::parse("production | development & ~name(sandbox)").unwrap();
        assert!(s.matches(&env("sandbox", EnvType::Production, None, None)));
        assert!(s.matches(&env("staging", EnvType::Development, None, None)));
        assert!(!s.matches(&env("sandbox", EnvType::Development, None, None)));

        // Comma as union at top level
        let s = EnvSet::parse("production, name(staging)").unwrap();
        assert!(s.matches(&env("main", EnvType::Production, None, None)));
        assert!(s.matches(&env("staging", EnvType::Development, None, None)));

        // Glob on env names
        let s = EnvSet::parse(r#"name(glob:"pr-*")"#).unwrap();
        assert!(s.matches(&env("pr-123", EnvType::Preview, None, None)));
        assert!(!s.matches(&env("staging", EnvType::Development, None, None)));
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

        let err = EnvSet::parse("aws").unwrap_err().to_string();
        assert!(err.contains("cloud(aws)"), "{err}");

        assert!(EnvSet::parse("type()").is_err());
        assert!(EnvSet::parse("name()").is_err());
        assert!(EnvSet::parse("cloud(unknown)").is_err());
        assert!(EnvSet::parse("all(production)").is_err());
        assert!(EnvSet::parse("production |").is_err());
        assert!(EnvSet::parse("(production").is_err());
        assert!(EnvSet::parse(r#"name(glob:"")"#).is_err());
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
