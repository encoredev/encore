//! Credential-free tenant identities.
use std::fmt;
use std::sync::Arc;

/// Stable opaque key. The resolver supplies collision-safe identities.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TenantId(Arc<str>);

impl TenantId {
    pub fn new(key: impl Into<Arc<str>>) -> Self {
        Self(key.into())
    }
    pub(crate) fn app_env(&self) -> Option<(&str, &str)> {
        let (app, env) = self.0.split_once(':')?;
        let valid = |id: &str, prefix: &str| {
            id.strip_prefix(prefix).is_some_and(|id| {
                id.len() == 20
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'v').contains(&b))
            })
        };
        (valid(app, "app_") && valid(env, "env_")).then_some((app, env))
    }
    pub fn key(&self) -> &str {
        &self.0
    }
}
impl Default for TenantId {
    fn default() -> Self {
        Self::new("default")
    }
}
impl fmt::Debug for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TenantId").field(&self.0).finish()
    }
}
impl fmt::Display for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
