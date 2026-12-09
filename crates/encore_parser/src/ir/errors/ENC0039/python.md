## Python

```python
# shared/flags.py — outside any service directory
from dataclasses import dataclass
from encore.config import Config

@dataclass
class Flags:
    enable_new_checkout: bool

# ❌ service-scoped config outside a service
bad_flags = Config[Flags]("flags")

# ✅ shared config (values live in flags.config.toml beside encore.app.json)
flags = Config[Flags]("flags", scope="shared")
```

Use `scope="global"` instead for a config that every service can read without recording per-service dependencies.
