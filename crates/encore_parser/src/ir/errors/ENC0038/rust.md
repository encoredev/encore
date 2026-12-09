## Rust

Call `encore::clients::ServiceClient::new`, `encore::env::service`, `encore::env::frontend`, or `encore::env::gateway` directly with a string literal. What they return can be stored and passed around freely:

```rust
use encore::clients::ServiceClient;
use encore::env;

const TARGET: &str = "orders";

// ❌ constant identifier or passing lookup as a function value
static BAD: ServiceClient = ServiceClient::new(TARGET);

// ✅ string literal passed directly
static ORDERS: ServiceClient = ServiceClient::new("orders");

fn urls() -> (&'static str, &'static str) {
    (&env::service("users").url, &env::frontend("web").url)
}
```

### Workaround: dynamic dispatch across known services

```rust
fn known_service(name: &str) -> Option<&'static env::ServiceMeta> {
    match name {
        "orders" => Some(env::service("orders")),
        "billing" => Some(env::service("billing")),
        _ => None,
    }
}
```
