## Python

Call methods directly on the resource binding, or pass a handle (`db.read()`, `db.write()`, `bucket.ref(...)`, `topic.ref(...)`) to helpers:

```python
from encore.storage import objects, postgres

uploads = objects.Bucket("uploads")
db = postgres.Database("orders", migrations="./migrations")

# ❌ aliasing, passing raw resources, or taking a method value without calling it
bad_alias = uploads
query_fn = db.query

# ✅ pass a permissioned reference or read/write handle
async def store(bucket: objects.Uploader, data: bytes) -> None:
    await bucket.upload("report.pdf", data)

async def handle_upload(data: bytes) -> None:
    await store(uploads.ref(objects.Uploader), data)
```
