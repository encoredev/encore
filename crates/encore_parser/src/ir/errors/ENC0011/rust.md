## Rust

The `.migrations(...)` path is resolved relative to the `.rs` file declaring the database (for `src/main.rs`, `./migrations` resolves to `src/migrations`):

```rust
// orders/src/main.rs
use encore::storage::postgres::Database;

// ❌ climbs out of src/
static BAD: Database = Database::new("orders").migrations("../migrations");

// ✅ subdirectory under src/ (orders/src/migrations/1_init.up.sql)
static DB: Database = Database::new("orders").migrations("./migrations");
```
