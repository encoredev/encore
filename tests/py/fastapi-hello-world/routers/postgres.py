"""Database and transaction examples."""

from encore import logs, tracing
from fastapi import APIRouter

from dependencies import SqlReader, SqlWriter
from resources import greetings, uploads

router = APIRouter(tags=["users"])


@router.get("/")
async def hello(db: SqlReader) -> dict:
    # Greet the most recently added user, or the world if there are none.
    with tracing.span("load user"):
        row = await db.query("SELECT name FROM users ORDER BY id DESC LIMIT 1").first()
    name = row["name"] if row else "World"
    greetings.with_labels({"known": row is not None}).increment()
    return {"message": f"Hello, {name}!", "bucket": uploads.name}


@router.post("/users/batch", status_code=201)
async def add_users(names: list[str], db: SqlWriter) -> dict:
    """Insert several users atomically — leaving the block commits."""
    async with db.begin() as tx:
        for name in names:
            await tx.exec("INSERT INTO users (name) VALUES ($1)", name)
        total = await tx.query("SELECT count(*) AS n FROM users").one()
    return {"added": names, "total_in_tx": total["n"]}


@router.post("/users/rollback")
async def rollback_demo(name: str, db: SqlWriter) -> dict:
    """Shows rollback and isolation: the row is visible inside the transaction
    and gone once the block unwinds. Returns inside_tx=1, after_rollback=0."""
    try:
        async with db.begin() as tx:
            await tx.exec("INSERT INTO users (name) VALUES ($1)", name)
            inside = await tx.query(
                "SELECT count(*) AS n FROM users WHERE name = $1", name
            ).one()
            raise _Rollback(inside["n"])
    except _Rollback as r:
        inside_n = r.count

    after = await db.query(
        "SELECT count(*) AS n FROM users WHERE name = $1", name
    ).one()
    return {"inside_tx": inside_n, "after_rollback": after["n"]}


class _Rollback(Exception):
    """Unwinds the transaction block so `__aexit__` rolls back, carrying the
    in-transaction count back out."""

    def __init__(self, count: int) -> None:
        self.count = count


@router.post("/users/manual", status_code=201)
async def add_user_manual(name: str, db: SqlWriter) -> dict:
    """The imperative form: `await db.begin()` hands you the transaction and you
    commit it yourself."""
    tx = await db.begin()
    await tx.exec("INSERT INTO users (name) VALUES ($1)", name)
    await tx.commit()

    # The handle is spent; using it again is an error.
    try:
        await tx.exec("INSERT INTO users (name) VALUES ($1)", name)
        reuse_error = None
    except Exception as _e:  # EncoreError, a RuntimeError subclass
        reuse_error = "transaction handle cannot be reused"

    return {"added": name, "reuse_error": reuse_error}


# Declared last: FastAPI matches in order, so this catch-all must not shadow the
# literal /users/... routes above.
@router.post("/users/{name}", status_code=201)
async def add_user(name: str, db: SqlWriter) -> dict:
    logs.info("adding user", user=name)
    await db.exec("INSERT INTO users (name) VALUES ($1)", name)
    return {"added": name}
