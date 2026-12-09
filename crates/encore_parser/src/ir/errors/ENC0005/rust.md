## Rust

### Separate resources: use distinct names

```rust
use encore::pubsub::Topic;

static ORDERS: Topic<OrderEvent> = Topic::new("orders");

// ❌ "orders" is already declared above
static MORE_ORDERS: Topic<OrderEvent> = Topic::new("orders");

// ✅ give the second topic its own name
static SHIPMENTS: Topic<ShipmentEvent> = Topic::new("shipments");
```

### Same resource in another service: bind with `::named`

Use `Database::named`, `Bucket::named`, `Topic::named`, `OrderedTopic::named`, or `Field::named`:

```rust
use encore::reqctx::Field;
use encore::storage::postgres::Database;

// ✅ bind to resources declared by another service (in any language)
static ORDERS_DB: Database = Database::named("orders");
static CURRENT_USER: Field<User> = Field::named("user");
```
