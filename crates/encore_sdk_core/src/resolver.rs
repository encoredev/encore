//! The lazy resource-instance resolver seam.
//!
//! In `encore test` test mode the runtime starts with no provisioned
//! infrastructure. When a test first touches a resource (a database, bucket,
//! topic, or cache cluster), the relevant manager consults a [`ResourceResolver`] to provision an
//! isolated *instance* of that logical resource and learn how to reach it (a
//! [`RuntimeConfig`](crate::encore::runtime::v1::RuntimeConfig) "delta" carrying
//! just that one cluster). The core can hold many instances per logical
//! resource, so concurrent tests in one process can each address their own.
//!
//! The trait is intentionally synchronous: the implementation
//! ([`SessionResolver`](crate::test_mode::SessionResolver)) bridges to the async
//! daemon stream internally and blocks the calling thread until the daemon
//! replies. This keeps the seam callable from the (synchronous) manager lookups
//! and the FFI boundary without requiring a Tokio context on the caller.
//!
//! In normal (non-test) operation no resolver is installed and the managers keep
//! their existing behavior (a miss yields a no-op resource).

use crate::encore::runtime::v1 as runtimepb;

/// The kind of infrastructure resource an instance is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    SqlDatabase,
    Bucket,
    PubSubTopic,
    PubSubSubscription,
    CacheCluster,
    ClickHouseDatabase,
}

/// Resolves infrastructure resource instances on demand. See the module docs.
pub trait ResourceResolver: Send + Sync {
    /// Provisions (or returns the existing) instance `instance_id` of the logical
    /// resource `encore_name`, returning a `RuntimeConfig` delta that carries
    /// only that instance's cluster. Blocks until the daemon replies.
    fn create_instance(
        &self,
        kind: ResourceKind,
        encore_name: &str,
        subscription_name: Option<&str>,
        instance_id: &str,
    ) -> anyhow::Result<runtimepb::RuntimeConfig>;

    /// Tears down a previously-created instance. Fire-and-forget; instances not
    /// explicitly released are torn down when the test stream ends.
    fn release_instance(&self, kind: ResourceKind, encore_name: &str, instance_id: &str);

    /// [`Self::create_instance`], for an instance that starts from what the
    /// fixture `fixture` saved for the resource rather than from its initial
    /// state. An empty `fixture` is none. The fixture must be ready: see
    /// [`Self::acquire_fixture`].
    fn create_instance_from(
        &self,
        kind: ResourceKind,
        encore_name: &str,
        subscription_name: Option<&str>,
        instance_id: &str,
        fixture: &str,
    ) -> anyhow::Result<runtimepb::RuntimeConfig> {
        if !fixture.is_empty() {
            anyhow::bail!("this runtime cannot start an instance from a fixture");
        }
        self.create_instance(kind, encore_name, subscription_name, instance_id)
    }

    /// Asks for the fixture `name`: a saved state of the resources a setup
    /// touched, built once per test run. Blocks while another process builds
    /// it. [`FixtureAcquired::Build`] makes the caller the one to build it: by
    /// running the setup against instances created under `instance_id`, then
    /// calling [`Self::save_fixture`] — or [`Self::fail_fixture`].
    fn acquire_fixture(&self, name: &str, instance_id: &str) -> anyhow::Result<FixtureAcquired> {
        let _ = (name, instance_id);
        anyhow::bail!("this runtime has no fixtures")
    }

    /// Saves the instances created under `instance_id` as the fixture `name`.
    /// They are the fixture's from then on: not to be used or released.
    /// `parent` names the fixture those instances started from — empty for
    /// none — which the fixture defers to for what its setup did not touch.
    fn save_fixture(&self, name: &str, instance_id: &str, parent: &str) -> anyhow::Result<()> {
        let _ = (name, instance_id, parent);
        anyhow::bail!("this runtime has no fixtures")
    }

    /// Gives up building the fixture `name`, with the reason to show whoever
    /// is waiting for it. Fire-and-forget.
    fn fail_fixture(&self, name: &str, message: &str) {
        let _ = (name, message);
    }
}

/// The outcome of [`ResourceResolver::acquire_fixture`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixtureAcquired {
    /// The fixture is built: instances can start from it.
    Ready,
    /// The caller is to build it.
    Build,
}

/// How the managers pick the implicit instance id used for name-only resource
/// access when a resolver is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceStrategy {
    /// Each manager mints its own unique instance id (`encore test` test mode:
    /// every process gets isolated, individually torn-down instances).
    UniquePerManager,
    /// All managers share the well-known `"default"` instance (`encore exec`:
    /// the app's primary infrastructure).
    SharedDefault,
}

impl InstanceStrategy {
    /// The implicit instance id a manager should use under this strategy.
    pub(crate) fn implicit_instance(self) -> String {
        match self {
            Self::UniquePerManager => new_instance_id(),
            Self::SharedDefault => "default".to_string(),
        }
    }
}

/// Generates a short, unique instance id (base32 of a random `u64`).
///
/// Used by [`InstanceStrategy::UniquePerManager`]: every resource access gets
/// its own unique instance, so concurrent test processes each provision (and
/// tear down) their own isolated infrastructure. Base32 keeps the id compact so
/// the daemon-side physical names stay well under Postgres's identifier limit.
pub(crate) fn new_instance_id() -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut n: u64 = rand::random();
    if n == 0 {
        return "a".to_string();
    }
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(ALPHABET[(n & 0x1f) as usize]);
        n >>= 5;
    }
    buf.reverse();
    String::from_utf8(buf).expect("base32 alphabet is ascii")
}
