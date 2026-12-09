## Rust

```rust
use encore::reqctx::Field;
use encore::secrets::Secret;
use encore::storage::postgres::Database;

// ❌ uppercase in DB name; underscore in Request Context field; hyphen in secret
static BAD_DB: Database = Database::new("Orders");
static BAD_FIELD: Field<String> = Field::new("tenant_id");
static BAD_SECRET: Secret = Secret::new("stripe-key");

// ✅ valid names for each resource kind
static ORDERS_DB: Database = Database::new("orders");
static TENANT_ID: Field<String> = Field::new("tenant-id");
static STRIPE_KEY: Secret = Secret::new("StripeKey");
```
