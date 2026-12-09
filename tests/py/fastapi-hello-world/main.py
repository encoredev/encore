"""FastAPI application assembly and the entry point used by Encore."""

import encore
from fastapi import FastAPI

from errors import register_exception_handlers
from routers.objects import router as objects_router
from routers.postgres import router as postgres_router
from routers.redis import router as redis_router

app = FastAPI()
register_exception_handlers(app)
app.include_router(postgres_router)
app.include_router(objects_router)
app.include_router(redis_router)


if __name__ == "__main__":
    encore.run(app)
