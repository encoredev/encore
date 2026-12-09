"""FastAPI dependencies for selecting configured storage resources."""

from typing import Annotated, Literal

from encore.storage import objects
from encore.storage import postgres
from encore.storage.redis import DatabaseRef, ReadOnlyDatabaseRef
from fastapi import Depends

from resources import db, public_uploads, redis_db, uploads, versioned_uploads

BucketName = Literal["uploads", "public-uploads", "versioned-uploads"]

# References to the buckets declared in resources.py, with every permission
# the object endpoints use.
BUCKETS: dict[BucketName, objects.ReadWriter] = {
    "uploads": uploads.ref(objects.ReadWriter),
    "public-uploads": public_uploads.ref(objects.ReadWriter),
    "versioned-uploads": versioned_uploads.ref(objects.ReadWriter),
}


def object_bucket(bucket: BucketName = "uploads") -> objects.ReadWriter:
    return BUCKETS[bucket]


StorageBucket = Annotated[objects.ReadWriter, Depends(object_bucket)]


async def sql_write() -> postgres.DatabaseRef:
    """Return a read-write handle to the example's Postgres database."""
    return db.write()


async def sql_read() -> postgres.DatabaseRef:
    """Return a reader handle to the example's Postgres database."""
    return db.read()


SqlWriter = Annotated[postgres.DatabaseRef, Depends(sql_write)]
SqlReader = Annotated[postgres.DatabaseRef, Depends(sql_read)]


async def redis_write() -> DatabaseRef:
    """Return a read-write handle to the example's Redis database."""
    return redis_db.write()


async def redis_read() -> ReadOnlyDatabaseRef:
    """Return a read-only handle to the example's Redis database."""
    return redis_db.read()


RedisWriter = Annotated[DatabaseRef, Depends(redis_write)]
RedisReader = Annotated[ReadOnlyDatabaseRef, Depends(redis_read)]
