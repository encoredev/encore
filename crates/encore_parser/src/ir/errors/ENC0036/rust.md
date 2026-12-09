## Rust

Ensure a primary `::new(...)` declaration exists with the same name, resource kind, and (for `reqctx::Field`) matching JSON shape:

```rust
use encore::storage::postgres::Database;

// ❌ typo: no Postgres database named "user"
static BAD_DB: Database = Database::named("user");

// ✅ matches `Database::new("users")` declared elsewhere in the app
static USERS_DB: Database = Database::named("users");
```
