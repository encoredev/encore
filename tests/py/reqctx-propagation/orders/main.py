"""Orders: reports the Request Context and trace of the calls it receives."""

import dataclasses
from dataclasses import dataclass
from typing import Any

import encore
from encore import reqctx, tracing
from fastapi import FastAPI


@dataclass
class Customer:
    """The user, as orders sees them: the frontend's `User`, by its JSON."""

    id: str
    admin: bool = False


user = reqctx.Field[Customer].named("user")
tenant = reqctx.Field[str].named("tenant")

app = FastAPI()


@app.get("/summary")
async def summary() -> dict[str, Any]:
    with tracing.span("read summary") as span:
        customer = user.get()
        context = span.get_span_context()
        return {
            "user": dataclasses.asdict(customer) if customer else None,
            "tenant": tenant.get(),
            "trace_id": f"{context.trace_id:032x}",
            "span_id": f"{context.span_id:016x}",
        }


if __name__ == "__main__":
    encore.run(app)
