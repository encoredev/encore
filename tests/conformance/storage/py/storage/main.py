"""The storage service: object storage, Postgres and Redis, behind FastAPI."""

from collections.abc import AsyncIterator

import httpx
from fastapi import FastAPI, Request, Response
from fastapi.responses import JSONResponse

import encore
from encore.storage import objects, postgres, redis

files = objects.Bucket("files", versioned=True)
public_files = objects.Bucket("public-files", public=True)
db = postgres.Database("storage", migrations="./migrations")
cache = redis.Database("cache")

app = FastAPI()


def error(message: str, status: int) -> JSONResponse:
    return JSONResponse({"error": message}, status_code=status)


# Object storage. Names hold slashes, so the routes with a suffix come first.


@app.get("/objects")
async def list_objects(prefix: str = "") -> dict[str, list[dict[str, str | int]]]:
    # The listing is in name order.
    entries = files.list(prefix=prefix)
    return {"objects": [{"name": e.name, "size": e.size} async for e in entries]}


@app.get("/objects/{name:path}/exists")
async def object_exists(name: str) -> dict[str, bool]:
    return {"exists": await files.exists(name)}


@app.get("/objects/{name:path}/signed-download")
async def signed_download(name: str) -> dict[str, str]:
    url = await files.signed_download_url(name)
    async with httpx.AsyncClient() as client:
        response = await client.get(url)
    response.raise_for_status()
    return {"content": response.text}


@app.post("/objects/{name:path}/signed-upload")
async def signed_upload(name: str, request: Request) -> dict[str, str]:
    url = await files.signed_upload_url(name)
    async with httpx.AsyncClient() as client:
        response = await client.put(url, content=await request.body())
    response.raise_for_status()
    return {"content": (await (await files.download(name)).read()).decode()}


@app.post("/objects/{name:path}/replace")
async def replace_object(name: str, request: Request) -> dict[str, bool]:
    attrs = await files.attrs(name)
    await files.upload_if_match(name, await request.body(), attrs)
    return {"replaced": True}


@app.post("/objects/{name:path}/replace-stale")
async def replace_stale_object(name: str, request: Request):
    attrs = await files.attrs(name)
    await files.upload(name, b"changed")
    try:
        await files.upload_if_match(name, await request.body(), attrs)
    except objects.PreconditionFailed:
        return error("precondition failed", 412)
    return {"replaced": True}


class Aborted(Exception):
    """Raised by an upload's producer, which aborts the upload."""


@app.post("/objects/{name:path}/aborted-upload")
async def aborted_upload(name: str) -> dict[str, bool]:
    # Yields partial 10 000 times, more than an upload holds before it sends,
    # then raises, which aborts the upload and leaves the object as it was.
    async def produce() -> AsyncIterator[bytes]:
        yield b"partial" * 10_000
        raise Aborted

    try:
        await files.upload_stream(name, produce())
    except Aborted:
        return {"aborted": True}
    raise RuntimeError("the aborted upload succeeded")


@app.post("/objects/{name:path}/every-byte")
async def every_byte(name: str) -> dict[str, int | bool]:
    """Uploads each byte value once, 0 to 255, and reads it back."""
    content = bytes(range(256))
    await files.upload(name, content)
    return await read_back(name, content)


@app.post("/objects/{name:path}/large")
async def large(name: str) -> dict[str, int | bool]:
    """Streams 9 MiB and 17 bytes to the object, 64 KiB at a time.

    That is more than one part of an upload made in parts (8 MiB each, on
    S3). Byte i is i % 251, so that no part repeats another. Then reads it
    back.
    """
    size = 9 * 1024 * 1024 + 17
    content = (bytes(range(251)) * (size // 251 + 1))[:size]

    async def produce() -> AsyncIterator[bytes]:
        for i in range(0, size, 64 * 1024):
            yield content[i : i + 64 * 1024]

    await files.upload_stream(name, produce())
    return await read_back(name, content)


async def read_back(name: str, content: bytes) -> dict[str, int | bool]:
    """Downloads the object; its size and whether it holds ``content``."""
    got = await (await files.download(name)).read()
    return {"size": len(got), "same": got == content}


@app.put("/objects/{name:path}")
async def put_object(name: str, request: Request, if_not_exists: bool = False):
    try:
        await files.upload(
            name,
            await request.body(),
            content_type=request.headers.get("content-type"),
            if_not_exists=if_not_exists,
        )
    except objects.PreconditionFailed:
        return error("precondition failed", 412)
    attrs = await files.attrs(name)
    return {
        "name": attrs.name,
        "size": attrs.size,
        "content_type": attrs.content_type,
        "etag": attrs.etag,
        "version": attrs.version,
    }


@app.get("/objects/{name:path}")
async def get_object(name: str) -> Response:
    try:
        data = await (await files.download(name)).read()
    except objects.ObjectNotFound:
        return error("object not found", 404)
    return Response(data, media_type="application/octet-stream")


@app.delete("/objects/{name:path}")
async def remove_object(name: str) -> dict[str, str]:
    attrs = await files.attrs(name)
    await files.remove_if_match(name, attrs)
    return {"removed": name}


@app.post("/versions/{name:path}")
async def versions(name: str) -> dict[str, str]:
    first = await files.upload(name, b"first")
    await files.upload(name, b"second")
    current = await (await files.download(name)).read()
    kept = await (await files.download(name, version=first.version)).read()
    return {"current": current.decode(), "first": kept.decode()}


@app.post("/public/{name:path}")
async def public_object(name: str, request: Request) -> dict[str, str]:
    await public_files.upload(name, await request.body())
    async with httpx.AsyncClient() as client:
        response = await client.get(public_files.public_url(name))
    response.raise_for_status()
    return {"content": response.text}


# Postgres.


@app.post("/items/{name}")
async def add_item(name: str):
    try:
        await db.exec("INSERT INTO items (name) VALUES ($1)", name)
    except postgres.DatabaseError as e:
        if e.code is postgres.ErrorCode.UNIQUE_VIOLATION:
            return error("already exists", 409)
        raise
    return {"added": name}


@app.get("/items/{name}")
async def get_item(name: str):
    row = await db.query("SELECT name FROM items WHERE name = $1", name).first()
    if row is None:
        return error("item not found", 404)
    return {"name": row["name"]}


@app.post("/items/{name}/commit")
async def commit_items(name: str) -> dict[str, int]:
    async with db.begin() as tx:
        await tx.exec("INSERT INTO items (name) VALUES ($1)", f"{name}-1")
        await tx.exec("INSERT INTO items (name) VALUES ($1)", f"{name}-2")
    return {"committed": 2}


@app.post("/items/{name}/rollback")
async def rollback_item(name: str) -> dict[str, bool]:
    async with db.begin() as tx:
        await tx.exec("INSERT INTO items (name) VALUES ($1)", name)
        await tx.rollback()
    return {"rolled_back": True}


@app.post("/items/{name}/read-only")
async def insert_read_only(name: str) -> dict[str, str]:
    try:
        await db.read().exec("INSERT INTO items (name) VALUES ($1)", name)
    except postgres.DatabaseError as e:
        return {"code": e.code.value}
    return {"code": "none"}


# Redis.


@app.post("/redis/string")
async def redis_string() -> dict[str, str | None]:
    await cache.string.set("s", "hello")
    return {
        "value": await cache.string.get[str]("s"),
        "missing": await cache.string.get[str]("missing-key"),
    }


@app.post("/redis/set-nx")
async def redis_set_nx() -> dict[str, bool]:
    return {
        "first": await cache.string.setnx("nx", "1"),
        "second": await cache.string.setnx("nx", "2"),
    }


@app.post("/redis/ttl")
async def redis_ttl() -> dict[str, bool | int]:
    await cache.string.setex("t", 100, "v")
    await cache.string.set("p", "v")
    expiring = await cache.generic.ttl("t")
    return {
        "expiring": 1 <= expiring <= 100,
        "persistent": await cache.generic.ttl("p"),
        "missing": await cache.generic.ttl("missing-key"),
    }


@app.post("/redis/list")
async def redis_list() -> dict[str, list[str]]:
    await cache.list.lpush("l", "a", "b", "c")
    return {"list": await cache.list.lrange[str]("l", 0, -1)}


@app.post("/redis/hash")
async def redis_hash() -> dict[str, dict[str, str]]:
    await cache.hash.hset("h", ("f1", "v1"), ("f2", "v2"))
    fields = await cache.hash.hgetall[str]("h")
    return {"hash": {field.decode(): value for field, value in fields.items()}}


@app.post("/redis/set")
async def redis_set() -> dict[str, bool | int]:
    await cache.set.sadd("st", "x", "y", "x")
    return {
        "members": await cache.set.scard("st"),
        "has_x": await cache.set.sismember("st", "x"),
        "has_z": await cache.set.sismember("st", "z"),
    }


@app.post("/redis/sorted-set")
async def redis_sorted_set() -> dict[str, list[str] | int | None]:
    await cache.sorted_set.zadd("z", (2, "a"), (1, "b"), (3, "c"))
    score = await cache.sorted_set.zscore("z", "a")
    return {
        "ranked": await cache.sorted_set.zrange[str]("z", 0, -1),
        "score_of_a": None if score is None else int(score),
    }


@app.post("/redis/transaction")
async def redis_transaction() -> dict[str, list[int]]:
    tx = cache.transaction()
    tx.string.incr("tx")
    tx.string.incrby("tx", 2)
    return {"results": await tx.execute()}


if __name__ == "__main__":
    encore.run(app)
