## Rust

Call methods directly on the `static` resource (including Redis command groups like `CACHE.string().get(...)` without storing `CACHE.string()`), or pass a handle (`DB.read()`, `DB.write()`, `UPLOADS.reference::<...>()`):

```rust
use encore::objects::{self, Bucket, perms};

static UPLOADS: Bucket = Bucket::new("uploads");

// ❌ passing or borrowing the static directly into a generic helper hides operations
// ✅ pass a permissioned reference instead
async fn store(bucket: objects::BucketRef<perms::Uploader>, data: Vec<u8>) -> Result<(), objects::Error> {
    bucket.upload("report.pdf", data).await?;
    Ok(())
}

async fn handle_upload(data: Vec<u8>) -> Result<(), objects::Error> {
    store(UPLOADS.reference::<perms::Uploader>(), data).await
}
```
