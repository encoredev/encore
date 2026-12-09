## Rust

Pass a string literal to `new(...)` and chain each option at most once:

```rust
use encore::objects::Bucket;

const NAME: &str = "profiles";

// ❌ constant identifier instead of a string literal
static BAD1: Bucket = Bucket::new(NAME);

// ❌ option chained twice
static BAD2: Bucket = Bucket::new("profiles").public().public();

// ✅ string literal with each option chained once
static PROFILES: Bucket = Bucket::new("profiles").public();
```
