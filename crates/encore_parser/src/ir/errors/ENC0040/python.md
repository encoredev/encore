## Python

Config types (and nested types) must be `@dataclass`, `TypedDict`, or `Enum` (with literal member values), composed of `str`, `int`, `float`, `bool`, `Literal[...]`, `Optional[...]`, `list[...]`, `dict[str, ...]`, `typing.Any`, and `datetime.timedelta`. Unions are allowed only for `Literal` values or dataclasses tagged with a distinct `Literal` discriminator field. Tuples, sets, `bytes`, `date`/`datetime`, and Pydantic models are not supported.

Use `Annotated` markers from `encore.config` for validation constraints, and `datetime.timedelta` for durations (written as strings like `"30s"` in config files):

```python
from dataclasses import dataclass
from datetime import timedelta
from typing import Annotated

from encore.config import Config, Max, Min

@dataclass
class Checkout:
    max_items: Annotated[int, Min(1), Max(500)]
    payment_timeout: timedelta = timedelta(seconds=90)

checkout = Config[Checkout]("checkout")
```
