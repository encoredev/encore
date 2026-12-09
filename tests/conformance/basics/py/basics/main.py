"""The basics service: a database, a bucket, a topic and a cache, behind FastAPI.

It greets through greeter, an internal service, with a service-to-service call.
"""

import asyncio

from fastapi import FastAPI, Request, Response
from fastapi.responses import JSONResponse
from pydantic import BaseModel

import encore
from encore import pubsub, shutdown
from encore.clients import httpx as clients
from encore.storage import objects, postgres, redis

db = postgres.Database("basics", migrations="./migrations")
files = objects.Bucket("files")
cache = redis.Database("cache")


class Event(BaseModel):
    id: str


events = pubsub.Topic[Event]("events")


async def record_event(message: pubsub.Message[Event]) -> None:
    # Delivery is at least once: a redelivered event is recorded once.
    await db.exec(
        "INSERT INTO events (id) VALUES ($1) ON CONFLICT DO NOTHING", message.data.id
    )


record_events = pubsub.Subscription[Event](events, "record-events", handler=record_event)

greeter = clients.service_client("greeter")

app = FastAPI()


@app.post("/users/{name}")
async def add_user(name: str) -> dict[str, str]:
    await db.exec("INSERT INTO users (name) VALUES ($1)", name)
    return {"added": name}


@app.get("/users/{name}")
async def get_user(name: str):
    row = await db.query("SELECT name FROM users WHERE name = $1", name).first()
    if row is None:
        return JSONResponse({"error": "user not found"}, status_code=404)
    return {"name": row["name"]}


@app.put("/files/{name}")
async def put_file(name: str, request: Request) -> dict[str, str | int]:
    data = await request.body()
    await files.upload(name, data)
    return {"name": name, "size": len(data)}


@app.get("/files/{name}")
async def get_file(name: str) -> Response:
    data = await (await files.download(name)).read()
    return Response(data, media_type="application/octet-stream")


@app.post("/events/{id}")
async def publish_event(id: str) -> dict[str, str]:
    await events.publish(Event(id=id))
    return {"published": id}


@app.get("/events/{id}")
async def get_event(id: str):
    row = await db.query("SELECT id FROM events WHERE id = $1", id).first()
    if row is None:
        return JSONResponse({"error": "event not received"}, status_code=404)
    return {"received": row["id"]}


@app.post("/counter")
async def increment_counter() -> dict[str, int]:
    return {"count": await cache.string.incr("counter")}


@app.get("/greetings/{name}")
async def greet(name: str) -> Response:
    response = await greeter.get(f"/greet/{name}")
    return Response(
        response.content,
        status_code=response.status_code,
        media_type=response.headers.get("content-type"),
    )


@app.post("/slow/{id}")
async def slow(id: str) -> dict[str, str | bool]:
    """Holds its request until the service is asked to stop.

    Records in the cache that it began, then answers once the shutdown has
    begun, or after ten minutes, saying which.
    """
    await cache.string.set(f"slow:{id}", "started")
    loop = asyncio.get_running_loop()
    deadline = loop.time() + 10 * 60
    while shutdown.phase() is shutdown.ShutdownPhase.NOT_STARTED:
        if loop.time() > deadline:
            return {"slow": id, "stopping": False}
        await asyncio.sleep(0.05)
    return {"slow": id, "stopping": True}


@app.get("/slow/{id}")
async def slow_started(id: str):
    """Says whether /slow began the request."""
    if await cache.string.get[str](f"slow:{id}") is None:
        return JSONResponse({"error": "not started"}, status_code=404)
    return {"started": True}


if __name__ == "__main__":
    encore.run(app)
