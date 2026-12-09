## Python

Pass literal arguments directly, include required type subscripts (`Secret[str]`, `Config[T]`), and avoid `*args` / `**kwargs`:

```python
from encore.config import Config
from encore.secrets import Secret
from encore.storage import objects

name = "profiles"

# ❌ variable name instead of a string literal
bad_bucket = objects.Bucket(name)

# ❌ missing required type parameter on Secret / Config
bad_secret = Secret("ApiKey")
bad_config = Config("settings")

# ✅ string literal and explicit type parameter
profiles = objects.Bucket("profiles")
api_key = Secret[str]("ApiKey")
settings = Config[Settings]("settings")
```
