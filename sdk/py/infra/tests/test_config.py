"""Configs build their declared type from the runtime's value, and hear of new ones."""

from __future__ import annotations

import json
import os
import re
import threading
import time
from dataclasses import dataclass, field
from datetime import timedelta
from enum import Enum, IntEnum
from types import SimpleNamespace
from typing import (
    Annotated,
    Any,
    Dict,
    Generic,
    List,
    Literal,
    Optional,
    TypeVar,
    Union,
)

import pytest
from typing_extensions import NotRequired, TypedDict

from encore import config
from encore.config import Config, ConfigMismatchError, Min
from encore.config._build import build, parse_duration
from encore import secrets
from encore.secrets import Secret

# The pattern the schema of a duration has, as Encore renders it.
DURATION_PATTERN = r"^([0-9]+(\.[0-9]+)?(ns|us|µs|ms|s|m|h))+$"


class Color(str, Enum):
    RED = "red"
    BLUE = "blue"


class Level(IntEnum):
    LOW = 1
    HIGH = 2


@dataclass
class Promo:
    code: str
    discount: int = 10


@dataclass
class Checkout:
    max_items: Annotated[int, Min(1)]
    ratio: float
    color: Color
    level: Level
    mode: Literal["fast", "safe"]
    promo: Optional[Promo]
    note: Optional[str] = None
    currencies: List[str] = field(default_factory=list)
    limits: Dict[str, int] = field(default_factory=dict)
    extra: Any = None
    timeout: timedelta = timedelta(seconds=30)


class Limits(TypedDict):
    daily: int
    weekly: NotRequired[int]
    region: Optional[str]


T = TypeVar("T")


@dataclass
class Page(Generic[T]):
    items: List[T]


@dataclass
class Node:
    name: str
    children: List["Node"] = field(default_factory=list)


@dataclass
class Card:
    kind: Literal["card"]
    last4: str


@dataclass
class Invoice:
    kind: Literal["invoice"]
    days: int = 30


@dataclass
class Payments:
    method: Union[Card, Invoice]
    api_key: Secret[str] = Secret[str]("StripeKey")
    webhook: Secret[str] = Secret[str]("Webhook")


def test_dataclasses_build_with_their_defaults():
    got = build(
        Checkout,
        {
            "max_items": 5,
            "ratio": 1,
            "color": "blue",
            "level": 2,
            "mode": "safe",
            "promo": {"code": "FALL"},
            "currencies": ["USD", "EUR"],
            "limits": {"a": 1},
            "timeout": "1m30s",
        },
        "checkout",
    )
    assert got == Checkout(
        max_items=5,
        ratio=1.0,
        color=Color.BLUE,
        level=Level.HIGH,
        mode="safe",
        promo=Promo(code="FALL", discount=10),
        currencies=["USD", "EUR"],
        limits={"a": 1},
        timeout=timedelta(seconds=90),
    )
    assert isinstance(got.ratio, float)
    # An Optional field left out is None, though it has no default.
    assert (
        build(
            Checkout,
            {"max_items": 1, "ratio": 0.5, "color": "red", "level": 1, "mode": "fast"},
            "checkout",
        ).promo
        is None
    )


def test_typed_dicts_generics_and_recursion():
    assert build(Limits, {"daily": 3}, "limits") == {"daily": 3, "region": None}
    assert build(Limits, {"daily": 3, "weekly": 9, "region": "eu"}, "limits") == {
        "daily": 3,
        "weekly": 9,
        "region": "eu",
    }
    assert build(Page[int], {"items": [1, 2]}, "page") == Page(items=[1, 2])
    tree = build(Node, {"name": "a", "children": [{"name": "b"}]}, "tree")
    assert tree == Node("a", [Node("b")])


def test_cached_fields_do_not_share_type_arguments_or_default_values():
    assert build(Page[int], {"items": [1]}, "page") == Page(items=[1])
    assert build(Page[str], {"items": ["a"]}, "page") == Page(items=["a"])
    with pytest.raises(ConfigMismatchError, match="is not a string"):
        build(Page[str], {"items": [1]}, "page")

    first = build(Node, {"name": "root"}, "tree")
    first.children.append(Node("child"))
    assert build(Node, {"name": "root"}, "tree").children == []


class CardMethod(TypedDict):
    kind: Literal["card"]
    last4: str


class InvoiceMethod(TypedDict):
    kind: Literal["invoice"]
    days: NotRequired[int]


def test_a_tag_picks_the_typeddict_of_a_union():
    method = Union[CardMethod, InvoiceMethod]
    card = {"kind": "card", "last4": "4242"}
    assert build(method, card, "method") == card
    assert build(method, {"kind": "invoice"}, "method") == {"kind": "invoice"}
    with pytest.raises(ConfigMismatchError):
        build(method, {"kind": "cash"}, "method")


def test_a_tag_picks_the_dataclass_of_a_union():
    placeholder = {"$encore_secret": "StripeKey"}
    webhook = {"$encore_secret": "Webhook"}
    got = build(
        Payments,
        {
            "method": {"kind": "invoice"},
            "api_key": placeholder,
            "webhook": webhook,
        },
        "payments",
    )
    assert got.method == Invoice(kind="invoice", days=30)
    assert isinstance(got.api_key, Secret)
    assert got.api_key.name == "StripeKey"
    assert isinstance(got.webhook, Secret)
    assert got.webhook.name == "Webhook"


def test_a_secret_field_reads_the_secret_its_placeholder_names(monkeypatch):
    read = []

    class FakeSecret:
        def __init__(self, value):
            self.value = value

        def get_bytes(self):
            return self.value

    runtime = SimpleNamespace(
        secret=lambda key: read.append(key) or FakeSecret(key.encode()),
    )
    monkeypatch.setattr(secrets, "runtime", lambda: runtime)

    got = build(
        Payments,
        {
            "method": {"kind": "card", "last4": "4242"},
            "api_key": {"$encore_secret": "StripeKey"},
            "webhook": {"$encore_secret": "Webhook"},
        },
        "payments",
    )

    # A secret name has one scope, so the secret is read by name.
    assert got.api_key.value == "StripeKey"
    assert got.webhook.value == "Webhook"
    assert read == ["StripeKey", "Webhook"]


def test_a_secret_field_needs_the_runtimes_placeholder():
    with pytest.raises(ConfigMismatchError) as err:
        build(
            Payments,
            {"method": {"kind": "card", "last4": "4242"}, "api_key": "sk_live_123"},
            "payments",
        )
    # Never the value: it may be a pasted secret.
    assert "sk_live_123" not in str(err.value)
    with pytest.raises(ConfigMismatchError):
        build(
            Payments,
            {
                "method": {"kind": "card", "last4": "4242"},
                "api_key": {"$encore_secret": {"name": "StripeKey"}},
            },
            "payments",
        )


def test_a_value_the_type_does_not_fit_is_an_encore_bug():
    with pytest.raises(ConfigMismatchError) as err:
        build(Promo, {"discount": 3}, "promo")
    assert "code is missing" in str(err.value)
    assert "bug in Encore" in str(err.value)
    with pytest.raises(ConfigMismatchError):
        build(Promo, {"code": "a", "other": 1}, "promo")
    with pytest.raises(ConfigMismatchError):
        build(Promo, {"code": 3}, "promo")


@pytest.mark.parametrize(
    "text,expected",
    [
        ("30s", timedelta(seconds=30)),
        ("1h30m", timedelta(hours=1, minutes=30)),
        ("250ms", timedelta(milliseconds=250)),
        ("1.5s", timedelta(seconds=1.5)),
        ("1.1s", timedelta(seconds=1, milliseconds=100)),
        ("2us", timedelta(microseconds=2)),
        ("3µs", timedelta(microseconds=3)),
        ("1500ns", timedelta(microseconds=1)),
        ("0s", timedelta(0)),
        ("1h1m1s1ms", timedelta(hours=1, minutes=1, seconds=1, milliseconds=1)),
        ("", None),
        ("30", None),
        ("-1s", None),
        ("1d", None),
        ("s", None),
        (".5s", None),
        ("1.s", None),
        ("1 s", None),
        ("1S", None),
    ],
)
def test_durations_read_as_the_schema_admits_them(text, expected):
    # The schema's pattern and the SDK agree on what a duration is.
    assert (re.match(DURATION_PATTERN, text) is not None) == (expected is not None)
    assert parse_duration(text) == expected


class FakeConfig:
    """A native config handle whose value the test sets."""

    def __init__(self, value):
        self.revision = 0
        self.text = json.dumps(value)
        self.changed = threading.Condition()
        self.current_calls = 0

    def current(self):
        self.current_calls += 1
        return self.revision, self.text

    def set(self, value):
        with self.changed:
            self.revision += 1
            self.text = json.dumps(value)
            self.changed.notify_all()

    def wait(self, after, timeout):
        with self.changed:
            self.changed.wait_for(lambda: self.revision > after, timeout)
            return (self.revision, self.text) if self.revision > after else None


@pytest.fixture
def fake(monkeypatch):
    handles = {}
    runtime = SimpleNamespace(config=lambda name: handles.get(name))
    monkeypatch.setattr(config, "runtime", lambda: runtime)
    return handles


def test_a_snapshot_is_built_once_per_revision(fake):
    handle = fake["promo"] = FakeConfig({"code": "A"})
    promo = Config[Promo]("promo")
    first = promo.value
    assert first == Promo("A")
    assert promo.value is first
    handle.set({"code": "B"})
    assert promo.value == Promo("B")
    assert promo.value is not first


def test_a_config_is_read_by_name_whatever_its_scope(fake):
    # A config name has one scope across the app, so the runtime holds one
    # value per name for the service.
    fake["x"] = FakeConfig({"code": "given"})
    assert Config[Promo]("x").value.code == "given"
    assert Config[Promo]("x", scope="shared").value.code == "given"
    assert Config[Promo]("x", scope="global").value.code == "given"


def test_an_unknown_scope_is_a_value_error():
    scope: Any = "app"
    with pytest.raises(ValueError, match="'app'"):
        Config[Promo]("x", scope=scope)


def test_a_config_without_a_value_takes_its_defaults(fake):
    @dataclass
    class Defaults:
        rate: int = 10

    assert Config[Defaults]("missing").value == Defaults(rate=10)
    with pytest.raises(ConfigMismatchError):
        _ = Config[Promo]("missing").value


def test_the_type_argument_is_required(fake):
    fake["promo"] = FakeConfig({"code": "A"})
    with pytest.raises(TypeError, match=r"Config\[T\]"):
        _ = Config("promo").value


def test_on_change_hears_each_new_value_until_stopped(fake):
    handle = fake["promo"] = FakeConfig({"code": "A"})
    promo = Config[Promo]("promo")
    seen = []
    arrived = threading.Event()

    def listen(value):
        seen.append(value.code)
        arrived.set()

    stop = promo.on_change(listen)
    handle.set({"code": "B"})
    assert arrived.wait(5)
    assert seen == ["B"]
    stop()
    arrived.clear()
    handle.set({"code": "C"})
    assert not arrived.wait(1.2)
    assert seen == ["B"]


def test_on_change_gets_rapid_values_once_as_the_latest(fake, monkeypatch):
    handle = fake["promo"] = FakeConfig({"code": "A"})
    promo = Config[Promo]("promo")
    seen = []
    first = threading.Event()
    release = threading.Event()
    arrived = threading.Event()

    def listen(value):
        seen.append(value.code)
        if value.code == "B":
            first.set()
            release.wait(5)
        else:
            arrived.set()

    stop = promo.on_change(listen)
    try:
        handle.set({"code": "B"})
        assert first.wait(5)
        # Two values while the listener is busy, and the value moving on
        # again as the second is handed to it.
        handle.set({"code": "C"})
        handle.set({"code": "D"})
        wait = handle.wait

        def wait_then_move_on(after, timeout):
            got = wait(after, timeout)
            if got is not None and json.loads(got[1])["code"] == "D":
                handle.set({"code": "E"})
            return got

        monkeypatch.setattr(handle, "wait", wait_then_move_on)
        release.set()
        assert arrived.wait(5)
        monkeypatch.setattr(handle, "wait", wait)
        assert seen[:2] == ["B", "D"]
        # E comes next, once, and nothing comes twice.
        time.sleep(1.2)
        assert seen == ["B", "D", "E"]
    finally:
        stop()


# ---- through the real runtime (see conftest's TEST_CONFIGS) ----------------


@dataclass
class RealCheckout:
    max_items: Annotated[int, Min(1)]
    currencies: List[str] = field(default_factory=list)
    timeout: timedelta = timedelta(seconds=30)
    stripe_key: Secret[str] = Secret[str]("StripeKey")


@dataclass
class Flags:
    new_checkout: bool = False


def test_the_runtime_gives_each_config_its_value():
    checkout = Config[RealCheckout]("checkout")
    got = checkout.value
    assert got.max_items == 50
    assert got.currencies == ["USD"]
    assert got.timeout == timedelta(seconds=90)
    assert got.stripe_key.name == "StripeKey"
    assert Config[Flags]("flags", scope="shared").value == Flags(new_checkout=True)


def test_the_native_handle_reuses_json_for_the_same_revision():
    handle = config.runtime().config("checkout")
    assert handle is not None
    revision, text = handle.current()
    again, same_text = handle.current()
    assert again == revision
    assert same_text is text


def test_a_new_value_in_the_live_file_reaches_on_change():
    checkout = Config[RealCheckout]("checkout")
    assert checkout.value.max_items == 50
    seen = []
    arrived = threading.Event()

    def listen(value):
        seen.append(value.max_items)
        arrived.set()

    # Listen on a separate handle so the callback cannot refresh the
    # snapshot cached by the reader above.
    stop = Config[RealCheckout]("checkout").on_change(listen)
    # The session's live file, which every test reads, and the processes
    # they start: what this test writes there is put back as it was found.
    path = os.environ["ENCORE_TEST_CONFIG_FILE"]
    try:
        with open(path, "rb") as f:
            found: Optional[bytes] = f.read()
    except FileNotFoundError:
        found = None
    try:
        live = {
            "revision": "1",
            "configs": [
                {
                    "name": "checkout",
                    "service": "orders",
                    "value": {"max_items": 7, "timeout": "5s"},
                },
                # Invalid: ignored, and the last good value kept.
                {"name": "flags", "value": {"new_checkout": "yes"}},
            ],
        }
        tmp = path + ".tmp"
        with open(tmp, "w") as f:
            json.dump(live, f)
        os.replace(tmp, path)
        assert arrived.wait(10), "the new value never arrived"
        assert seen[-1] == 7
        assert checkout.value.timeout == timedelta(seconds=5)
        assert Config[Flags]("flags", scope="shared").value == Flags(new_checkout=True)
    finally:
        stop()
        if found is None:
            os.remove(path)
        else:
            with open(path, "wb") as f:
                f.write(found)
