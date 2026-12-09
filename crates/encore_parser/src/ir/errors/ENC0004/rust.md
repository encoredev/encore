## Rust

Declare every resource as a module-level `static` using its `const` constructor — never in a `let` binding, `LazyLock`, or helper function:

```rust
use encore::metrics::Counter;
use encore::storage::postgres::Database;

// ❌ local variable inside a function
fn bad() {
    let db = Database::new("billing").migrations("./migrations");
}

// ✅ module-level static
static DB: Database = Database::new("billing").migrations("./migrations");

// ✅ metric in a shared crate outside any service: chain .shared() or .global()
pub static REQUESTS: Counter = Counter::new("requests_total").shared();
```
