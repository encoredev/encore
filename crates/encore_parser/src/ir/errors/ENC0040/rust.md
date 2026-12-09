## Rust

Config types (and nested types) must derive `serde::Deserialize` and `encore::config::ConfigType`, using only the serde attributes Encore understands: `rename`, `rename_all`, `default`, `skip`, `flatten` (for structs), `transparent`, `tag`, and `content`. Custom deserializers (`with`, `deserialize_with`, `from`, `try_from`, manual `impl Deserialize`) and `untagged` enums are not supported, and the root type cannot be `Option<T>` or a bare `Secret`.

Use `encore::config::Duration` (written as `"30s"` in TOML/JSON) instead of `std::time::Duration`:

```rust
use encore::config::{Config, ConfigType, Duration};
use serde::Deserialize;

#[derive(Deserialize, ConfigType)]
struct Checkout {
    #[config(min = 1, max = 500)]
    max_items: u32,
    payment_timeout: Duration,
}

static CHECKOUT: Config<Checkout> = Config::new("checkout");
```
