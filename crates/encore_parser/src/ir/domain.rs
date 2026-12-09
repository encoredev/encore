//! Domains: the parts of an app its `encore.domain.json` files mark out. The
//! frontend that reads one is [`crate::domain`].

use serde::Serialize;

use super::Tags;

/// A domain: a directory of the app holding an `encore.domain.json`, and
/// everything under it. The services and resources declared under it are in
/// it. Domains nest: one inside another's directory is in it, so a "system"
/// is a domain inside a domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Domain {
    /// Its name, as the file sets it: the service-name rule.
    pub name: String,
    /// The names of the domains it is in, outermost first, and its own,
    /// joined by `/`: `billing/payments`. Unique in the app, as a domain's
    /// name is among the domains beside it. Computed during metadata
    /// assembly, which knows every domain: the name alone until then.
    pub id: String,
    /// The id of the domain it is in, if any. Computed during metadata
    /// assembly, like `id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// What it is for: the file's `description`, when it gives one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// Its `tags`. They are its own: what it is in tags it with nothing.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
    /// The directory of its `encore.domain.json`, which it is.
    pub root_dir: String,
}
