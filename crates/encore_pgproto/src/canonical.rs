//! Query canonicalization.
//!
//! Canonicalization rewrites inline literal constants to placeholders, e.g.
//! `select * from t where x = 1 and s = 'a'` becomes
//! `select * from t where x = $1 and s = $2` — the same normalization
//! PostgreSQL's `pg_stat_statements` uses for query fingerprinting.
//!
//! When the `canonicalize` feature is disabled this returns `None`, so the raw
//! protocol parser can be used without the (C-backed) `pg_query` dependency.

/// Canonicalize a SQL statement, returning `None` if it cannot be parsed (or if
/// the `canonicalize` feature is disabled).
#[cfg(feature = "canonicalize")]
pub fn canonicalize(sql: &str) -> Option<String> {
    pg_query::normalize(sql).ok()
}

/// Canonicalize a SQL statement, returning `None` if it cannot be parsed (or if
/// the `canonicalize` feature is disabled).
#[cfg(not(feature = "canonicalize"))]
pub fn canonicalize(_sql: &str) -> Option<String> {
    None
}
