"""Serves `/users/*`, answering with the user the request's context names.

The gateway's `Authenticate` Middleware sets the `user` field; this reads it
by name, with the type of its value.
"""

import json
from dataclasses import dataclass
from typing import Any

import encore
from encore import reqctx


@dataclass
class User:
    id: str


current_user = reqctx.Field[User].named("user")


async def app(scope: dict[str, Any], receive: Any, send: Any) -> None:
    if scope["type"] != "http":
        raise RuntimeError(f"users serves HTTP, not {scope['type']}")
    user = current_user.get()
    body = json.dumps(
        {"path": scope["path"], "user": user.id if user else None}
    ).encode()
    await send(
        {
            "type": "http.response.start",
            "status": 200,
            "headers": [(b"content-type", b"application/json")],
        }
    )
    await send({"type": "http.response.body", "body": body})


if __name__ == "__main__":
    encore.run(app)
