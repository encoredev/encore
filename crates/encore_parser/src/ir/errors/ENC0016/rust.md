## Rust

Match the exact `"name"` declared in the target component's manifest (using hyphens, not underscores):

```rust
use encore::clients::ServiceClient;
use encore::env;

// ❌ "user_billing" does not match a service named "user-billing"
static BAD: ServiceClient = ServiceClient::new("user_billing");

// ✅ exact manifest names
static BILLING: ServiceClient = ServiceClient::new("user-billing");

fn web_url() -> &'static str {
    &env::frontend("web-app").url
}
```
