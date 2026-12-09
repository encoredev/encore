## Python

Accept a permissioned reference (`Uploader`, `Downloader`, `db.write()`, etc.) in shared library modules, and create it inside the calling service:

```python
# shared/storage.py — outside any service
from encore.storage import objects

# ✅ take a permissioned reference rather than calling a bucket binding directly
async def save_report(bucket: objects.Uploader, data: bytes) -> None:
    await bucket.upload("report.pdf", data)
```

```python
# billing/reports.py — inside the "billing" service
from encore.storage import objects
from shared.storage import save_report

reports = objects.Bucket("reports")

async def generate(data: bytes) -> None:
    await save_report(reports.ref(objects.Uploader), data)
```
