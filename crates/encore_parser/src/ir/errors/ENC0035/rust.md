## Rust

Accept a handle or permissioned reference in shared library crates, and pass it from the service crate:

```rust
// crates/shared/src/lib.rs — outside any service
use encore::objects::{self, perms};

// ✅ accept a permissioned BucketRef parameter
pub async fn save_report(
    bucket: objects::BucketRef<perms::Uploader>,
    data: Vec<u8>,
) -> Result<(), objects::Error> {
    bucket.upload("report.pdf", data).await?;
    Ok(())
}
```

```rust
// services/billing/src/main.rs — inside the "billing" service
use encore::objects::{Bucket, perms};

static REPORTS: Bucket = Bucket::new("reports");

async fn generate(data: Vec<u8>) -> Result<(), encore::objects::Error> {
    shared::save_report(REPORTS.reference::<perms::Uploader>(), data).await
}
```
