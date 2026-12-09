"""A FastAPI app served by ``encore.run``, for test_run.

``SERVER_SPANS=0`` leaves the request's span to FastAPI;
``SERVER_SPANS=middleware`` uses Encore's public ASGI middleware.
"""

from __future__ import annotations

import logging
import os
import sys

from fastapi import FastAPI

import encore
from encore.server import asgi
from encore.tracing import tracer_provider

logging.basicConfig(level=logging.INFO, stream=sys.stdout, format="%(message)s")

middleware = os.environ.get("SERVER_SPANS") == "middleware"
app = FastAPI(telemetry=None if middleware else {"tracer_provider": tracer_provider()})


@app.get("/items/{item_id}")
async def item(item_id: int) -> dict:
    return {"id": item_id}


@app.get("/orders/{id}")
async def order(id: str) -> dict:
    return {"id": id}


if __name__ == "__main__":
    encore.run(
        asgi.Middleware(app) if middleware else app,
        host="127.0.0.1",
        port=0,
        server_spans=os.environ.get("SERVER_SPANS") not in ("0", "middleware"),
    )
