//! Where the app's declarations are: the positioned counterpart to the
//! span-free [`AppMetadata`](crate::AppMetadata), as [`UsageRecord`]s are to
//! its usage. Recovered from fresh positions, so it changes on every edit that
//! shifts a declaration, while the metadata itself backdates.
//!
//! [`UsageRecord`]: super::UsageRecord

use std::collections::BTreeMap;

use serde::Serialize;

use super::SourceLocation;

/// The source location of every declaration in the app, for the metadata's
/// `defined_at`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Definitions {
    /// Where each resource is declared: its constructor expression.
    /// `resources[i]` is the declaration of `AppMetadata::resources[i]`, so
    /// the two are always built by the same walk.
    pub resources: Vec<SourceLocation>,
    /// Where each service is declared — its `encore.service.json` — by name.
    /// A service-hosted frontend is declared there too.
    pub services: BTreeMap<String, SourceLocation>,
    /// Where each file-declared frontend is declared — its
    /// `encore.frontend.json` — by name.
    pub frontends: BTreeMap<String, SourceLocation>,
    /// Where each gateway is declared — its `encore.gateway.json` — by name.
    pub gateways: BTreeMap<String, SourceLocation>,
    /// Where each domain is declared — its `encore.domain.json` — by id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub domains: BTreeMap<String, SourceLocation>,
    /// Where each endpoint written with Encore's API framework is declared —
    /// its method's name — by service name, then endpoint name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub endpoints: BTreeMap<String, BTreeMap<String, SourceLocation>>,
    /// Where each variable an `.env` file sets is set: the line its value
    /// comes from. `dotenv[i]` is where `AppMetadata::dotenv[i]` is set.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dotenv: Vec<SourceLocation>,
}
