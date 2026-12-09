## Rust

```rust
// crates/shared/src/lib.rs — outside any service directory
use encore::config::{Config, ConfigType};
use serde::Deserialize;

#[derive(Deserialize, ConfigType)]
pub struct Flags {
    pub enable_new_checkout: bool,
}

// ❌ service-scoped config outside a service
static BAD_FLAGS: Config<Flags> = Config::new("flags");

// ✅ shared config (values live in flags.config.toml beside encore.app.json)
pub static FLAGS: Config<Flags> = Config::new("flags").shared();
```

Use `.global()` instead for a config that every service can read without recording per-service dependencies.
