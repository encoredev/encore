"""Serves `/users/*`, answering with the path it was sent and the user the
gateway's `Authenticate` Middleware said the request is for, in `x-user`.
"""

import json
from typing import Any

import encore


async def app(scope: dict[str, Any], receive: Any, send: Any) -> None:
    if scope["type"] != "http":
        raise RuntimeError(f"users serves HTTP, not {scope['type']}")
    user = next(
        (value.decode() for name, value in scope["headers"] if name == b"x-user"),
        None,
    )
    body = json.dumps({"path": scope["path"], "user": user}).encode()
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
