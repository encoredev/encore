"""Every resource declaration takes ``tags``, which only Encore's parser reads."""

from dataclasses import dataclass

from encore import cron, metrics, pubsub, reqctx, secrets
from encore.config import Config
from encore.storage import objects, postgres, redis

TAGS = {"data": "pci", "tier": "core"}


@dataclass
class Checkout:
    currency: str


async def _handle(message: pubsub.Message[dict]) -> None:
    pass


def test_every_declaration_takes_tags() -> None:
    topic = pubsub.Topic[dict]("tags-orders", tags=TAGS)
    pubsub.OrderedTopic[dict]("tags-ordered", tags=TAGS)
    pubsub.Subscription(topic, "tags-sub", handler=_handle, tags=TAGS)
    postgres.Database("tags_db", tags=TAGS)
    objects.Bucket("tags-bucket", tags=TAGS)
    cron.Job("tags-job", path="/tags", every="1h", tags=TAGS)
    secrets.Secret[str]("TagsKey", tags=TAGS)
    redis.Database("tags-cache", tags=TAGS)
    Config[Checkout]("tags_config", tags=TAGS)
    reqctx.Field[str]("tags-field", tags=TAGS)
    metrics.Counter("tags_total", tags=TAGS)
    metrics.Histogram("tags_seconds", buckets=[1.0], tags=TAGS)
    metrics.CounterGroup[dict]("tags_group_total", tags=TAGS)
    metrics.HistogramGroup[dict]("tags_group_seconds", tags=TAGS)
