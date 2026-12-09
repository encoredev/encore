"""The configs service: its own config, layered by environment, and a shared one."""

from dataclasses import dataclass
from datetime import timedelta
from typing import Annotated

from fastapi import FastAPI

import encore
from encore.config import Config, Max, Min
from encore.secrets import Secret

api_key = Secret[str](
    "ApiKey", description="The API key settings' api_key field reads."
)


@dataclass
class Feature:
    enabled: bool
    level: int


@dataclass
class Settings:
    greeting: str
    max_items: Annotated[int, Min(1), Max(500)]
    tags: list[str]
    timeout: timedelta
    feature: Feature
    # No file sets it: it is None.
    motto: str | None = None
    api_key: Secret[str] = Secret[str]("ApiKey")


@dataclass
class Flags:
    new_checkout: bool


settings = Config[Settings]("settings")
flags = Config[Flags]("flags", scope="shared")

# The greeting of the last value the change listener was called with. The
# listener runs on a thread of its own; a plain assignment is atomic.
changed_greeting: str | None = None


def record_change(value: Settings) -> None:
    global changed_greeting
    changed_greeting = value.greeting


settings.on_change(record_change)

app = FastAPI()


@app.get("/settings")
async def get_settings() -> dict[str, object]:
    value = settings.value
    return {
        "greeting": value.greeting,
        "max_items": value.max_items,
        "tags": value.tags,
        "timeout_seconds": int(value.timeout.total_seconds()),
        "feature": {"enabled": value.feature.enabled, "level": value.feature.level},
        "motto": value.motto,
        "api_key": value.api_key.value,
    }


@app.get("/settings/changed")
async def get_changed() -> dict[str, str | None]:
    return {"greeting": changed_greeting}


@app.get("/flags")
async def get_flags() -> dict[str, bool]:
    return {"new_checkout": flags.value.new_checkout}


if __name__ == "__main__":
    encore.run(app)
