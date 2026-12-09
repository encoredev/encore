## Rust

```rust
use encore::pubsub::Subscription;

// ❌ in a service with "api": false, nothing would consume it
static FULFIL: Subscription<Order> =
    Subscription::new(&ORDERS, "fulfil", |msg| Box::pin(fulfil(msg)));

// ✅ consumed by the service's "fulfillment" Worker
static FULFIL: Subscription<Order> =
    Subscription::new(&ORDERS, "fulfil", |msg| Box::pin(fulfil(msg))).worker("fulfillment");
```
