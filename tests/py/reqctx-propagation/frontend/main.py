"""The frontend: sets Request Context for the calls it makes to orders.

Each endpoint checks what orders saw, and answers 500 when it is not what the
frontend set, or when orders' span is in another trace, so `encore check`
fails on a broken propagation.
"""

from dataclasses import dataclass
from typing import Any, Optional

import encore
from encore import env, reqctx, tracing
from encore.clients import httpx as clients
from fastapi import FastAPI, HTTPException


@dataclass
class User:
    """Who a request is made for."""

    id: str
    admin: bool = False


current_user = reqctx.Field[User]("user")
#: Recorded on the spans of the requests it is set for.
tenant = reqctx.Field[str]("tenant", trace=True)

app = FastAPI()
orders = clients.service_client("orders")
billing = clients.service_client("billing")


async def orders_view() -> dict[str, Any]:
    response = await orders.get("/summary")
    response.raise_for_status()
    return response.json()


def expect(seen: dict[str, Any], **expected: Any) -> None:
    problems = [
        f"{key}: orders saw {seen.get(key)!r}, expected {value!r}"
        for key, value in expected.items()
        if seen.get(key) != value
    ]
    if problems:
        raise HTTPException(500, detail=problems)


@app.get("/checkout/{user_id}")
async def checkout(user_id: str, tenant_id: str = "acme") -> dict[str, Any]:
    """Orders sees the user and tenant set here, in this request's trace."""
    user = User(id=user_id, admin=user_id == "root")
    with (
        current_user.set(user),
        tenant.set(tenant_id),
        tracing.span("checkout") as span,
    ):
        seen = await orders_view()
    trace_id = f"{span.get_span_context().trace_id:032x}"
    expect(
        seen,
        user={"id": user.id, "admin": user.admin},
        tenant=tenant_id,
        trace_id=trace_id,
    )
    return {"trace_id": trace_id, "orders_saw": seen}


@app.get("/billing/{user_id}")
async def billing_view(user_id: str) -> dict[str, Any]:
    """A Flask service sees them too, and passes them on to orders."""
    user = User(id=user_id)
    with (
        current_user.set(user),
        tenant.set("initech"),
        tracing.span("bill user") as span,
    ):
        response = await billing.get("/invoice")
    trace_id = f"{span.get_span_context().trace_id:032x}"
    response.raise_for_status()
    seen = response.json()
    expected = {"user": {"id": user_id, "admin": False}, "tenant": "initech"}
    expect(seen, **expected, trace_id=trace_id)
    expect(seen["orders_saw"], **expected, trace_id=trace_id)
    return {"trace_id": trace_id, "billing_saw": seen}


@app.get("/unset")
async def unset() -> dict[str, Any]:
    """A field cleared for a call is not sent with it."""
    with (
        current_user.set(User(id="u2")),
        tenant.set("acme"),
        tenant.unset(),
        tracing.span("check unset field") as span,
    ):
        seen = await orders_view()
    trace_id = f"{span.get_span_context().trace_id:032x}"
    expect(seen, user={"id": "u2", "admin": False}, tenant=None, trace_id=trace_id)
    return seen


@app.get("/forged")
async def forged() -> dict[str, Optional[str]]:
    """A client's own field headers are stripped where the request enters the app."""
    if current_user.get() is not None or tenant.get() is not None:
        raise HTTPException(500, detail="a client set a Request Context field")
    seen = await orders_view()
    expect(seen, user=None, tenant=None)
    return {"user": None}


@app.get("/plain")
async def plain() -> dict[str, Any]:
    """A client of the app's own sends no Request Context: only Encore's do.

    Encore's propagation check reports the call, as one that dropped its
    request's context.
    """
    import httpx

    with current_user.set(User(id="u3")):
        async with httpx.AsyncClient() as client:
            response = await client.get(f"{env.service('orders').url}/summary")
    seen = response.json()
    expect(seen, user=None, tenant=None)
    return seen


if __name__ == "__main__":
    encore.run(app)
