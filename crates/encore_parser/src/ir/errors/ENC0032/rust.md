## Rust

Pass a reference to a declared `static` `Topic` or `Topic::named`:

```rust
use encore::pubsub::{Message, Subscription, Topic};

// ✅ bind to a topic declared by another service
static ORDERS: Topic<OrderEvent> = Topic::named("orders");

#[encore::pubsub::register]
static PROCESS_ORDERS: Subscription<OrderEvent> =
    Subscription::new(&ORDERS, "process-orders", handle_order);

async fn handle_order(msg: Message<OrderEvent>) -> Result<(), encore::Error> {
    Ok(())
}
```
