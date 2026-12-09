"""Encore resource declarations discovered and provisioned for this service."""

from typing import TypedDict

from encore import metrics, pubsub
from encore.storage import objects
from encore.storage import postgres
from encore.storage import redis
from pydantic import BaseModel

# `db` is the hello-world database. Encore discovers this declaration, provisions
# it, and applies the migrations in ./migrations before the service starts.
db = postgres.Database("helloworld", migrations="./migrations")

redis_db = redis.Database("rds")

# Declaring a bucket at module scope registers the resource: Encore's parser
# discovers it and the local daemon provisions it (via the GCS emulator) and
# wires its endpoint into the service's runtime config.
uploads = objects.Bucket("uploads", versioned=False, public=False)
public_uploads = objects.Bucket("public-uploads", public=True)
versioned_uploads = objects.Bucket("versioned-uploads", versioned=True)


class Order(BaseModel):
    order_id: int
    amount: int


orders = pubsub.Topic("orders")


async def process_order(message: pubsub.Message) -> None:
    print("Fulfilling order", message.data.order_id)


order_processor = pubsub.Subscription[Order](
    orders,
    "process-orders",
    handler=process_order,
    min_backoff="1s",
    max_backoff="1s",
    max_attempts=4,
)


class Greeting(TypedDict):
    known: bool
    """Whether a user was greeted, rather than the world."""


# Greetings by whether the user was known, recorded in this service only.
greetings = metrics.CounterGroup[Greeting](
    "greetings", unit="{greeting}", description="Greetings sent."
)
