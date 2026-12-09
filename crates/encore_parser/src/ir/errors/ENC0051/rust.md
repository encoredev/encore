## Rust

```rust
use encore::pubsub::Subscription;

// ❌ Amazon SNS does not allow testing the same attribute twice in an `&&` clause
static EU_FULFILMENT: Subscription<Order> =
    Subscription::new(&ORDERS, "eu-fulfilment", |msg| Box::pin(fulfil(msg)))
        .filter(r#"attrs.region.startsWith("eu-") && attrs.region != "eu-central-1""#);

// ✅
static EU_FULFILMENT: Subscription<Order> =
    Subscription::new(&ORDERS, "eu-fulfilment", |msg| Box::pin(fulfil(msg)))
        .filter(r#"attrs.region in ["eu-west-1", "eu-north-1"]"#);
```
