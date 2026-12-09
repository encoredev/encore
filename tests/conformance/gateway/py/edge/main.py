"""The app's gateway, served with three Middleware.

`Authenticate` takes a bearer token, `alice-token` or `bob-token`, tells the
service who the request is for in `x-user`, and answers the others 401.
`Moved` answers a route that moved with a redirect. `Billing` logs each
request once it is done, with who it was for.
"""

import asyncio
import logging

import encore
from encore import gateway
from encore.errs import ErrCode
from encore.gateway import match
from encore.logs import StructuredLogHandler

logging.basicConfig(level=logging.INFO, handlers=[StructuredLogHandler()])
log = logging.getLogger("edge")

USERS = {"alice-token": "alice", "bob-token": "bob"}


class Authenticate(gateway.Middleware):
    async def on_request(self, req: gateway.Request) -> None:
        token = (req.header("authorization") or "").removeprefix("Bearer ")
        user = USERS.get(token)
        if user is None:
            raise gateway.reject(ErrCode.UNAUTHENTICATED, "missing or unknown token")
        # Replaces whatever the client sent.
        req.set_header("x-user", user)
        req.set_attributes({"user.id": user})


class Moved(gateway.Middleware):
    match = match.path("/users/old")

    async def on_request(self, req: gateway.Request) -> None:
        raise gateway.respond(308, {"location": "/users/me"})


class Billing(gateway.Middleware):
    async def on_complete(self, done: gateway.Completed) -> None:
        log.info(
            "billed %s for %s %s: %s in %.1fms",
            done.request.header("x-user") or "no one",
            done.request.method,
            done.request.path,
            done.status,
            done.duration.total_seconds() * 1000,
        )


async def main() -> None:
    await encore.start()
    await gateway.serve(Authenticate(), Moved(), Billing())


asyncio.run(main())
