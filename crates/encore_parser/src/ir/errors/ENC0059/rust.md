## Rust

Chain `.tag("key", "value")` calls with lowercase string-literal keys and values:

```rust
use encore::storage::postgres::Database;

// ❌ uppercase letters and reserved prefix
static BAD_DB: Database = Database::new("payments")
    .migrations("./migrations")
    .tag("Data", "PCI")
    .tag("encore_tier", "core");

// ✅ lowercase literal keys and values
static DB: Database = Database::new("payments")
    .migrations("./migrations")
    .tag("data", "pci")
    .tag("tier", "core");
```
