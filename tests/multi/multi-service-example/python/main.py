"""The Python member of the multi-language multi-service example.

One of four services (Go, Python, Rust, TypeScript) that form a single Encore
app. The local run orchestrator discovers the services from their
encore.service.json files and runs each in its own process, side by side. This
service serves FastAPI with Encore, reads greetings from its own provisioned SQL
database, and records them in service and shared counters.
"""

from __future__ import annotations

import os
from typing import TypedDict

import encore
from encore import logs, tracing
from encore.metrics import CounterGroup
from encore.storage import postgres
from fastapi import FastAPI

# `db` is this service's database. Encore discovers the declaration, provisions
# it, and applies the migrations in ./migrations before the service starts. Each
# service in this app owns a distinctly-named database so the four run side by
# side without colliding.
db = postgres.Database("python_db", migrations="./migrations")


class Greeting(TypedDict):
    seeded: bool
    """Whether it was read from the database, rather than the default."""


# Greetings served, by whether they were seeded.
greetings = CounterGroup[Greeting](
    "greetings", unit="{greeting}", description="Greetings served."
)


class Served(TypedDict):
    source: str
    """"database" or "default"."""


# The shared metric the TypeScript service declares, bound by name: its unit
# and description are the declaration's.
served = CounterGroup[Served].named("greetings.served")

app = FastAPI()


@app.get("/")
async def greeting() -> dict:
    # Return the greeting seeded into this service's database.
    with tracing.span("load greeting"):
        row = await db.query(
            "SELECT message FROM greetings ORDER BY id DESC LIMIT 1"
        ).first()
    message = row["message"] if row else "Hello from the Python service!"
    greetings.with_labels({"seeded": row is not None}).increment()
    served.with_labels({"source": "database" if row else "default"}).increment()
    logs.info("loaded greeting", greeting=message)
    return {"message": message}


@app.get("/whoami")
async def whoami() -> dict:
    # Liveness probe: reports which service answered, no infrastructure needed.
    return {"service": os.environ.get("ENCORE_SERVICE", "python"), "lang": "python"}


if __name__ == "__main__":
    encore.run(app)
