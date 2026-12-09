"""Focused checks for application-loop subscription startup."""

import asyncio
from typing import cast

import pytest

import encore
from encore import pubsub
from encore.internal.lazy import Lazy
from encore.internal.runtime import _native


class Consumer:
    """An available or missing native consumer that runs until the test finishes."""

    def __init__(self, *, available=True):
        self.available = available
        self.starts = 0
        self.finished = asyncio.Event()

    def resolve(self) -> _native.PubSubSubscription:
        if not self.available:
            raise RuntimeError("subscription not found")
        return cast(_native.PubSubSubscription, self)

    async def subscribe(self):
        self.starts += 1
        await self.finished.wait()


async def handle_message(message: pubsub.Message) -> None:
    _ = message.data


def declare(name: str, consumer: Consumer) -> pubsub.Subscription:
    subscription = pubsub.Subscription(
        pubsub.Topic("orders"), name, handler=handle_message
    )
    subscription._handle = Lazy(consumer.resolve)
    return subscription


@pytest.fixture(autouse=True)
def isolated_declarations(monkeypatch):
    monkeypatch.setattr(pubsub, "_subscriptions", [])


@pytest.fixture(autouse=True)
def no_global_tracer_provider(monkeypatch):
    # These start Encore in the test process, whose OpenTelemetry globals
    # other tests read.
    from encore.internal import startup

    monkeypatch.setattr(startup, "_register_tracer_provider", lambda: None)


@pytest.mark.asyncio
async def test_start_launches_all_consumers_once_and_returns():
    first, second = Consumer(), Consumer()
    orders = declare("process", first)
    notifications = declare("notify", second)

    await asyncio.wait_for(asyncio.gather(encore.start(), encore.start()), timeout=1)

    assert (first.starts, second.starts) == (1, 1)
    assert orders._consumer is not None and not orders._consumer.done()
    assert notifications._consumer is not None and not notifications._consumer.done()

    first.finished.set()
    second.finished.set()
    await asyncio.wait_for(
        asyncio.gather(orders._consumer, notifications._consumer), timeout=1
    )


@pytest.mark.asyncio
async def test_start_rejects_missing_subscription_before_starting_consumers():
    available, missing = Consumer(), Consumer(available=False)
    orders = declare("process", available)
    unavailable = declare("missing", missing)

    with pytest.raises(RuntimeError, match="subscription not found"):
        await encore.start()

    assert orders._consumer is None
    assert unavailable._consumer is None


class LoopConsumer(Consumer):
    """A consumer that runs until its loop closes, noting the loops it ran on."""

    def __init__(self):
        super().__init__()
        self.loops: list[asyncio.AbstractEventLoop] = []

    async def subscribe(self):
        self.starts += 1
        self.loops.append(asyncio.get_running_loop())
        await asyncio.get_running_loop().create_future()


def test_a_subscription_moves_to_the_next_loop_once_its_loop_closed():
    consumer = LoopConsumer()
    orders = declare("process", consumer)
    first, second = asyncio.new_event_loop(), asyncio.new_event_loop()
    try:
        first.run_until_complete(encore.start())
        # Another loop while the first is open: it runs there still.
        with pytest.raises(pubsub.SubscriptionLoopError):
            second.run_until_complete(encore.start())
        first.close()
        second.run_until_complete(encore.start())
    finally:
        first.close()
        second.close()

    assert consumer.loops == [first, second]
    assert orders._consumer is not None and orders._consumer.get_loop() is second
