## Rust

```rust
use encore::pubsub::Subscription;

// ❌ the orders service declares no Worker named "fulfilment"
static FULFIL: Subscription<Order> =
    Subscription::new(&ORDERS, "fulfil", |msg| Box::pin(fulfil(msg))).worker("fulfilment");

// ✅
static FULFIL: Subscription<Order> =
    Subscription::new(&ORDERS, "fulfil", |msg| Box::pin(fulfil(msg))).worker("fulfillment");
```
