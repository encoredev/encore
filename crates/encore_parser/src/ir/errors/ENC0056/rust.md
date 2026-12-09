## Rust

```rust
use encore::objects::{Bucket, LifecycleRule};

// ❌ infrequent < 30 days and deletion earlier than cold transition
static BAD_LOGS: Bucket = Bucket::new("logs").lifecycle(&[
    LifecycleRule::new()
        .move_to_infrequent_after_days(7)
        .move_to_cold_after_days(90)
        .delete_after_days(60),
]);

// ✅ valid transition spacing and deletion order
static LOGS: Bucket = Bucket::new("logs").lifecycle(&[
    LifecycleRule::new()
        .move_to_infrequent_after_days(30)
        .move_to_cold_after_days(90)
        .delete_after_days(365),
]);
```
