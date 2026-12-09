"""The pubsub service: attributes, retries and ordered delivery, behind FastAPI."""

import json

from fastapi import FastAPI
from fastapi.responses import JSONResponse
from pydantic import BaseModel, Field

import encore
from encore import pubsub
from encore.storage import postgres

db = postgres.Database("pubsub", migrations="./migrations")


class Event(BaseModel):
    id: str


class Number(BaseModel):
    n: int


class Order(BaseModel):
    # Sent by its field's name, order_id; orderId, its alias, is what the
    # model is made with, and what validation also takes.
    order_id: str = Field(alias="orderId")


class Note(BaseModel):
    # Its text and tags are what a message's strings may hold beyond plain
    # ASCII: see NOTE_TEXT and NOTE_TAGS.
    id: str
    text: str
    tags: dict[str, str]


# Non-ASCII letters, a character outside the Basic Multilingual Plane, quotes,
# a backslash, a newline, a tab and a line separator (U+2028), each of which
# JSON escapes or a language may.
NOTE_TEXT = "ünïcödé 中文 🎉 \"quoted\" back\\slash\nnew line\ttab\u2028end"

# Keys that are the names of JavaScript's Object.prototype and two of its
# members.
NOTE_TAGS = {"__proto__": "p", "constructor": "c", "toString": "t"}


class HandlerFailed(Exception):
    """A handler's failure, which has the message delivered again."""


events = pubsub.Topic[Event]("events")
flaky = pubsub.Topic[Event]("flaky")
ordered = pubsub.OrderedTopic[Number]("ordered")
chain = pubsub.Topic[Event]("chain")
orders = pubsub.Topic[Order]("orders")
notes = pubsub.Topic[Note]("notes")


# Delivery is at least once: every insert ignores a row that is already there.


async def record_event(message: pubsub.Message[Event]) -> None:
    await db.exec(
        "INSERT INTO events (id, kind) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        message.data.id,
        message.attributes.get("kind"),
    )


async def handle_flaky(message: pubsub.Message[Event]) -> None:
    if message.delivery_attempt < 3:
        raise HandlerFailed(f"failing delivery attempt {message.delivery_attempt}")
    await db.exec(
        "INSERT INTO flaky (id, attempt) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        message.data.id,
        message.delivery_attempt,
    )


async def record_order(message: pubsub.Message[Number]) -> None:
    # The first delivery of 2 fails, holding back the ones after it.
    if message.data.n == 2 and message.delivery_attempt == 1:
        raise HandlerFailed("failing the first delivery of 2")
    await db.exec(
        "INSERT INTO ordered (n) VALUES ($1) ON CONFLICT DO NOTHING", message.data.n
    )


async def forward_event(message: pubsub.Message[Event]) -> None:
    await events.publish(
        Event(id=f"{message.data.id}-forwarded"), attributes={"kind": "forwarded"}
    )


async def record_order_id(message: pubsub.Message[Order]) -> None:
    await db.exec(
        "INSERT INTO orders (id) VALUES ($1) ON CONFLICT DO NOTHING",
        message.data.order_id,
    )


record_events = pubsub.Subscription[Event](
    events, "record-events", handler=record_event
)
flaky_handler = pubsub.Subscription[Event](
    flaky,
    "flaky-handler",
    handler=handle_flaky,
    min_backoff="1s",
    max_backoff="1s",
    max_attempts=5,
)
record_ordered = pubsub.Subscription[Number](
    ordered,
    "record-ordered",
    handler=record_order,
    min_backoff="1s",
    max_backoff="1s",
    max_attempts=5,
)
forward = pubsub.Subscription[Event](chain, "forward", handler=forward_event)
record_orders = pubsub.Subscription[Order](
    orders, "record-orders", handler=record_order_id
)


async def record_note(message: pubsub.Message[Note]) -> None:
    """Records a note as it was delivered."""
    await db.exec(
        "INSERT INTO notes (id, text, tags) VALUES ($1, $2, $3::text::jsonb)"
        " ON CONFLICT DO NOTHING",
        message.data.id,
        message.data.text,
        json.dumps(message.data.tags),
    )


record_notes = pubsub.Subscription[Note](notes, "record-notes", handler=record_note)

app = FastAPI()


def not_received() -> JSONResponse:
    return JSONResponse({"error": "not received"}, status_code=404)


@app.post("/events/{id}")
async def publish_event(id: str, kind: str | None = None) -> dict[str, str | bool]:
    attributes = None if kind is None else {"kind": kind}
    message_id = await events.publish(Event(id=id), attributes=attributes)
    return {"published": id, "has_message_id": bool(message_id)}


@app.get("/events/{id}")
async def get_event(id: str):
    row = await db.query("SELECT id, kind FROM events WHERE id = $1", id).first()
    if row is None:
        return not_received()
    return {"id": row["id"], "kind": row["kind"]}


@app.post("/flaky/{id}")
async def publish_flaky(id: str) -> dict[str, str]:
    await flaky.publish(Event(id=id))
    return {"published": id}


@app.get("/flaky/{id}")
async def get_flaky(id: str):
    row = await db.query("SELECT id, attempt FROM flaky WHERE id = $1", id).first()
    if row is None:
        return not_received()
    return {"id": row["id"], "attempt": row["attempt"]}


@app.post("/ordered")
async def publish_ordered() -> dict[str, int]:
    for n in range(1, 6):
        await ordered.publish(Number(n=n), ordering_key="k")
    return {"published": 5}


@app.get("/ordered")
async def get_ordered():
    rows = await db.query("SELECT n FROM ordered ORDER BY seq").all()
    if len(rows) < 5:
        return not_received()
    return {"order": [row["n"] for row in rows]}


@app.post("/chain/{id}")
async def publish_chain(id: str) -> dict[str, str]:
    await chain.publish(Event(id=id))
    return {"published": id}


@app.post("/orders/{id}")
async def publish_order(id: str) -> dict[str, str]:
    await orders.publish(Order(orderId=id))
    return {"published": id}


@app.get("/orders/{id}")
async def get_order(id: str):
    row = await db.query("SELECT id FROM orders WHERE id = $1", id).first()
    if row is None:
        return not_received()
    return {"order_id": row["id"]}


@app.post("/notes/{id}")
async def publish_note(id: str) -> dict[str, str]:
    await notes.publish(Note(id=id, text=NOTE_TEXT, tags=NOTE_TAGS))
    return {"published": id}


@app.get("/notes/{id}")
async def get_note(id: str):
    row = await db.query(
        "SELECT id, text, tags::text AS tags FROM notes WHERE id = $1", id
    ).first()
    if row is None:
        return not_received()
    return {"id": row["id"], "text": row["text"], "tags": json.loads(row["tags"])}


if __name__ == "__main__":
    encore.run(app)
