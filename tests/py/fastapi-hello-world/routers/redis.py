"""Redis string storage with expiration and injected read/write handles."""

from dependencies import RedisReader, RedisWriter
from fastapi import APIRouter, HTTPException, Query
from pydantic import BaseModel

router = APIRouter(prefix="/redis/values", tags=["redis"])


class StoredValue(BaseModel):
    """A text value stored in Redis.

    Attributes:
        value: The text to encode as UTF-8 when storing it.
    """

    value: str

    def encode(self) -> bytes:
        return self.value.encode("utf-8")

    @classmethod
    def decode(cls, data: bytes):
        return cls(value=data.decode("utf-8"))


@router.put("/{key}")
async def store_value(
    key: str,
    body: StoredValue,
    db: RedisWriter,
    ttl_seconds: int = Query(default=60, ge=1),
) -> StoredValue:
    """Store a text value with an expiration.

    Args:
        key: The name of the value within this example's key namespace.
        body: The text value to store.
        db: The injected read-write Redis handle.
        ttl_seconds: The positive lifetime in seconds; defaults to 60.

    Returns:
        The stored text value.
    """
    await db.string.set(f"example:{key}", body, ex=ttl_seconds)
    return body


@router.get("/{key}")
async def read_value(key: str, db: RedisReader) -> StoredValue:
    """Read a previously stored text value.

    Args:
        key: The name of the value within this example's key namespace.
        db: The injected read-only Redis handle.

    Returns:
        The stored value decoded from UTF-8.

    Raises:
        HTTPException: The value is missing or expired (HTTP 404).
    """
    value = await db.string.get[StoredValue](f"example:{key}")
    if value is None:
        raise HTTPException(status_code=404, detail="Value not found or expired")
    return value
