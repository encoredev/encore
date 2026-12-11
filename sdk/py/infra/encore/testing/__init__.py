"""Isolated test infrastructure for Encore apps.

Under ``encore test``, or ``pytest`` directly, every test gets its own isolated
instances of the app's databases, buckets, and Redis databases with no manual
setup, released automatically when the test ends::

    async def test_creates_a_user():
        await create_user("ada")  # uses the module-level db, isolated to this test
        row = await db.query("SELECT count(*) AS n FROM users").one()
        assert row["n"] == 1

Encore's pytest plugin (loaded automatically wherever the SDK is installed)
starts and ends each test scope. When running ``pytest`` without
``encore test``, it locates the Encore app containing the tests and starts the
daemon using ``encore`` on ``PATH`` if it is not already running. Set
``ENCORE_TEST=0`` to disable this behavior, or ``ENCORE_TEST=1`` to enable it
for a test runner other than pytest.

Resource calls belong to the active test—including its fixtures, tasks, and
threads. Using a resource outside a test (at import time or in a session- or
module-scoped fixture) raises an error because no test would see the result.
To share initial state across tests, use ``testing.Fixture``.

Publishing
    Messages published during a test are recorded rather than delivered. Read
    them back with ``published()`` and invoke a subscription handler with
    ``deliver()``. Subscriptions do not run automatically in service tests.

Secrets and configs
    Tests read values from ``secrets.test.toml`` and each config's ``test``
    overlay. Use ``set_secret()`` and ``set_config()`` to override values for
    the current test only.

Fixtures
    A ``testing.Fixture`` snapshots initial resource state built once per run
    by your setup function and copied for each test that loads it::

        async def seed() -> None:
            await db.exec("INSERT INTO users (name) VALUES ('ada'), ('grace')")

        SEEDED = testing.Fixture("users.seeded", setup=seed)

        @pytest.mark.encore(fixture=SEEDED)
        async def test_lists_users():
            assert len(await list_users()) == 2

    Apply the ``encore`` marker to a test, class, or module
    (``pytestmark = pytest.mark.encore(fixture=SEEDED)``); the closest marker
    wins, and ``fixture=None`` disables inheritance. A test can also call
    ``await SEEDED.load()`` directly before its first resource access.

Threads
    Code running on any thread while a test is active belongs to that test
    (pytest runs tests in a process one at a time). Use ``with scope:`` with
    the scope returned by ``testing.current()`` to associate work running on
    another thread with that test.

System tests
    Tests in a system test suite (a directory with an ``encore.systest.json``)
    run against the entire app rather than a single service: services start on
    demand and handle published messages automatically. See ``testing.system``.
"""

from __future__ import annotations

import asyncio
import dataclasses
import enum
import inspect
import json
import threading
from datetime import timedelta
from typing import (
    TYPE_CHECKING,
    Any,
    Awaitable,
    Callable,
    Optional,
    TypeVar,
    Union,
    overload,
)

from ..internal import testscope
from ..internal.testscope import NOT_TESTING, Scope

if TYPE_CHECKING:
    from ..config import Config
    from ..pubsub import (
        Message,
        OrderedPublisher,
        OrderedTopic,
        Payload,
        Publisher,
        Subscription,
        Topic,
    )
    from ..secrets import OptionalSecret, Secret

__all__ = [
    "Fixture",
    "Scope",
    "current",
    "deliver",
    "published",
    "set_config",
    "set_secret",
    "system",
]

_T = TypeVar("_T")
_P = TypeVar("_P", bound="Payload")


def _test() -> Scope:
    """Return the active test scope.

    Raises:
        RuntimeError: If tests are not running or no test is currently active.
    """
    if not testscope.testing():
        raise RuntimeError(NOT_TESTING)
    scope = testscope.current()
    if scope is None:
        raise RuntimeError(
            "no active test: this code is running outside a test (such as at "
            "import time or in a session- or module-scoped pytest fixture)"
        )
    return scope


def current() -> Scope:
    """Return the active test scope.

    Use the returned scope as a context manager (``with scope:``) on a thread
    not started by the test to associate that thread's work with the test.

    Raises:
        RuntimeError: If tests are not running or no test is currently active.
    """
    return _test()


def published(
    topic: Union[Topic[_P], OrderedTopic[_P], Publisher[_P], OrderedPublisher[_P]],
) -> list[Message[_P]]:
    """Return messages published to ``topic`` during the current test, in order.

    Includes messages published directly by the test and by code it called.
    Each message is decoded using the topic's payload type, matching how a
    subscription decodes it.

    Args:
        topic: The topic or publisher handle.

    Raises:
        RuntimeError: If tests are not running, no test is active, or the
            current test is a system test (where messages are delivered to
            services rather than recorded on the test).
    """
    from ..pubsub import JSON, Message, _decode_message_data, _TopicRef

    test = _test()
    if testscope.system():
        raise RuntimeError(
            "what a system test published is sent to services rather than "
            "recorded on the test: await system.settled() and inspect the "
            "app's state instead"
        )
    declared: Any = topic._topic if isinstance(topic, _TopicRef) else topic
    args = getattr(getattr(declared, "__orig_class__", None), "__args__", ())
    tp = args[0] if args else JSON
    return [
        Message._from_native(message, _decode_message_data(tp, message.data))
        for message in test._core().published(declared.name)
    ]


async def deliver(subscription: Subscription[Any]) -> int:
    """Run ``subscription``'s handler on messages published to its topic in this test.

    Delivers each unhandled message one at a time in publication order within
    the current test. As in production, messages are filtered by the
    subscription's filter, retain the Request Context fields they were
    published with, and start with ``delivery_attempt`` set to 1. Messages the
    handler publishes back to the same topic are delivered in the same call.

    Delivery stops at the first unhandled exception and re-raises it. The
    failed message remains unhandled, so a subsequent ``deliver()`` call
    redelivers it with an incremented ``delivery_attempt``. Retry policies,
    ack deadlines, and dead-letter queues do not apply.

    Returns:
        The number of messages handled successfully.

    Raises:
        RuntimeError: If tests are not running, no test is active, the current
            test is a system test (where subscriptions run automatically), or
            the handler exceeded ``MAX_DELIVERIES`` messages in a single call
            (for example, by republishing to its own topic on every message).
    """
    from ..internal.runtime import EncoreError, _native

    test = _test()
    if testscope.system():
        raise RuntimeError(
            "subscriptions run on their own in a system test inside the "
            "services that declare them: wait for them to finish with "
            "system.settled()"
        )
    core = test._core()
    topic, name = subscription._topic.name, subscription.name
    tp = subscription._payload_type()
    handled = 0
    while (message := core.next_delivery(topic, name)) is not None:
        if handled == _native.MAX_DELIVERIES:
            raise EncoreError(
                f"subscription {name!r} handled {handled} messages in one delivery "
                f"and was still handed more: does its handler publish to its own "
                f"topic {topic!r} every time?"
            )
        try:
            await subscription._dispatch(tp, message)
        except BaseException:
            core.settle_delivery(topic, name, False)
            raise
        core.settle_delivery(topic, name, True)
        handled += 1
    return handled


def set_secret(
    secret: Union[Secret[Any], OptionalSecret[Any]], value: Union[str, bytes]
) -> None:
    """Override ``secret`` for the current test only.

    Other tests do not see this override, and it is discarded when the test
    ends. Not supported in system tests, where services read their own secret
    values; configure test values in ``secrets.test.toml`` instead.

    Raises:
        RuntimeError: If tests are not running, no test is active, or the
            current test is a system test.
    """
    test = _test()
    if testscope.system():
        raise RuntimeError(
            "cannot override a secret per test in a system test because "
            "services read their own values: configure test values in "
            "secrets.test.toml instead"
        )
    if isinstance(value, str):
        value = value.encode("utf-8")
    test._core().set_secret(secret.name, value)


@overload
def set_config(config: Config[_T], value: _T) -> None: ...


@overload
def set_config(config: Config[Any], value: dict[str, Any]) -> None: ...


def set_config(config: Config[Any], value: Any) -> None:
    """Override ``config`` for the current test only.

    Other tests do not see this override, and it is discarded when the test
    ends. Not supported in system tests, where services read their own config
    values; configure test values in the config's ``test`` overlay file instead.

    Args:
        config: The config to override.
        value: An instance of the config's type, or its JSON dict
            representation. Validated against the config's schema.

    Raises:
        ValueError: If ``value`` does not match the config's schema or contains
            a ``NaN`` or infinite float.
        RuntimeError: If tests are not running, no test is active, or the
            current test is a system test.
    """
    from ..config._build import build

    test = _test()
    if testscope.system():
        raise RuntimeError(
            "cannot override a config per test in a system test because "
            "services read their own values: configure test values in its "
            "`test` config file (<name>.test.config.toml) instead"
        )
    name = config.name
    text = test._core().set_config(name, json.dumps(_json_form(value), allow_nan=False))
    test._configs[name] = (build(config._type(), json.loads(text), name),)


def _json_form(value: Any) -> Any:
    """Convert ``value`` into the JSON representation used by config files.

    Secret fields are omitted so the runtime populates them from the referenced
    secrets. Dataclass fields equal to their default are also omitted.
    """
    from ..secrets import OptionalSecret, Secret

    if isinstance(value, (Secret, OptionalSecret)):
        return None
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return {
            field.name: _json_form(item)
            for field in dataclasses.fields(value)
            if not isinstance(
                item := getattr(value, field.name), (Secret, OptionalSecret)
            )
            and not (field.default is not dataclasses.MISSING and item == field.default)
        }
    if isinstance(value, enum.Enum):
        return _json_form(value.value)
    if isinstance(value, timedelta):
        return f"{value // timedelta(microseconds=1)}us"
    if isinstance(value, dict):
        return {
            str(k): _json_form(v)
            for k, v in value.items()
            if not isinstance(v, (Secret, OptionalSecret))
        }
    if isinstance(value, (list, tuple)):
        return [_json_form(v) for v in value]
    return value


class Fixture:
    """A saved snapshot of resource state for tests to start from.

    The setup function runs once per test run the first time any test loads the
    fixture, even across multiple tests and worker processes. State written to
    any database, bucket, or Redis database is saved, and each test loading the
    fixture gets an isolated copy. Resources untouched by setup start in their
    default state (or the parent fixture's state, if ``parent`` is set).

    Fixtures are cached across test runs while the app's source is unchanged,
    except fixtures that touch a Redis database, which live for the current
    test run only.

    Load a fixture with ``@pytest.mark.encore(fixture=SEEDED)`` or by calling
    ``await SEEDED.load()`` in a test before its first resource access.
    """

    def __init__(
        self,
        name: str,
        setup: Callable[[], Union[Awaitable[None], None]],
        *,
        parent: Optional[Fixture] = None,
    ) -> None:
        """Declare a fixture at module scope.

        Args:
            name: Unique fixture name within the app. Two fixtures with the
                same name refer to the same snapshot, built by whichever loads
                first.
            setup: Sync or async callable that populates the app's resources
                for the snapshot. Runs on its own event loop.
            parent: Optional parent fixture to start from before running
                ``setup``.
        """
        self._name = name
        self._setup = setup
        self._parent = parent
        self._lock = threading.Lock()
        # Whether this process has seen it built: True, or why it was not.
        self._built: Union[bool, BaseException] = False

    @property
    def name(self) -> str:
        """The fixture's name."""
        return self._name

    @property
    def parent(self) -> Optional[Fixture]:
        """The parent fixture this fixture builds on, if any."""
        return self._parent

    async def load(self) -> None:
        """Load this fixture as the starting state for the current test.

        Builds the fixture first if no test in this run has built it yet. Must
        be called before the test accesses any resource.

        Raises:
            RuntimeError: If tests are not running, no test is active, the
                fixture's setup failed, or the test has already used a
                resource.
        """
        test = _test()
        await asyncio.to_thread(self._ensure_built)
        test._core().use_fixture(self._name)

    def _load(self, test: Scope) -> None:
        """Load the fixture for ``test`` from a thread without an event loop."""
        self._ensure_built()
        test._core().use_fixture(self._name)

    def _ensure_built(self) -> None:
        """Ensure the fixture has been built by this process or another.

        Blocks on a thread without an event loop so ``setup`` can run on its
        own event loop.
        """
        with self._lock:
            if self._built is False:
                try:
                    self._build()
                    self._built = True
                except BaseException as err:
                    self._built = err
            if isinstance(self._built, BaseException):
                raise self._failed(f"{self._built}") from self._built

    def _build(self) -> None:
        from ..internal.runtime import runtime

        if self._parent is not None:
            self._parent._ensure_built()
        rt = runtime()
        parent = self._parent.name if self._parent is not None else None
        native = rt.acquire_fixture(self._name, parent)
        if native is None:
            return
        built = Scope(f"fixture {self._name!r}", native=native)
        try:
            with built:
                asyncio.run(self._run_setup())
        except BaseException as err:
            rt.fail_fixture(self._name, f"its setup failed: {err}")
            built._end()
            raise RuntimeError(f"its setup failed: {err}") from err
        rt.save_fixture(self._name, native)
        built._end()

    async def _run_setup(self) -> None:
        result = self._setup()
        if inspect.isawaitable(result):
            await result

    def _failed(self, reason: str) -> RuntimeError:
        return RuntimeError(f"cannot load the fixture {self._name!r}: {reason}")

    def __repr__(self) -> str:
        """Return a string representation of the fixture."""
        return f"Fixture({self._name!r})"


# Last: it uses what this module defines.
from . import system  # noqa: E402
