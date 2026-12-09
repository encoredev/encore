"""The app's gateway, served with two Middleware.

`Authenticate` takes a bearer token, `alice-token` or `bob-token`, sets the
`user` Request Context field for the requests it lets through, and answers the
others 401. `Billing` logs each request once it is done, with who it was for.
"""

import asyncio
import logging
from dataclasses import dataclass

import encore
from encore import gateway, reqctx
from encore.errs import ErrCode
from encore.logs import StructuredLogHandler

logging.basicConfig(level=logging.INFO, handlers=[StructuredLogHandler()])
log = logging.getLogger("edge")


@dataclass
class User:
    id: str


current_user = reqctx.Field[User]("user")

USERS = {"alice-token": "alice", "bob-token": "bob"}


class Authenticate(gateway.Middleware):
    async def on_request(self, req: gateway.Request) -> None:
        token = (req.header("authorization") or "").removeprefix("Bearer ")
        user = USERS.get(token)
        if user is None:
            raise gateway.reject(ErrCode.UNAUTHENTICATED, "missing or unknown token")
        req.set(current_user, User(id=user))
        req.set_attributes({"user.id": user})


class Billing(gateway.Middleware):
    async def on_complete(self, done: gateway.Completed) -> None:
        user = current_user.get()
        log.info(
            "billed %s for %s %s: %s in %.1fms",
            user.id if user else "no one",
            done.request.method,
            done.request.path,
            done.status,
            done.duration.total_seconds() * 1000,
        )


async def main() -> None:
    await encore.start()
    await gateway.serve(Authenticate(), Billing())


asyncio.run(main())
