## Rust

```rust
// crates/shared/src/lib.rs — outside any service directory
use encore::secrets::Secret;

// ❌ service-scoped secret cannot be declared outside a service
pub static STRIPE_KEY: Secret = Secret::new("StripeKey");

// ✅ declare as a shared secret if multiple services share one value
pub static STRIPE_KEY: Secret = Secret::new("StripeKey").shared();
```

Use `.global()` if every service in the app should receive the secret.
