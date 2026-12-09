## Rust

Bind to existing service resources with `::named(...)` instead of `::new(...)`:

```rust
// systemtests/tests/checkout.rs
use encore::pubsub::Topic;
use encore::storage::postgres::Database;

// ❌ declares new infrastructure inside the system test suite
static BAD_DB: Database = Database::new("billing");

// ✅ binds to resources declared by your app's services
static BILLING_DB: Database = Database::named("billing");
static ORDERS: Topic<OrderEvent> = Topic::named("orders");
```
