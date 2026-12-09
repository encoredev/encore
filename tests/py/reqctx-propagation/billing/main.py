"""Billing, a Flask app: Request Context and traces reach WSGI code too.

`encore.run` serves it through a2wsgi's WSGI-to-ASGI adapter, which runs the
app on a thread pool in the request's context: Flask code reads the request's
fields and span, and the calls it makes with Encore's `requests` client carry
them on.
"""

import dataclasses
from dataclasses import dataclass
from typing import Any

import encore
from a2wsgi import WSGIMiddleware
from encore import reqctx, tracing
from encore.clients import requests as clients
from flask import Flask


@dataclass
class Payer:
    """The user, as billing sees them: the frontend's `User`, by its JSON."""

    id: str
    admin: bool = False


user = reqctx.Field[Payer].named("user")
tenant = reqctx.Field[str].named("tenant")

app = Flask(__name__)
orders = clients.service_client("orders")


@app.get("/invoice")
def invoice() -> dict[str, Any]:
    payer = user.get()
    with tracing.span("load invoice") as span:
        context = span.get_span_context()
        response = orders.get("/summary")
        response.raise_for_status()
    return {
        "user": dataclasses.asdict(payer) if payer else None,
        "tenant": tenant.get(),
        "trace_id": f"{context.trace_id:032x}",
        "span_id": f"{context.span_id:016x}",
        "orders_saw": response.json(),
    }


if __name__ == "__main__":
    encore.run(WSGIMiddleware(app))
