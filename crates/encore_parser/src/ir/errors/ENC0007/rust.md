## Rust

```rust
use encore::cron::{Job, Schedule};

// ❌ 45m does not evenly divide 24 hours
static BAD: Job = Job::new("sync", "/internal/sync", Schedule::Every("45m"));

// ✅ fixed interval dividing 24 hours evenly
static WELCOME_EMAIL: Job = Job::new("welcome-email", "/internal/welcome-email", Schedule::Every("10m"));

// ✅ or a 5-field cron expression (daily at 04:00 UTC)
static NIGHTLY: Job = Job::new("nightly", "/internal/nightly", Schedule::Cron("0 4 * * *"));
```
