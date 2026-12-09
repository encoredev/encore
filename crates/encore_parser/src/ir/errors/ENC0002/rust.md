## Rust

Chain literal configuration options directly onto `const` constructors instead of computing values at runtime:

```rust
use encore::objects::{Bucket, LifecycleRule, Retention};

// ❌ values must be literals written directly on the static declaration
static EXPORTS: Bucket = Bucket::new("exports")
    .retention(Retention::days(365))
    .lifecycle(&[LifecycleRule::new().prefix("tmp/").delete_after_days(30)]);
```

Ensure `encore.app.json` also contains valid JSON/HuJSON and no unknown entries in `"features"` (workers and ClickHouse no longer require feature flags).
