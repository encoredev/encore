"""encore.gateway without the gateway.

Its Middleware's checks, the specs they register as, the Request and Response a
hook is shown, and the dispatcher against a fake host.
"""

from __future__ import annotations

import asyncio
import json
import logging
from dataclasses import dataclass
from datetime import timedelta
from types import SimpleNamespace
from typing import Any, Optional

import pytest
from opentelemetry import context as otel_context

from encore import gateway, reqctx
from encore.errs import APIError, ErrCode
from encore.gateway import _serve, match
from encore.gateway import _Lane
from encore.internal import reqfields


@dataclass
class User:
    id: str
    admin: bool = False


current_user = reqctx.Field[User]("gw-user")
plan = reqctx.Field[str]("gw-plan")

# --- Middleware's checks ---


def test_a_misspelled_hook_is_refused_with_its_likeliest_name() -> None:
    with pytest.raises(
        TypeError,
        match=r"on_requst is not a Middleware hook; did you mean 'on_request'\?",
    ):

        class Auth(gateway.Middleware):
            async def on_requst(self, req: gateway.Request) -> None: ...


def test_methods_starting_with_on_are_hooks_and_others_are_free() -> None:
    with pytest.raises(TypeError, match="other methods may not start with 'on_'"):

        class Auth(gateway.Middleware):
            async def on_frobnicate(self) -> None: ...

    class Fine(gateway.Middleware):
        on_error = gateway.ErrorPolicy.FAIL_OPEN

        def helper(self) -> int:
            return 1

        async def on_request(self, req: gateway.Request) -> None: ...

    assert Fine()._hooks() == ("on_request",)


def test_a_hook_is_async() -> None:
    with pytest.raises(
        TypeError, match="must be an async method: 'async def on_complete'"
    ):

        class Auth(gateway.Middleware):
            def on_complete(self, done: gateway.Completed) -> None: ...  # ty: ignore[invalid-method-override]


def test_an_instance_is_checked_as_it_sets_its_settings() -> None:
    class Limit(gateway.Middleware):
        async def on_request(self, req: gateway.Request) -> None: ...

    limit = Limit()
    with pytest.raises(ValueError, match="not kebab-case"):
        limit.name = "Limit"
    with pytest.raises(TypeError, match="must be a Matcher"):
        limit.match = "/admin"  # ty: ignore[invalid-assignment]
    with pytest.raises(ValueError, match="positive timedelta"):
        limit.timeout = timedelta(0)
    with pytest.raises(TypeError, match="define hooks as async methods of the class"):
        limit.on_request = lambda req: None  # ty: ignore[invalid-assignment]
    limit.name = "limit-admin"
    limit.match = match.path_prefix("/admin")
    assert limit._name() == "limit-admin"


def test_a_name_defaults_to_the_class_name_in_kebab_case() -> None:
    class JWTAuth(gateway.Middleware):
        async def on_request(self, req: gateway.Request) -> None: ...

    class RateLimitV2(gateway.Middleware):
        async def on_complete(self, done: gateway.Completed) -> None: ...

    assert JWTAuth()._name() == "jwt-auth"
    assert RateLimitV2()._name() == "rate-limit-v2"


def test_serve_refuses_what_needs_every_middleware_to_tell() -> None:
    class NoHooks(gateway.Middleware):
        pass

    class Auth(gateway.Middleware):
        async def on_request(self, req: gateway.Request) -> None: ...

    with pytest.raises(gateway.GatewayError, match="defines no hook"):
        _serve._check([NoHooks()])
    with pytest.raises(gateway.GatewayError, match="two middleware are named 'auth'"):
        _serve._check([Auth(), Auth()])
    with pytest.raises(gateway.GatewayError, match=r"instantiate it, as Auth\(\)"):
        _serve._check([Auth])
    with pytest.raises(gateway.GatewayError, match="at least one Middleware"):
        _serve._check([])


def test_a_middleware_registers_as_the_core_spells_it() -> None:
    class Auth(gateway.Middleware):
        match = match.path_prefix("/api") & ~match.header("x-internal")
        timeout = timedelta(milliseconds=1500)
        on_error = gateway.ErrorPolicy.FAIL_OPEN

        async def on_request(self, req: gateway.Request) -> None: ...

        async def on_complete(self, done: gateway.Completed) -> None: ...

    assert json.loads(_serve._spec(Auth())) == {
        "name": "auth",
        "interest": {
            "hooks": ["request", "complete"],
            # Everything, which reaches Python as a hook reads it; cookies
            # are parsed from the headers then.
            "reads": {
                "headers": ["*"],
                "query": ["*"],
                "cookies": [],
                "responseHeaders": ["*"],
            },
            "match": {
                "all": [
                    {"path": {"prefix": "/api"}},
                    {
                        "not": {
                            "header": {"name": "x-internal", "cond": {"present": True}}
                        }
                    },
                ]
            },
        },
        "timeoutMs": 1500,
        "onError": "failOpen",
    }


def test_matchers_spell_the_cores_match_json() -> None:
    cases = [
        (match.service("users", "orders"), {"service": ["users", "orders"]}),
        (
            match.route("GET", "/users/{id}"),
            {"route": {"method": "GET", "template": "/users/{id}"}},
        ),
        (match.route(None, "/users/{id}"), {"route": {"template": "/users/{id}"}}),
        (match.method("POST"), {"method": ["POST"]}),
        (match.path("/healthz"), {"path": {"exact": "/healthz"}}),
        (match.path_glob("/users/*/posts/**"), {"path": {"glob": "/users/*/posts/**"}}),
        (
            match.query("page", match.regex("[0-9]+")),
            {"query": {"name": "page", "cond": {"regex": "[0-9]+"}}},
        ),
        (
            match.cookie("session", match.absent()),
            {"cookie": {"name": "session", "cond": {"absent": True}}},
        ),
        (
            match.header("x-plan", match.one_of("pro", "team")),
            {"header": {"name": "x-plan", "cond": {"oneOf": ["pro", "team"]}}},
        ),
        (
            match.header("x-env", match.equals("prod")),
            {"header": {"name": "x-env", "cond": {"equals": "prod"}}},
        ),
        (match.any_of(), {"anyOf": []}),
        (
            match.method("GET") | match.method("HEAD"),
            {"anyOf": [{"method": ["GET"]}, {"method": ["HEAD"]}]},
        ),
    ]
    for matcher, expected in cases:
        assert matcher._to_json() == expected
    with pytest.raises(TypeError, match="takes Matchers"):
        match.all_of("GET")  # ty: ignore[invalid-argument-type]
    with pytest.raises(TypeError, match="takes a Cond"):
        match.header("x", "present")  # ty: ignore[invalid-argument-type]


# --- Request and Response ---


class FakeView(SimpleNamespace):
    """A request as the native ``GatewayView`` shows it."""

    def header_values(self, name: str) -> list[str]:
        return [v for n, v in self.headers if n == name.lower()]

    def query_values(self, name: str) -> list[str]:
        return [v for n, v in self.query if n == name]

    def path_param(self, name: str) -> Optional[str]:
        return dict(self.params).get(name)

    def cookie(self, name: str) -> Optional[str]:
        for header in self.header_values("cookie"):
            for pair in header.split(";"):
                n, _, v = pair.strip().partition("=")
                if n == name:
                    return v
        return None


def view(**overrides: Any) -> FakeView:
    """A request as the host shows it."""
    fields: dict[str, Any] = {
        "gateway": "edge",
        "service": "users",
        "route": "/users/{id}",
        "method": "GET",
        "path": "/users/7",
        "host": "edge.example.com",
        "client_ip": "203.0.113.9",
        "params": [("id", "7")],
        "headers": [
            ("authorization", "Bearer t"),
            ("x-tenant", "acme"),
            ("x-tenant", "beta"),
            ("cookie", "theme=dark; session=abc"),
        ],
        "query": [("page", "2")],
        "traceparent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        "tracestate": "encore=r",
        "context": [],
    }
    fields.update(overrides)
    return FakeView(**fields)


def request(**overrides: Any) -> gateway.Request:
    return gateway.Request._new("auth", 7, view(**overrides), _Lane())


def test_a_request_shows_any_of_its_headers_query_and_cookies() -> None:
    req = request()
    assert (req.id, req.method, req.path, req.service, req.route) == (
        7,
        "GET",
        "/users/7",
        "users",
        "/users/{id}",
    )
    assert req.header("AUTHORIZATION") == "Bearer t"
    assert req.header_values("x-tenant") == ["acme", "beta"]
    assert req.header("x-missing") is None
    assert req.query("page") == "2"
    assert req.query("missing") is None
    assert req.cookie("session") == "abc"
    assert req.cookie("missing") is None
    assert req.path_param("id") == "7"
    assert str(req.client_ip) == "203.0.113.9"
    with pytest.raises(KeyError):
        req.path_param("nope")
    # A request known only by its id shows nothing.
    unknown = gateway.Request._new("auth", 8, None, _Lane())
    assert (unknown.method, unknown.header("authorization"), unknown.client_ip) == (
        "",
        None,
        None,
    )


def test_a_request_is_edited_only_while_its_middleware_decides() -> None:
    req = request()
    with pytest.raises(RuntimeError, match="Request.set_header is only for on_request"):
        req.set_header("x-user", "42")
    req._deciding = True
    req.set_header("x-tenant", "gamma")
    req.add_header("x-user", "42")
    req.del_header("authorization")
    req.add_header("x-tenant", "delta")
    req.set_attributes(
        {"user.id": "42", "user.admin": False, "user.age": 3, "user.score": 1.5}
    )
    req.skip(gateway.Hook.RESPONSE | gateway.Hook.COMPLETE)
    # The edits show in what it reads.
    assert req.header_values("x-tenant") == ["gamma", "delta"]
    assert req.header("X-User") == "42"
    assert req.header("authorization") is None
    assert req._edits == [
        (0, "x-tenant", "gamma"),
        (1, "x-user", "42"),
        (2, "authorization", ""),
        (1, "x-tenant", "delta"),
    ]
    assert req._skip == 4 | 16
    for name in (
        "x-encore-meta-caller",
        "Traceparent",
        "content-length",
        "Access-Control-Allow-Origin",
    ):
        with pytest.raises(ValueError, match="the header is Encore's to set"):
            req.set_header(name, "x")
    with pytest.raises(
        TypeError, match="a span attribute is a str, bool, int or float"
    ):
        req.set_attributes({"user.tags": ["a"]})  # ty: ignore[invalid-argument-type]


def test_a_request_s_context_fields_are_set_only_while_its_middleware_decides() -> None:
    req = request(context=[("gw-plan", reqfields.encode("pro"))])
    # As the Middleware before it set them.
    assert req.get(plan) == "pro"
    assert req.get(current_user) is None
    with pytest.raises(RuntimeError, match="Request.set is only for on_request"):
        req.set(current_user, User("ada"))
    req._deciding = True
    req.set(current_user, User("ada", admin=True))
    req.unset(plan)
    assert req.get(current_user) == User("ada", admin=True)
    assert req.get(plan) is None
    ada = reqfields.encode({"id": "ada", "admin": True})
    assert req._changes == [("gw-user", ada), ("gw-plan", None)]
    with pytest.raises(ValueError, match="exceeding the 4096-byte per-field limit"):
        req.set(plan, "x" * 4096)
    with pytest.raises(TypeError, match="reqctx: field 'gw-plan'"):
        req.set(plan, object())  # ty: ignore[invalid-argument-type]
    with pytest.raises(TypeError, match="takes an encore.reqctx.Field, not a str"):
        req.set("gw-plan", "pro")  # ty: ignore[invalid-argument-type]
    # Refused values set nothing.
    assert req._fields == {"gw-user": ada}
    assert len(req._changes) == 2


def test_a_request_s_span_context_is_its_trace_at_the_gateway() -> None:
    sc = request().span_context
    assert sc.is_valid and sc.is_remote
    assert format(sc.trace_id, "032x") == "0af7651916cd43dd8448eb211c80319c"
    assert sc.trace_state.get("encore") == "r"
    assert not request(traceparent=None).span_context.is_valid
    assert not request(traceparent="garbage").span_context.is_valid


def test_a_response_is_edited_only_in_on_response() -> None:
    resp = gateway.Response._new(
        "auth", event("response", status=200, headers=[("x-a", "1"), ("x-b", "2")])
    )
    assert resp.status == 200
    assert resp.header("X-A") == "1"
    assert resp.header("x-missing") is None
    with pytest.raises(RuntimeError, match="only for on_response"):
        resp.set_header("x-a", "2")
    resp._editing = True
    resp.set_header("x-a", "2")
    resp.add_header("x-a", "3")
    resp.del_header("x-b")
    assert resp.header_values("x-a") == ["2", "3"]
    assert resp.header("x-b") is None
    with pytest.raises(ValueError):
        resp.set_header("content-length", "1")


def test_rejections_answer_as_their_code_or_as_they_are() -> None:
    rej = gateway.reject(ErrCode.RESOURCE_EXHAUSTED, "slow down").with_header(
        "retry-after", "3"
    )
    assert (rej.status, rej.code, rej.message, rej.headers) == (
        429,
        ErrCode.RESOURCE_EXHAUSTED,
        "slow down",
        [("retry-after", "3")],
    )
    redirect = gateway.respond(302, {"location": "/login"}, b"")
    assert (redirect.status, redirect.code, redirect.headers) == (
        302,
        None,
        [("location", "/login")],
    )
    with pytest.raises(ValueError):
        gateway.respond(42)
    assert ErrCode.UNAUTHENTICATED.http_status == 401
    assert ErrCode.CANCELED.http_status == 499


# --- the dispatcher, against a fake host ---


class FakeHost:
    """The native gateway functions, recording what they are answered."""

    def __init__(self) -> None:
        self.answers: list[tuple[str, tuple[Any, ...]]] = []
        self.answered = asyncio.Event()
        #: How long each event's hook has waited, by event id; 0 for one not
        #: here. None: the gateway gave up on it.
        self.waited: dict[int, Optional[float]] = {}
        #: Whether the gateway takes answers: False, as for answers too late.
        self.takes = True

    def _record(self, name: str, *args: Any) -> bool:
        self.answers.append((name, args))
        self.answered.set()
        return self.takes

    def gateway_waited(self, event_id: int) -> Optional[float]:
        return self.waited.get(event_id, 0.0)

    def gateway_continue(self, *args: Any) -> bool:
        return self._record("continue", *args)

    def gateway_respond(self, *args: Any) -> bool:
        return self._record("respond", *args)

    def gateway_response_edits(self, *args: Any) -> bool:
        return self._record("response_edits", *args)

    def gateway_fail(self, *args: Any) -> bool:
        return self._record("fail", *args)


class FakeEvent(SimpleNamespace):
    """A hook event as the native ``GatewayEvent`` shows it."""

    def response_header_values(self, name: str) -> list[str]:
        return [v for n, v in self.headers if n == name.lower()]


def event(
    kind: str, middleware: int = 0, request: int = 1, event_id: int = 0, **fields: Any
) -> FakeEvent:
    base: dict[str, Any] = {
        "kind": kind,
        "middleware": middleware,
        "request": request,
        "event_id": event_id,
        "view": None,
        "chunk": None,
        "end": False,
        "status": None,
        "headers": [],
        "completed": None,
    }
    base.update(fields)
    return FakeEvent(**base)


def completed_of(
    status: int = 200, rejected_by: Optional[str] = None
) -> SimpleNamespace:
    return SimpleNamespace(
        status=status,
        rejected_by=rejected_by,
        error=None,
        received_unix_nanos=1_700_000_000_000_000_000,
        duration_nanos=2_500_000,
        upstream_duration_nanos=1_000_000,
        request_body_size=0,
        response_body_size=8,
    )


async def dispatch(
    mws: list[gateway.Middleware],
    events: list[FakeEvent],
    host: Optional[FakeHost] = None,
) -> FakeHost:
    host = host if host is not None else FakeHost()
    loop = asyncio.get_running_loop()
    d = _serve._Dispatcher(
        loop, host, {i: _serve._Registered(mw) for i, mw in enumerate(mws)}
    )
    d._deliver(events)
    await d.drained()
    return host


async def test_hooks_run_in_order_and_their_outcomes_are_answered() -> None:
    seen: dict[int, list[str]] = {1: [], 2: []}

    class Auth(gateway.Middleware):
        async def on_request(self, req: gateway.Request) -> None:
            seen[req.id].append("request")
            if req.header("authorization") is None:
                raise gateway.reject(ErrCode.UNAUTHENTICATED, "missing token")
            req.set_header("x-user", "42")
            req.state = "user-42"

        async def on_request_body(
            self, req: gateway.Request, chunk: bytes, end: bool
        ) -> None:
            seen[req.id].append(f"body {chunk!r} {end}")

        async def on_response(
            self, req: gateway.Request, resp: gateway.Response
        ) -> None:
            seen[req.id].append(f"response {resp.status} {req.state}")
            resp.set_header("x-authenticated-as", req.state)

        async def on_complete(self, done: gateway.Completed) -> None:
            seen[done.request.id].append(
                f"complete {done.status} {done.request.state} {done.duration.total_seconds()}"
            )

    host = await dispatch(
        [Auth()],
        [
            event("request", event_id=10, view=view()),
            event("request_body", chunk=b"hi", end=True),
            event("response", event_id=11, status=200),
            event("complete", view=view(), completed=completed_of()),
            event("finish"),
            # Another request, refused.
            event("request", request=2, event_id=12, view=view(headers=[])),
            event("finish", request=2),
        ],
    )
    # In order within a request; requests run concurrently.
    assert seen == {
        1: [
            "request",
            "body b'hi' True",
            "response 200 user-42",
            "complete 200 user-42 0.0025",
        ],
        2: ["request"],
    }
    assert sorted(host.answers, key=lambda a: a[1][0]) == [
        ("continue", (10, [(0, "x-user", "42")], [], [], 0)),
        ("response_edits", (11, [(0, "x-authenticated-as", "user-42")])),
        ("respond", (12, 401, "unauthenticated", "missing token", [], None)),
    ]


async def test_hooks_run_in_their_request_s_context_as_on_request_sets_it() -> None:
    seen: list[Any] = []

    async def read_plan() -> Optional[str]:
        await asyncio.sleep(0)
        return plan.get()

    class Auth(gateway.Middleware):
        async def on_request(self, req: gateway.Request) -> None:
            seen.append(("before", plan.get(), current_user.get()))
            req.set(current_user, User("ada"))
            # A task started now copies the hook's context: it reads the
            # fields as the hook goes on to set them, as its calls send them.
            later = asyncio.ensure_future(read_plan())
            req.set(plan, "team")
            seen.append(("task", await later))
            seen.append(("after", current_user.get(), reqfields.current()))

        async def on_response(
            self, req: gateway.Request, resp: gateway.Response
        ) -> None:
            seen.append(("response", current_user.get()))

        async def on_complete(self, done: gateway.Completed) -> None:
            seen.append(("complete", done.request.get(plan), plan.get()))

    host = await dispatch(
        [Auth()],
        [
            event(
                "request",
                event_id=10,
                view=view(context=[("gw-plan", reqfields.encode("pro"))]),
            ),
            event("response", event_id=11, status=200),
            event(
                "complete",
                view=view(context=[("gw-plan", reqfields.encode("team"))]),
                completed=completed_of(),
            ),
            event("finish"),
        ],
    )
    user, team = (
        reqfields.encode({"id": "ada", "admin": False}),
        reqfields.encode("team"),
    )
    assert seen == [
        ("before", "pro", None),
        ("task", "team"),
        ("after", User("ada"), {"gw-plan": team, "gw-user": user}),
        ("response", User("ada")),
        ("complete", "team", "team"),
    ]
    assert host.answers[0] == (
        "continue",
        (10, [], [("gw-user", user), ("gw-plan", team)], [], 0),
    )
    # Outside its hooks, none of the request's context is current.
    assert reqfields.current(otel_context.get_current()) == {}


async def test_a_failing_hook_fails_and_its_middleware_s_policy_decides() -> None:
    class Flaky(gateway.Middleware):
        timeout = timedelta(milliseconds=50)

        async def on_request(self, req: gateway.Request) -> None:
            if req.path == "/slow":
                await asyncio.sleep(1)
            if req.path == "/error":
                raise APIError(ErrCode.PERMISSION_DENIED, "no")
            if req.path == "/redirect":
                raise gateway.respond(302, [("location", "/login")])
            raise KeyError("boom")

    host = await dispatch(
        [Flaky()],
        [
            event("request", request=1, event_id=1, view=view(path="/slow")),
            event("request", request=2, event_id=2, view=view(path="/error")),
            event("request", request=3, event_id=3, view=view(path="/redirect")),
            event("request", request=4, event_id=4, view=view(path="/raises")),
        ],
    )
    answers = dict((args[0], (name, args)) for name, args in host.answers)
    # A timeout is the gateway's: 503 when failing closed.
    assert answers[1] == (
        "fail",
        (1, "request", "exceeded timeout of 0.05s", "timeout"),
    )
    assert answers[2] == ("respond", (2, 403, "permission_denied", "no", [], None))
    assert answers[3] == ("respond", (3, 302, None, "", [("location", "/login")], b""))
    assert answers[4] == ("fail", (4, "request", "KeyError: 'boom'", "error"))


async def test_a_timeout_error_a_hook_raises_is_its_error(
    caplog: pytest.LogCaptureFixture,
) -> None:
    async def lookup() -> None:
        # A call of its own timing out, well within the hook's timeout.
        await asyncio.wait_for(asyncio.sleep(1), 0.01)

    class Auth(gateway.Middleware):
        timeout = timedelta(seconds=5)

        async def on_request(self, req: gateway.Request) -> None:
            await lookup()

        async def on_response(
            self, req: gateway.Request, resp: gateway.Response
        ) -> None:
            await lookup()

    with caplog.at_level(logging.ERROR, logger="encore.gateway"):
        host = await dispatch(
            [Auth()],
            [
                event("request", request=1, event_id=1, view=view()),
                event("response", request=2, event_id=2, status=200),
            ],
        )
    # Not the gateway's timeout: failed as any other error, and logged.
    assert sorted(host.answers, key=lambda a: a[1][0]) == [
        ("fail", (1, "request", "TimeoutError", "error")),
        ("fail", (2, "response", "TimeoutError", "error")),
    ]
    assert [r.exc_info is not None for r in caplog.records] == [True, True]


async def test_a_hook_cancelled_at_its_timeout_times_out_whatever_it_raises() -> None:
    class Slow(gateway.Middleware):
        timeout = timedelta(milliseconds=50)

        async def on_request(self, req: gateway.Request) -> None:
            try:
                await asyncio.sleep(1)
            except asyncio.CancelledError:
                # Cancelled at the deadline, and told as a timeout of its own.
                raise asyncio.TimeoutError() from None

    host = await dispatch(
        [Slow()], [event("request", request=1, event_id=1, view=view())]
    )
    assert host.answers == [
        ("fail", (1, "request", "exceeded timeout of 0.05s", "timeout")),
    ]


async def test_hooks_run_only_while_the_gateway_waits_for_them() -> None:
    ran: list[str] = []

    class Auth(gateway.Middleware):
        timeout = timedelta(seconds=1)

        async def on_request(self, req: gateway.Request) -> None:
            ran.append(req.path)
            if req.path == "/slow":
                await asyncio.sleep(10)

        async def on_response(
            self, req: gateway.Request, resp: gateway.Response
        ) -> None:
            ran.append(f"response {req.path}")

    host = FakeHost()
    host.waited = {
        # The gateway gave up on these while they were queued.
        1: None,
        3: None,
        # Queued past its timeout, but not yet given up on.
        2: 1.5,
        # Queued for most of its timeout: a little is left.
        4: 0.95,
    }
    await dispatch(
        [Auth()],
        [
            event("request", request=1, event_id=1, view=view(path="/gone")),
            event("request", request=2, event_id=2, view=view(path="/late")),
            event("response", request=1, event_id=3, status=200),
            event("request", request=4, event_id=4, view=view(path="/slow")),
        ],
        host,
    )
    # Only the one left time ran, and it was cut off when that ran out.
    assert ran == ["/slow"]
    assert sorted(host.answers, key=lambda a: a[1][0]) == [
        ("fail", (2, "request", "exceeded timeout of 1.0s", "timeout")),
        ("fail", (4, "request", "exceeded timeout of 1.0s", "timeout")),
    ]


async def test_what_a_hook_did_is_undone_when_its_answer_is_not_taken() -> None:
    seen: list[Any] = []

    class Auth(gateway.Middleware):
        async def on_request(self, req: gateway.Request) -> None:
            req.state = "from on_request"
            req.set(current_user, User("ada"))
            req.set_header("x-user", "ada")
            if req.path == "/raises":
                raise KeyError("boom")

        async def on_response(
            self, req: gateway.Request, resp: gateway.Response
        ) -> None:
            seen.append((req.state, req.get(current_user), req.header("x-user")))
            req.state = "from on_response"

        async def on_complete(self, done: gateway.Completed) -> None:
            seen.append(done.request.state)

    # Answered too late: the gateway went on without the hook.
    host = FakeHost()
    host.takes = False
    await dispatch(
        [Auth()],
        [
            event("request", event_id=1, view=view(headers=[])),
            event("response", event_id=2, status=200),
            event("complete", view=view(), completed=completed_of()),
            event("finish"),
        ],
        host,
    )
    assert seen == [(None, None, None), None]

    # Failed: the same, whatever on_error does with the request.
    seen.clear()
    await dispatch(
        [Auth()],
        [
            event("request", event_id=1, view=view(path="/raises", headers=[])),
            event("response", event_id=2, status=200),
            event("finish"),
        ],
    )
    assert seen == [(None, None, None)]


async def test_a_failed_hook_s_state_is_the_object_it_was_not_a_copy() -> None:
    seen: list[Any] = []

    class Meter(gateway.Middleware):
        async def on_request(self, req: gateway.Request) -> None:
            req.state = {"billed": False}

        async def on_response(
            self, req: gateway.Request, resp: gateway.Response
        ) -> None:
            if req.path == "/replaces":
                req.state = {"billed": True}
            else:
                req.state["billed"] = True
            raise KeyError("boom")

        async def on_complete(self, done: gateway.Completed) -> None:
            seen.append((done.request.path, done.request.state))

    for path in ("/replaces", "/changes"):
        await dispatch(
            [Meter()],
            [
                event("request", event_id=1, view=view(path=path)),
                event("response", event_id=2, status=200),
                event("complete", view=view(path=path), completed=completed_of()),
                event("finish"),
            ],
        )
    # A new object is undone; a change inside the one it had is not.
    assert seen == [
        ("/replaces", {"billed": False}),
        ("/changes", {"billed": True}),
    ]


async def test_requests_run_concurrently_and_each_s_hooks_in_order() -> None:
    order: list[str] = []
    release = asyncio.Event()

    class Slow(gateway.Middleware):
        async def on_request(self, req: gateway.Request) -> None:
            if req.path == "/first":
                await release.wait()
            order.append(req.path)

        async def on_complete(self, done: gateway.Completed) -> None:
            order.append(f"done {done.request.path}")

    host = FakeHost()
    loop = asyncio.get_running_loop()
    d = _serve._Dispatcher(loop, host, {0: _serve._Registered(Slow())})
    d._deliver(
        [
            event("request", request=1, event_id=1, view=view(path="/first")),
            event(
                "complete",
                request=1,
                view=view(path="/first"),
                completed=completed_of(),
            ),
            event("request", request=2, event_id=2, view=view(path="/second")),
        ]
    )
    await asyncio.sleep(0.01)
    # The second request did not wait for the first; the first's completion did.
    assert order == ["/second"]
    release.set()
    await d.drained()
    assert order == ["/second", "/first", "done /first"]
