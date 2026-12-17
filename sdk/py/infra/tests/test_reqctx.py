"""Request Context: fields, their values and limits, and how they travel."""

from __future__ import annotations

import enum
import json
import logging
import typing
from dataclasses import dataclass
from datetime import timedelta
from typing import Any, Literal, Optional, TypedDict, cast

import pytest
from fake_tracing import FakeBackend
from opentelemetry import context, propagate, trace
from opentelemetry.propagators.composite import CompositePropagator
from opentelemetry.trace import SpanKind

from encore import reqctx
from encore.internal import reqfields
from encore.logs import StructuredLogHandler
from encore.tracing import tracer_provider


@dataclass
class User:
    id: str
    admin: bool = False


class Plan(enum.Enum):
    FREE = "free"
    PRO = "pro"


class Tenant(TypedDict):
    id: str
    plan: Literal["free", "pro"]


user = reqctx.Field[User]("test-user")
tenant = reqctx.Field[str]("test-tenant", trace=True)
carried = reqctx.Field[str]("test-carried", pubsub=True)


def test_a_field_reads_what_was_set_in_its_block():
    assert user.get() is None
    with user.set(User(id="u1")):
        assert user.get() == User(id="u1")
        with user.unset():
            assert user.get() is None
        with user.set(User(id="u2", admin=True)):
            assert user.get() == User(id="u2", admin=True)
        assert user.get() == User(id="u1")
    assert user.get() is None


def test_reads_reuse_type_hints_but_build_fresh_values(monkeypatch):
    @dataclass
    class Team:
        name: str

    teams = reqctx.Field[list[Team]]("test-teams")
    original = typing.get_type_hints
    resolutions = 0

    def counted(cls, **kwargs):
        nonlocal resolutions
        if cls is Team:
            resolutions += 1
        return original(cls, **kwargs)

    monkeypatch.setattr(typing, "get_type_hints", counted)
    ctx = teams.context([Team("a"), Team("b")])
    first = teams.get(ctx)
    assert first is not None
    first[0].name = "changed"
    assert teams.get(ctx) == [Team("a"), Team("b")]
    assert teams.get(teams.context([Team("c")])) == [Team("c")]
    assert resolutions == 1


def test_union_tags_select_the_member_on_each_read():
    @dataclass
    class Person:
        name: str
        kind: typing.Annotated[Literal["person"], "tag"]

    @dataclass
    class Bot:
        kind: Literal["bot"]
        roles: list[str]

    principal = reqctx.Field[typing.Union[Person, Bot]]("test-principal")
    bot = principal.context(Bot("bot", ["read"]))
    person = principal.context(Person("Alice", "person"))
    first = principal.get(bot)
    assert isinstance(first, Bot)
    first.roles.append("write")
    assert principal.get(person) == Person("Alice", "person")
    assert principal.get(bot) == Bot("bot", ["read"])


def test_values_round_trip_as_their_type():
    cases: list[tuple[Any, Any]] = [
        (reqctx.Field[Plan]("test-plan"), Plan.PRO),
        (reqctx.Field[Tenant]("test-tenant-typed"), {"id": "t", "plan": "pro"}),
        (reqctx.Field[timedelta]("test-ttl"), timedelta(minutes=90)),
        (reqctx.Field[timedelta]("test-ttl-us"), timedelta(microseconds=1500)),
        (reqctx.Field[list[int]]("test-ids"), [1, 2, 3]),
        (reqctx.Field[dict[str, float]]("test-weights"), {"a": 0.5}),
        (reqctx.Field[Optional[str]]("test-maybe"), "x"),
        (reqctx.Field[int]("test-count"), 7),
    ]
    for field, value in cases:
        with field.set(value):
            assert field.get() == value, field


def test_a_named_reference_keeps_its_type():
    ref = reqctx.Field[User].named("test-user")
    assert ref.name == "test-user"
    with user.set(User(id="u1")):
        assert ref.get() == User(id="u1")
    # Without a type, the value reads as its JSON.
    with user.set(User(id="u1")):
        assert reqctx.Field.named("test-user").get() == {"id": "u1", "admin": False}


def test_explicit_contexts():
    ctx = user.context(User(id="u1"))
    assert user.get() is None
    assert user.get(ctx) == User(id="u1")
    assert tenant.get(tenant.context("acme", ctx)) == "acme"


def test_requests_carry_only_names_a_field_could_have():
    # The parser checks the declarations, by the same rule.
    for name in ["a1-b2", "us--er", "a" * 63]:
        assert reqfields.valid_name(name), name
    for name in ["User", "user_id", "-user", "user-", "", "1user", "a" * 64]:
        assert not reqfields.valid_name(name), name


def test_limits_fail_where_the_value_is_set():
    big = reqctx.Field[str]("test-big")
    with pytest.raises(ValueError, match="4096"):
        with big.set("x" * 4000):
            pass
    with pytest.raises(ValueError, match="1024"):
        with carried.set("x" * 1000):
            pass
    # A field not on messages takes up to 4 KiB, but all of them 8 KiB.
    other = reqctx.Field[str]("test-big-2")
    third = reqctx.Field[str]("test-big-3")
    with big.set("x" * 2900), other.set("y" * 2900):
        with pytest.raises(ValueError, match="8192"):
            with third.set("z" * 2900):
                pass


def test_values_a_field_cannot_hold_raise():
    with pytest.raises(TypeError, match="test-user"):
        with user.set(cast(Any, object())):
            pass


@pytest.mark.parametrize("value", [float("nan"), float("inf"), float("-inf")])
def test_values_json_has_no_form_for_raise(value):
    # The other languages' services would read the field as not set.
    ratio = reqctx.Field[float]("test-ratio")
    with pytest.raises(ValueError, match="test-ratio.*JSON compliant"):
        with ratio.set(value):
            pass
    ratios = reqctx.Field[list[float]]("test-ratios")
    with pytest.raises(ValueError, match="test-ratios.*JSON compliant"):
        ratios.context([1.0, value])


def test_undecodable_values_read_as_unset_and_are_logged_once(
    caplog: pytest.LogCaptureFixture,
):
    count = reqctx.Field[int]("test-undecodable")
    caplog.set_level(logging.WARNING, logger="encore.reqctx")
    for raw in [reqfields.encode("seven"), "!!not base64!!"]:
        token = context.attach(reqfields.with_fields({"test-undecodable": raw}))
        try:
            assert count.get() is None
            assert count.get() is None
        finally:
            context.detach(token)
    logged = [r for r in caplog.records if "test-undecodable" in r.getMessage()]
    assert len(logged) == 1
    record = json.loads(StructuredLogHandler().format(logged[0]))
    assert record["logger"] == "encore.sdk"
    assert record["encore.runtime.target"] == "encore.reqctx"
    # Never what the value holds.
    assert "seven" not in logged[0].getMessage()


def test_the_propagator_extracts_fields_and_injects_none():
    # As encore.start() composes it into the global propagator.
    propagator = CompositePropagator(
        [propagate.get_global_textmap(), reqfields.Propagator()]
    )
    value = reqfields.encode({"id": "u9"})
    carrier = {
        "traceparent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        "X-Encore-Meta-Ctx-Test-User": value,
        "x-encore-meta-ctx-Not_Kebab": "x",
    }
    ctx = propagator.extract(carrier)
    assert user.get(ctx) == User(id="u9")
    assert reqfields.current(ctx) == {"test-user": value}
    assert trace.get_current_span(ctx).get_span_context().is_valid

    out: dict[str, str] = {}
    propagator.inject(out, user.context(User(id="u1")))
    assert not any(k.startswith(reqfields.HEADER_PREFIX) for k in out)


def test_the_propagator_sets_each_field_over_the_contexts():
    propagator = reqfields.Propagator()
    had = reqfields.with_fields({"plan": "InBybyI", "test-user": "bnVsbA"})
    value = reqfields.encode({"id": "u9"})

    ctx = propagator.extract({"x-encore-meta-ctx-test-user": value}, had)
    assert reqfields.current(ctx) == {"plan": "InBybyI", "test-user": value}
    # The context it was given is as it was.
    assert reqfields.current(had) == {"plan": "InBybyI", "test-user": "bnVsbA"}

    assert propagator.extract({"traceparent": "x"}, had) is had

    # Fields read are taken as they are: together they may be more than
    # setting a field would let them be.
    full = reqfields.with_fields({"big": "x" * reqfields.MAX_SIZE})
    ctx = propagator.extract({"x-encore-meta-ctx-test-user": value}, full)
    assert reqfields.current(ctx) == {
        "big": "x" * reqfields.MAX_SIZE,
        "test-user": value,
    }


def test_headers_are_read_in_any_case_and_as_bytes():
    assert reqfields.from_headers(
        [
            (b"x-encore-meta-ctx-a", b"1"),
            ("X-ENCORE-META-CTX-B", "2"),
            (b"x-encore-meta-ctx-a", b"ignored"),
            (b"accept", b"*/*"),
        ]
    ) == {"a": "1", "b": "2"}


def test_messages_hand_the_runtime_every_field():
    # The runtime publishes with those declared with `pubsub`, and hands a
    # handler only those.
    with carried.set("c"), tenant.set("t"):
        attrs = reqfields.message_attributes()
    assert attrs == {
        "encore_ctx_test-carried": reqfields.encode("c"),
        "encore_ctx_test-tenant": reqfields.encode("t"),
    }

    delivered = {
        "encore_ctx_test-carried": reqfields.encode("c"),
        "encore_ctx_Bad_Name": "x",
        "plain": "1",
    }
    assert reqfields.from_message_attributes(delivered) == {
        "test-carried": reqfields.encode("c")
    }
    too_big = {"encore_ctx_test-carried": "x" * 1025}
    assert reqfields.from_message_attributes(too_big) == {}


def test_published_attributes_replace_forged_fields():
    from encore.pubsub import _with_request_context

    given = {"k": "v", "encore_ctx_test-carried": "forged"}
    assert _with_request_context(given) == {"k": "v"}
    with carried.set("c"):
        assert _with_request_context(given) == {
            "k": "v",
            "encore_ctx_test-carried": reqfields.encode("c"),
        }
    assert given == {"k": "v", "encore_ctx_test-carried": "forged"}


class _Delivered:
    def __init__(self, attributes: dict[str, str], span: Optional[bytes]) -> None:
        self.attributes = attributes
        self.span_context = span
        self.tracestate = "encore=rc" if span else ""


def test_a_handler_runs_in_its_message_s_span_with_its_fields():
    from encore.pubsub import _handler_context

    span = bytes([1]) * 16 + bytes([2]) * 8 + b"\x01"
    ctx = _handler_context(
        cast(Any, _Delivered({"encore_ctx_test-carried": reqfields.encode("c")}, span))
    )
    sc = trace.get_current_span(ctx).get_span_context()
    assert sc.trace_id == int.from_bytes(bytes([1]) * 16, "big")
    assert sc.span_id == int.from_bytes(bytes([2]) * 8, "big")
    assert sc.trace_flags.sampled
    assert sc.trace_state.get("encore") == "rc"
    assert carried.get(ctx) == "c"

    bare = _handler_context(cast(Any, _Delivered({}, None)))
    assert not trace.get_current_span(bare).get_span_context().is_valid
    assert reqfields.current(bare) == {}


def test_recorded_fields_are_attributes_of_spans_started_with_them(
    backend: FakeBackend,
):
    tracer = tracer_provider().get_tracer("test")
    with tenant.set("acme"), user.set(User(id="u1")):
        tracer.start_span("op", kind=SpanKind.INTERNAL, attributes={"a": 1}).end()
    tracer.start_span("outside").end()
    with_field, without = backend.spans()
    assert with_field.attributes == {"encore.ctx.test-tenant": '"acme"', "a": 1}
    assert without.attributes == {}


def test_the_test_a_request_is_made_for_is_its_spans_test_id(monkeypatch):
    # Encore's own field under test is one attribute, in one form, whichever
    # SDK records the span: the id as it is, not its JSON.
    listed = {"encore-test": reqfields.Config(pubsub=True, trace=True)}
    monkeypatch.setattr(reqfields, "_declared", listed.get)

    def of(value: str) -> dict:
        return reqfields.span_attributes(reqfields.with_fields({"encore-test": value}))

    assert of(reqfields.encode("0123456789abcdef")) == {
        "encore.test.id": "0123456789abcdef"
    }
    # A value that is no JSON string is no test's id.
    assert of(reqfields.encode(7)) == {}
    assert of("!") == {}
    # Only where the app's runtime config lists the field, as a test session's does.
    monkeypatch.setattr(reqfields, "_declared", {}.get)
    assert of(reqfields.encode("0123456789abcdef")) == {}


def test_a_field_travels_as_the_runtime_config_lists_it(monkeypatch):
    # The runtime config lists every field the app declares, so a field this
    # process only references travels as declared; one it does not list has
    # this process's declaration, or none.
    listed = {"test-listed": reqfields.Config(pubsub=True, trace=True)}
    monkeypatch.setattr(reqfields, "_declared", listed.get)
    reqfields.declare("test-listed", reqfields.Config())
    assert reqfields.config_of("test-listed") == reqfields.Config(
        pubsub=True, trace=True
    )
    assert reqfields.config_of("test-carried") == reqfields.Config(pubsub=True)
    assert reqfields.config_of("test-nowhere") == reqfields.Config()
