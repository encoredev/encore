"""Resource management and bounded synchronization for native Postgres tests."""

import asyncio
from contextlib import AsyncExitStack, asynccontextmanager
from uuid import uuid4

from encore import EncoreError
from encore.storage.postgres import Database


@asynccontextmanager
async def database():
    """Provide a fresh schema for one test or generated example."""
    db = Database("postgres-tests")
    schema = "python_" + uuid4().hex
    async with AsyncExitStack() as cleanup:
        await db.exec(f"CREATE SCHEMA {schema}")
        cleanup.push_async_callback(db.exec, f"DROP SCHEMA {schema} CASCADE")
        await db.exec(f"CREATE TABLE {schema}.items (id int PRIMARY KEY, value text)")
        yield db, schema


async def cancel_task(task):
    """Cancel and join a task, including one that has already finished."""
    task.cancel()
    await asyncio.gather(task, return_exceptions=True)


async def rollback_if_open(tx):
    """Release a transaction left open by an interrupted test."""
    if not tx._impl.is_closed():
        await tx.rollback()


async def wait_until(predicate):
    """Wait for an observed condition with a bounded failure time."""

    async def poll():
        while not await predicate():
            await asyncio.sleep(0.005)

    await asyncio.wait_for(poll(), timeout=10)


class LockBarrier:
    """A server-side barrier observed through the connection holding its lock."""

    def __init__(self, blocker, conn, schema, cleanup):
        self.blocker = blocker
        self.conn = conn
        self.schema = schema
        self.cleanup = cleanup
        self.key = int(uuid4().hex[:15], 16)
        self.pid = None
        self.query = f"SELECT pg_advisory_xact_lock({self.key})"

    async def acquire(self):
        self.pid = (await self.conn.query("SELECT pg_backend_pid() AS pid").one())[
            "pid"
        ]
        self.cleanup.push_async_callback(self.wait_until_reusable)
        await self.blocker.exec("SELECT pg_advisory_lock($1)", self.key)
        self.cleanup.push_async_callback(self.release)

    async def release(self):
        await self.blocker.exec("SELECT pg_advisory_unlock($1)", self.key)

    async def wait_until_blocked(self):
        async def blocked():
            row = await self.blocker.query(
                "SELECT wait_event_type FROM pg_stat_activity WHERE pid = $1", self.pid
            ).one()
            return row is not None and row["wait_event_type"] == "Lock"

        await wait_until(blocked)

    async def wait_until_reusable(self):
        async def reusable():
            (result,) = await asyncio.gather(
                self.conn.query("SELECT 1 AS n").one(), return_exceptions=True
            )
            if isinstance(result, EncoreError) and "busy" in str(result):
                return False
            assert result == {"n": 1}, result
            return True

        await wait_until(reusable)

    async def block_commit(self):
        await self.blocker.exec(
            f"CREATE FUNCTION {self.schema}.block_commit() RETURNS trigger LANGUAGE plpgsql AS $$ "
            f"BEGIN PERFORM pg_advisory_xact_lock({self.key}); RETURN NEW; END $$"
        )
        await self.blocker.exec(
            f"CREATE CONSTRAINT TRIGGER block_commit AFTER INSERT ON {self.schema}.items "
            f"DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION {self.schema}.block_commit()"
        )
