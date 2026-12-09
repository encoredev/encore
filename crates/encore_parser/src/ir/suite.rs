//! System test suites: the directories of an app its `encore.systest.json`
//! files mark out. The frontend that reads one is [`crate::suite`].

use serde::Serialize;

use super::{ServiceLang, TestConfig};

/// A system test suite: a directory holding an `encore.systest.json`, and the
/// tests under it. Its tests run as no service, against the whole app: they
/// may use any resource and name any service, and what they use grants
/// nothing. A suite is never built for release and never deployed.
///
/// Span-free, like [`Service`](super::Service): its identity is its `name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Suite {
    /// Its name: the file's `name`, or its directory's, respelled as a name
    /// is. Unique among the app's suites, and no service's: `encore test`
    /// selects both by name.
    pub name: String,
    /// The language its tests are written in: the file's `lang`, or the one
    /// the nearest project file says (`package.json`, `go.mod`,
    /// `pyproject.toml`, `Cargo.toml`): the one in its directory, or in the
    /// closest directory above it that has one.
    pub lang: ServiceLang,
    /// How its tests are run by `encore test`: a service's strategies, with
    /// its language's default. CLI/daemon-only.
    pub test: TestConfig,
    /// The directory of its `encore.systest.json`. Its test command runs
    /// there.
    pub root_dir: String,
    /// The services it gets a generated client for, sorted: the file's
    /// `clients`. `None`, the default, is every service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clients: Option<Vec<String>>,
    /// The gateways it gets a Gateway Client for, sorted: the file's
    /// `gateways`. `None`, the default, is every gateway.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateways: Option<Vec<String>>,
    /// Per-client GraphQL query file patterns declared in `clients` entries,
    /// keyed by target service name.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub client_graphql: std::collections::BTreeMap<String, super::ClientGraphQl>,
    /// Per-gateway GraphQL query file patterns declared in `gateways` entries,
    /// keyed by gateway name.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub gateway_graphql: std::collections::BTreeMap<String, super::GatewayGraphQl>,
    /// The services started before its tests run, sorted: the file's
    /// `start`. Every other service starts when a test first reaches it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub start: Vec<String>,
    /// Whose data its tests run on: the file's `data`.
    #[serde(skip_serializing_if = "SuiteData::is_per_test")]
    pub data: SuiteData,
    /// Whether it is in an overlay ([`crate::queries::Workspace::overlays`]):
    /// a suite the daemon put there for a run of its own, outside the app's
    /// files. Only that run sees it: `encore test` runs it only when it is
    /// named, its problems are not the app's, and a service whose directory
    /// holds the overlay does not hold the suite.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

/// Whose data a suite's tests run on, in the app's test session.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize, salsa::Update,
)]
#[serde(rename_all = "kebab-case")]
pub enum SuiteData {
    /// Each test's own: instances of the app's databases, Redis databases
    /// and buckets that only what is done for the test reads and writes, in
    /// the test's process and in every service. The default.
    #[default]
    PerTest,
    /// The session's: every test of the suite, and what the app does for no
    /// test, reads and writes the same data. For tests of what the app does
    /// outside any request, as a Worker's loop or a job that finds its work
    /// in a table, which is done on the session's data.
    Shared,
}

impl SuiteData {
    fn is_per_test(&self) -> bool {
        *self == SuiteData::PerTest
    }
}

/// What a suite uses of the app: the resources its code performs operations
/// on, and the services it names or has a client for. It grants nothing, so
/// it is kept apart from the services' [`ServiceUsage`](super::ServiceUsage)
/// and stays out of the proto; it says what a suite's tests can reach, for
/// building that ahead of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct SuiteUsage {
    /// The suite's name.
    pub suite: String,
    /// The resources its code uses, sorted.
    pub resources: Vec<super::ResourceUse>,
    /// The services it names, in code or as `clients`, sorted.
    pub services: Vec<String>,
}
