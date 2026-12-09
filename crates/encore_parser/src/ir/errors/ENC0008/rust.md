## Rust

```rust
use encore::metrics::Histogram;

// ❌ histogram buckets must be strictly increasing and finite
static BAD: Histogram = Histogram::new("latency_seconds").buckets(&[1.0, 0.5]);

// ✅ strictly increasing bucket boundaries
static LATENCY: Histogram =
    Histogram::new("latency_seconds").buckets(&[0.05, 0.1, 0.5, 1.0, 5.0]);
```
