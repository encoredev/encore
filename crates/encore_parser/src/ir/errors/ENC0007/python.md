## Python

```python
from encore import cron

# ❌ 90s is not a whole-minute interval; 45m does not divide 24h evenly
bad = cron.Job("sync", path="/internal/sync", every="45m")

# ✅ fixed interval dividing 24 hours evenly
welcome_email = cron.Job("welcome-email", path="/internal/welcome-email", every="10m")

# ✅ or a 5-field cron expression (daily at 04:00 UTC)
nightly = cron.Job("nightly", path="/internal/nightly", schedule="0 4 * * *")
```
