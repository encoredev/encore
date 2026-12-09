//! Settings for the local Redis server `encore run` hosts for an app's Redis
//! databases.
//!
//! ```toml
//! [redis]
//! max-memory = "1GiB"   # or an integer; 0 for no limit
//! ```
//!
//! Like the Postgres settings, this module only reads and validates them;
//! the server and its default live in the daemon.

use super::byte_size::ByteSize;
use super::{ResolvedSettings, SettingsGetError, SettingsResultExt};

/// An error reading the Redis settings.
#[derive(Debug, thiserror::Error)]
pub enum RedisSettingsError {
    #[error(transparent)]
    Settings(#[from] SettingsGetError),
    #[error("redis.max-memory: invalid size {value:?}; expected bytes or a KiB, MiB, GiB suffix")]
    BadMaxMemory { value: String },
}

/// How much the local Redis server's data may take up before it evicts keys
/// (`redis.max-memory`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedisMaxMemory {
    /// Not set: the daemon's default.
    Default,
    /// No limit: `0`, as in Redis's own `maxmemory`.
    Unlimited,
    /// This many bytes.
    Bytes(u64),
}

impl ResolvedSettings {
    /// `redis.max-memory`: what the local Redis server's data may take up, by
    /// its estimate, before it evicts the keys written least recently.
    pub fn redis_max_memory(&self) -> Result<RedisMaxMemory, RedisSettingsError> {
        let Some(size) = self
            .stack()
            .get::<ByteSize>("redis.max-memory")
            .optional()?
        else {
            return Ok(RedisMaxMemory::Default);
        };
        match size.bytes() {
            Ok(0) => Ok(RedisMaxMemory::Unlimited),
            Ok(bytes) => Ok(RedisMaxMemory::Bytes(bytes)),
            Err(invalid) => Err(RedisSettingsError::BadMaxMemory {
                value: invalid.value,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SettingsLayer, SettingsSource, StackedSettings};

    fn max_memory(toml: &str) -> Result<RedisMaxMemory, RedisSettingsError> {
        let mut stack = StackedSettings::with_defaults();
        stack.add_layer(SettingsLayer::parse(SettingsSource::User, toml).unwrap());
        ResolvedSettings::from_stack(stack).redis_max_memory()
    }

    #[test]
    fn unset_is_the_default() {
        assert_eq!(max_memory("").unwrap(), RedisMaxMemory::Default);
    }

    #[test]
    fn a_size_is_bytes_and_zero_is_no_limit() {
        let set = |value: &str| max_memory(&format!("[redis]\nmax-memory = {value}")).unwrap();
        assert_eq!(set("\"2GiB\""), RedisMaxMemory::Bytes(2 << 30));
        assert_eq!(set("1048576"), RedisMaxMemory::Bytes(1 << 20));
        assert_eq!(set("0"), RedisMaxMemory::Unlimited);
        assert_eq!(set("\"0MiB\""), RedisMaxMemory::Unlimited);
    }

    #[test]
    fn a_bad_size_says_which_setting() {
        let err = max_memory("[redis]\nmax-memory = \"1GB\"").unwrap_err();
        assert!(err.to_string().starts_with("redis.max-memory:"), "{err}");
    }
}
