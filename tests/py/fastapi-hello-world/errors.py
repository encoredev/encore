"""Map object-storage errors to HTTP responses."""

from encore.storage import objects
from fastapi import FastAPI, Request
from fastapi.responses import JSONResponse


async def object_not_found(
    _request: Request, error: objects.ObjectNotFound
) -> JSONResponse:
    return JSONResponse(status_code=404, content={"detail": str(error)})


async def precondition_failed(
    _request: Request, error: objects.PreconditionFailed
) -> JSONResponse:
    return JSONResponse(status_code=412, content={"detail": str(error)})


async def invalid_argument(
    _request: Request, error: objects.InvalidArgument
) -> JSONResponse:
    return JSONResponse(status_code=400, content={"detail": str(error)})


def register_exception_handlers(app: FastAPI) -> None:
    app.add_exception_handler(objects.ObjectNotFound, object_not_found)
    app.add_exception_handler(objects.PreconditionFailed, precondition_failed)
    app.add_exception_handler(objects.InvalidArgument, invalid_argument)
