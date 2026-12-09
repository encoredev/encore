"""The HTTP client adapters of encore.clients, against real servers."""

from __future__ import annotations

import importlib
import os
import subprocess
import sys
import textwrap
import threading
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace
from typing import Any, cast

import pytest
from opentelemetry import trace

from encore import env

from runtime_config import runtime_config

ADAPTERS = ["httpx", "requests", "aiohttp", "niquests"]

PREFIX = "x-encore-meta-ctx-"


class Recorder:
    """Two servers, the app's service and a third party, recording requests."""

    def __init__(self) -> None:
        self.requests: list[tuple[str, str, dict[str, str]]] = []
        self.traceparents: list[str | None] = []
        self.tracestates: list[str | None] = []
        self.authorizations: list[str | None] = []
        self.digest_location: str | None = None
        recorder = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                server = "service" if self.server is recorder.service else "third-party"
                fields = {
                    k.lower()[len(PREFIX) :]: v
                    for k, v in self.headers.items()
                    if k.lower().startswith(PREFIX)
                }
                recorder.requests.append((server, self.path, fields))
                recorder.traceparents.append(self.headers.get("traceparent"))
                recorder.tracestates.append(self.headers.get("tracestate"))
                recorder.authorizations.append(self.headers.get("Authorization"))
                if self.path == "/orders/digest":
                    if not self.headers.get("Authorization", "").startswith("Digest "):
                        self.send_response(401)
                        self.send_header(
                            "WWW-Authenticate",
                            'Digest realm="test", nonce="n", qop="auth"',
                        )
                        self.end_headers()
                        return
                    if recorder.digest_location is not None:
                        self.send_response(302)
                        self.send_header("Location", recorder.digest_location)
                        self.end_headers()
                        return
                if server == "third-party" and self.path == "/return-to-app":
                    self.send_response(302)
                    self.send_header("Location", recorder.service_url + "/missing")
                    self.end_headers()
                    return
                if self.path == "/orders/missing":
                    self.send_response(404)
                    self.end_headers()
                    return
                if self.path.endswith(("/redirect", "/internal-redirect")):
                    location = (
                        f"{recorder.third_party_url}/landed"
                        if self.path.endswith("/redirect")
                        else "/orders/landed"
                    )
                    self.send_response(302)
                    self.send_header("Location", location)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"ok")

            def log_message(self, format: str, *args: object) -> None:
                pass

        self.service = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.third_party = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.service_url = f"http://127.0.0.1:{self.service.server_port}/orders"
        self.third_party_url = f"http://127.0.0.1:{self.third_party.server_port}"
        for server in (self.service, self.third_party):
            threading.Thread(target=server.serve_forever, daemon=True).start()

    def close(self) -> None:
        for server in (self.service, self.third_party):
            server.shutdown()
            server.server_close()


@pytest.fixture
def recorder() -> Iterator[Recorder]:
    r = Recorder()
    yield r
    r.close()


def run(script: str, recorder: Recorder | None = None) -> None:
    """Run ``script`` under a runtime whose ``orders`` is the recorder's service."""
    environ = os.environ.copy()
    environ.pop("ENCORE_TEST", None)
    environ.pop("ENCORE_EXEC", None)
    services = {"orders": recorder.service_url} if recorder else {}
    environ["ENCORE_RUNTIME_CONFIG"] = runtime_config(services=services)
    if recorder:
        environ["THIRD_PARTY"] = recorder.third_party_url
    result = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(script)],
        env=environ,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stdout + result.stderr


# Each adapter's calls, with the request's context holding the field `user`:
# a relative URL, the service with a forged field, a third party with one, and
# a redirect from the service to the third party.
CALLS = {
    "httpx": """
        with clients.sync_service_client("orders") as c:
            c.get("/items")
            c.get("/forged", headers=FORGED)
            c.get(f"{THIRD_PARTY}/elsewhere", headers=FORGED)
            c.get("/redirect", follow_redirects=True)

        async def main():
            async with clients.service_client("orders") as c:
                await c.get("/async")
        asyncio.run(main())
        """,
    "requests": """
        with clients.service_client("orders") as c:
            c.get("/items")
            c.get("/forged", headers=FORGED)
            c.get(f"{THIRD_PARTY}/elsewhere", headers=FORGED)
            c.get("/redirect")
            c.get("async")
        """,
    "niquests": """
        with clients.sync_service_client("orders") as c:
            c.get("/items")
            c.get("/forged", headers=FORGED)
            c.get(f"{THIRD_PARTY}/elsewhere", headers=FORGED)
            c.get("/redirect")

        async def main():
            async with clients.service_client("orders") as c:
                await c.get("/async")
        asyncio.run(main())
        """,
    "aiohttp": """
        async def main():
            async with clients.service_client("orders") as c:
                for url, headers in [
                    ("items", None),
                    ("forged", FORGED),
                    (f"{THIRD_PARTY}/elsewhere", FORGED),
                    ("redirect", None),
                    ("async", None),
                ]:
                    async with c.get(url, headers=headers) as response:
                        await response.read()
        asyncio.run(main())
        """,
}


@pytest.mark.parametrize("adapter", ADAPTERS)
def test_clients_send_request_context_only_to_services(
    adapter: str, recorder: Recorder
) -> None:
    run(
        textwrap.dedent(f"""
        import asyncio, os
        from opentelemetry import context
        from encore.internal import reqfields
        from encore.clients import {adapter} as clients

        THIRD_PARTY = os.environ["THIRD_PARTY"]
        FORGED = {{"{PREFIX}user": "forged", "{PREFIX}admin": "true"}}
        context.attach(reqfields.with_fields({{"user": "eyJpZCI6MX0"}}))
        """)
        + textwrap.dedent(CALLS[adapter]),
        recorder,
    )
    user = {"user": "eyJpZCI6MX0"}
    assert recorder.requests == [
        ("service", "/orders/items", user),
        # The context's fields, in place of those the request had.
        ("service", "/orders/forged", user),
        # A third party gets none, not even those set by hand.
        ("third-party", "/elsewhere", {}),
        ("service", "/orders/redirect", user),
        # Nor through a redirect, which copies the request's headers.
        ("third-party", "/landed", {}),
        ("service", "/orders/async", user),
    ]


@pytest.mark.parametrize("adapter", ADAPTERS)
def test_adapters_stand_in_for_encore_clients(adapter: str) -> None:
    run(f"""
        import encore.clients
        from encore.clients import {adapter} as clients

        for name in encore.clients.__all__:
            assert getattr(clients, name) is getattr(encore.clients, name), name
        assert set(encore.clients.__all__) <= set(clients.__all__)
        assert "service_client" in clients.__all__
        assert all(hasattr(clients, name) for name in clients.__all__)
        """)


def test_encore_clients_imports_no_http_client() -> None:
    run(f"""
        import sys
        import encore.clients

        loaded = {{{", ".join(repr(a) for a in ADAPTERS)}}} & set(sys.modules)
        assert not loaded, loaded
        """)


def test_requests_client_takes_the_sessions_settings(recorder: Recorder) -> None:
    run(
        """
        import requests
        from encore.clients import requests as clients

        c = clients.service_client(
            "orders", headers={"x-tenant": "a"}, params={"v": "1"}, verify=False, timeout=5
        )
        # Added to the defaults, which it keeps.
        assert c.headers["x-tenant"] == "a" and "User-Agent" in c.headers, c.headers
        assert c.params == {"v": "1"} and c.verify is False
        # Encore's adapter is still the session's.
        assert isinstance(c.get_adapter("http://x"), clients.Adapter)

        # Every request gets the timeout, unless it sets its own.
        sent = []
        real = requests.Session.request
        def spy(self, method, url, *args, **kwargs):
            sent.append(kwargs.get("timeout"))
            return real(self, method, url, *args, **kwargs)
        requests.Session.request = spy
        c.get("/items")
        c.get("/items", timeout=1)
        assert sent == [5, 1], sent

        for bad in ({"adapters": {}}, {"base_url": "x"}):
            try:
                clients.service_client("orders", **bad)
            except TypeError as exc:
                assert next(iter(bad)) in str(exc), exc
            else:
                raise AssertionError(f"{bad} was taken")
        """,
        recorder,
    )
    assert [path for _, path, _ in recorder.requests] == ["/orders/items?v=1"] * 2


def test_unknown_service_raises() -> None:
    run("""
        from encore.clients import httpx as clients

        try:
            clients.service_client("missing")
        except RuntimeError as exc:
            assert str(exc) == "encore: unknown service 'missing'"
        else:
            raise AssertionError("unknown service did not raise")
        """)


def test_service_origins() -> None:
    from encore.clients import _propagate

    _propagate.register("HTTP://Svc.Example:80/orders")
    _propagate.register("https://egress.example/billing")
    assert _propagate.is_service("http://svc.example/other-service/x")
    assert _propagate.is_service("http://svc.example:80/")
    assert _propagate.is_service("https://egress.example:443/x")
    assert not _propagate.is_service("https://svc.example/orders")
    assert not _propagate.is_service("http://svc.example:8080/orders")
    assert not _propagate.is_service("http://evil.example/orders")
    assert not _propagate.is_service("/orders")
    assert not _propagate.is_service("http://[::1")


def test_prepare_drops_every_field_header() -> None:
    from multidict import CIMultiDict
    from opentelemetry import context
    from requests.structures import CaseInsensitiveDict

    from encore.internal import reqfields
    from encore.clients import _propagate

    _propagate.register("http://svc.example/orders")
    token = context.attach(reqfields.with_fields({"user": "u"}))
    try:
        # A name repeated in a multidict, and one written as bytes in requests.
        multi = CIMultiDict(
            [
                ("X-Encore-Meta-Ctx-Admin", "1"),
                ("x-encore-meta-ctx-admin", "2"),
                ("Accept", "*/*"),
            ]
        )
        _propagate.prepare("http://elsewhere.example/", multi)
        assert list(multi.items()) == [("Accept", "*/*")]

        # requests types names as str, but takes bytes too.
        plain = CaseInsensitiveDict(
            cast(Any, {b"X-Encore-Meta-Ctx-Admin": b"1", "Accept": "*/*"})
        )
        _propagate.prepare("http://svc.example/orders/x", plain)
        assert dict(plain.lower_items()) == {
            "accept": "*/*",
            "x-encore-meta-ctx-user": "u",
        }
    finally:
        context.detach(token)


def test_prepare_replaces_a_stale_tracestate() -> None:
    from opentelemetry import context, trace
    from opentelemetry.trace import (
        NonRecordingSpan,
        SpanContext,
        TraceFlags,
        TraceState,
    )

    from encore.clients import _propagate

    _propagate.register("http://svc.example/orders")
    span = NonRecordingSpan(
        SpanContext(
            trace_id=0x0AF7651916CD43DD8448EB211C80319C,
            span_id=0xB7AD6B7169203331,
            is_remote=True,
            trace_flags=TraceFlags(TraceFlags.SAMPLED),
            trace_state=TraceState(),
        )
    )
    token = context.attach(trace.set_span_in_context(span))
    try:
        # Its traceparent is the span's, and the tracestate it carried, of
        # another trace, is gone: the span has none.
        headers = {"Tracestate": "encore=r"}
        _propagate.prepare("http://svc.example/orders/x", headers)
        assert headers == {
            "traceparent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
        }, headers

        # One with a traceparent of its own keeps both.
        own = {
            "traceparent": "00-" + "1" * 32 + "-" + "2" * 16 + "-01",
            "tracestate": "a=1",
        }
        kept = dict(own)
        _propagate.prepare("http://svc.example/orders/x", kept)
        assert kept == own
    finally:
        context.detach(token)


@pytest.mark.parametrize("redirect", [False, True])
@pytest.mark.parametrize("mounted", [False, True])
def test_requests_reused_prepared_request_uses_current_parent(
    redirect, mounted, recorder, backend, monkeypatch
) -> None:
    import requests

    from encore.clients import requests as service_requests

    monkeypatch.setattr(
        env,
        "runtime",
        lambda: SimpleNamespace(service_base_url=lambda _: recorder.service_url),
    )
    parents = [
        trace.SpanContext(
            51, 91, True, trace.TraceFlags(1), trace.TraceState([("a", "parent")])
        ),
        trace.SpanContext(52, 92, True, trace.TraceFlags(1)),
    ]
    explicit = f"00-{1:032x}-{2:016x}-01"
    if mounted:
        env.service("orders")
        session = requests.Session()
        session.mount("http://", service_requests.Adapter())
    else:
        session = service_requests.service_client("orders")
    with session:
        path = "internal-redirect" if redirect else "items"
        prepared = session.prepare_request(
            requests.Request("GET", f"{recorder.service_url}/{path}")
        )
        for parent in parents:
            with trace.use_span(trace.NonRecordingSpan(parent)):
                headers = prepared.headers
                response = session.send(prepared)
                assert prepared.headers is headers
                assert response.status_code == 200
                prepared = response.request
        prepared.headers.update({"TraceParent": explicit, "TraceState": "a=b"})
        with trace.use_span(trace.NonRecordingSpan(parents[0])):
            assert session.send(prepared).status_code == 200
        assert prepared.headers["tracestate"] == "a=b"

    spans = backend.spans()
    assert len(spans) == 2
    first, second = spans
    assert [first.parent_span_id, second.parent_span_id] == [
        f"{parent.span_id:016x}" for parent in parents
    ]
    assert first.attributes["http.response.status_code"] == (302 if redirect else 200)
    assert second.attributes["http.response.status_code"] == 200
    redirected = (
        [f"00-{parents[0].trace_id:032x}-{parents[0].span_id:016x}-01"]
        if redirect
        else []
    )
    assert recorder.traceparents == [
        f"00-{parents[0].trace_id:032x}-{first.span_id}-01",
        *redirected,
        f"00-{parents[1].trace_id:032x}-{second.span_id}-01",
        explicit,
    ]
    assert recorder.tracestates == ["a=parent"] * (1 + redirect) + [None, "a=b"]


@pytest.mark.parametrize("mounted", [False, True])
def test_requests_redirect_preserves_source_headers(
    mounted, recorder, monkeypatch
) -> None:
    import requests

    from encore.clients import requests as service_requests

    monkeypatch.setattr(
        env,
        "runtime",
        lambda: SimpleNamespace(service_base_url=lambda _: recorder.service_url),
    )
    parent = trace.SpanContext(51, 91, True, trace.TraceFlags(1))
    if mounted:
        env.service("orders")
        session = requests.Session()
        session.mount("http://", service_requests.Adapter())
    else:
        session = service_requests.service_client("orders")
    with session:
        session.trust_env = False
        prepared = session.prepare_request(
            requests.Request(
                "GET",
                f"{recorder.service_url}/internal-redirect",
                headers={"Authorization": "Bearer original"},
            )
        )
        headers = prepared.headers
        with trace.use_span(trace.NonRecordingSpan(parent)):
            assert session.send(prepared).status_code == 200
            headers["Authorization"] = "Bearer rotated"
            assert session.send(prepared).status_code == 200
        assert (
            recorder.authorizations == ["Bearer original"] * 2 + ["Bearer rotated"] * 2
        )
        assert prepared.headers is headers


async def test_aiohttp_middleware_traceparent_suppresses_sdk_span(
    recorder, backend, monkeypatch
) -> None:
    from encore.clients import aiohttp as service_aiohttp

    monkeypatch.setattr(
        env,
        "runtime",
        lambda: SimpleNamespace(service_base_url=lambda _: recorder.service_url),
    )
    explicit = f"00-{1:032x}-{2:016x}-01"

    async def set_traceparent(request, handler):
        request.headers["TraceParent"] = explicit
        return await handler(request)

    parent = trace.SpanContext(51, 91, True, trace.TraceFlags(1))
    with trace.use_span(trace.NonRecordingSpan(parent)):
        async with service_aiohttp.service_client(
            "orders", middlewares=(set_traceparent,)
        ) as client:
            async with client.get("items") as response:
                assert response.status == 200

    assert recorder.traceparents == [explicit]
    assert not backend.starts


@pytest.mark.parametrize("per_request", [False, True])
async def test_aiohttp_status_callback_can_read_before_span_ends(
    per_request, recorder, backend, monkeypatch
) -> None:
    from encore.clients import aiohttp as service_aiohttp

    monkeypatch.setattr(
        env,
        "runtime",
        lambda: SimpleNamespace(service_base_url=lambda _: recorder.service_url),
    )
    called = []

    async def check(response):
        called.append(await response.read())
        assert len(backend.starts) == 1
        assert not backend.ends

    parent = trace.SpanContext(51, 91, True, trace.TraceFlags(1))
    with trace.use_span(trace.NonRecordingSpan(parent)):
        async with service_aiohttp.service_client(
            "orders", raise_for_status=False if per_request else check
        ) as client:
            async with client.get(
                "items", raise_for_status=check if per_request else None
            ) as response:
                assert await response.read() == b"ok"

    assert called == [b"ok"]
    assert backend.only_span().attributes["http.response.status_code"] == 200


@pytest.mark.parametrize("adapter", ["httpx", "requests", "aiohttp", "niquests"])
async def test_manual_client_traces(adapter, recorder, backend, monkeypatch) -> None:
    module = importlib.import_module(f"encore.clients.{adapter}")
    monkeypatch.setattr(
        env,
        "runtime",
        lambda: SimpleNamespace(service_base_url=lambda _: recorder.service_url),
    )
    parent = trace.SpanContext(51, 91, True, trace.TraceFlags(1))
    parent_header = f"00-{parent.trace_id:032x}-{parent.span_id:016x}-01"
    with trace.use_span(trace.NonRecordingSpan(parent)):
        if adapter == "aiohttp":
            async with module.service_client("orders") as client:
                async with client.get("redirect") as response:
                    assert response.status == 200
        elif adapter == "niquests":
            with module.sync_service_client("orders") as client:
                assert client.get("items").status_code == 200
            async with module.service_client("orders") as client:
                assert (await client.get("async")).status_code == 200
        else:
            factory = (
                module.service_client
                if adapter == "requests"
                else module.sync_service_client
            )
            kwargs = {"follow_redirects": True} if adapter == "httpx" else {}
            with factory("orders", **kwargs) as client:
                assert client.get("redirect").status_code == 200

    if adapter == "niquests":
        assert not backend.starts
        assert recorder.traceparents == [parent_header, parent_header]
        return

    span = backend.only_span()
    assert span.kind == trace.SpanKind.CLIENT.value
    assert span.attributes == {
        "http.request.method": "GET",
        "http.response.status_code": 302,
    }
    child = f"00-{parent.trace_id:032x}-{span.span_id}-01"
    assert recorder.traceparents == [
        child,
        None if adapter == "aiohttp" else parent_header,
    ]


@pytest.mark.parametrize(
    "route", ["direct", "same-origin", "other-service", "external", "return"]
)
def test_requests_digest_span_reports_last_internal_response(
    route, recorder, backend, monkeypatch
) -> None:
    import requests
    import requests.adapters
    import requests.auth
    from opentelemetry import context

    from encore.internal import reqfields
    from encore.clients import requests as service_requests

    bases = {
        "orders": recorder.service_url,
        "catalog": recorder.third_party_url + "/catalog",
    }
    monkeypatch.setattr(
        env, "runtime", lambda: SimpleNamespace(service_base_url=bases.get)
    )
    if route == "same-origin":
        recorder.digest_location = "/orders/landed"
    elif route == "other-service":
        recorder.digest_location = env.service("catalog").url + "/landed"
    elif route == "external":
        recorder.digest_location = recorder.third_party_url + "/landed"
    elif route == "return":
        recorder.digest_location = recorder.third_party_url + "/return-to-app"

    parent = trace.SpanContext(
        51, 91, True, trace.TraceFlags(1), trace.TraceState([("a", "b")])
    )
    token = context.attach(reqfields.with_fields({"user": "alice"}))
    try:
        with service_requests.service_client("orders", trust_env=False) as session:
            if route in ("external", "return"):
                session.mount(recorder.third_party_url, requests.adapters.HTTPAdapter())
            with trace.use_span(trace.NonRecordingSpan(parent)):
                response = session.get(
                    recorder.service_url + "/digest",
                    auth=requests.auth.HTTPDigestAuth("u", "p"),
                )
                assert response.status_code == (404 if route == "return" else 200)
    finally:
        context.detach(token)

    span = backend.only_span()
    assert len(backend.starts) == 1
    assert span.parent_span_id == f"{parent.span_id:016x}"
    wire = f"00-{parent.trace_id:032x}-{span.span_id}-01"
    hops = {
        "direct": [],
        "same-origin": [wire],
        "other-service": [wire],
        "external": [None],
        "return": [None, wire],
    }
    fields = [
        {"user": "alice"} if header else {} for header in [wire, wire, *hops[route]]
    ]
    assert (
        recorder.traceparents,
        [req[2] for req in recorder.requests],
        span.attributes["http.response.status_code"],
    ) == (
        [wire, wire, *hops[route]],
        fields,
        {"external": 302, "return": 404}.get(route, 200),
    )
    assert (
        span.status_code
        == (
            trace.StatusCode.ERROR if route == "return" else trace.StatusCode.UNSET
        ).value
    )
    assert recorder.authorizations[0] is None
    assert recorder.authorizations[1].startswith("Digest ")
    assert recorder.tracestates == [
        "a=b" if header else None for header in [wire, wire, *hops[route]]
    ]
    if route in ("external", "return"):
        assert recorder.authorizations[2] is None


@pytest.mark.parametrize(
    "mode, redirect",
    [("unsampled", True), ("sampled", True), ("sampled", False), ("explicit", True)],
)
def test_requests_mounted_digest_does_not_forward_sdk_headers(
    mode, redirect, recorder, backend, monkeypatch
) -> None:
    import requests
    from opentelemetry import context

    from encore.internal import reqfields
    from encore.clients import requests as service_requests

    monkeypatch.setattr(
        env,
        "runtime",
        lambda: SimpleNamespace(service_base_url=lambda _: recorder.service_url),
    )
    env.service("orders")
    if redirect:
        recorder.digest_location = recorder.third_party_url + "/landed"
    parent = trace.SpanContext(
        51,
        91,
        True,
        trace.TraceFlags(int(mode != "unsampled")),
        trace.TraceState([("a", "b")]),
    )
    explicit = f"00-{1:032x}-{2:016x}-01"
    headers = (
        {"traceparent": explicit, "tracestate": "a=caller"}
        if mode == "explicit"
        else {}
    )
    token = context.attach(reqfields.with_fields({"user": "alice"}))
    try:
        with (
            requests.Session() as session,
            trace.use_span(trace.NonRecordingSpan(parent)),
        ):
            session.trust_env = False
            session.mount(recorder.service_url, service_requests.Adapter())
            response = session.get(
                recorder.service_url + "/digest",
                auth=requests.auth.HTTPDigestAuth("u", "p"),
                headers=headers,
            )
            assert response.status_code == 200
    finally:
        context.detach(token)

    if mode == "sampled":
        spans = backend.spans()
        assert len(backend.starts) == 2
        assert [span.attributes["http.response.status_code"] for span in spans] == [
            401,
            302 if redirect else 200,
        ]
        assert [span.parent_span_id for span in spans] == [f"{parent.span_id:016x}"] * 2
        internal_wire = [
            f"00-{parent.trace_id:032x}-{span.span_id}-01" for span in spans
        ]
    else:
        assert backend.starts == []
        internal_wire = [
            headers.get(
                "traceparent", f"00-{parent.trace_id:032x}-{parent.span_id:016x}-00"
            )
        ] * 2
    assert [hop[:2] for hop in recorder.requests] == [
        ("service", "/orders/digest"),
        ("service", "/orders/digest"),
        *([("third-party", "/landed")] if redirect else []),
    ]
    assert (
        recorder.traceparents,
        recorder.tracestates,
        [req[2] for req in recorder.requests],
    ) == (
        internal_wire + ([headers.get("traceparent")] if redirect else []),
        [headers.get("tracestate", "a=b")] * 2
        + ([headers.get("tracestate")] if redirect else []),
        [{"user": "alice"}, {"user": "alice"}] + ([{}] if redirect else []),
    )
    assert recorder.authorizations[1].startswith("Digest ")
    if redirect:
        assert recorder.authorizations[2] is None


def test_requests_direct_adapter_send_ends_digest_challenge_span(
    recorder, backend, monkeypatch
) -> None:
    import requests

    from encore.clients import requests as service_requests

    monkeypatch.setattr(
        env,
        "runtime",
        lambda: SimpleNamespace(service_base_url=lambda _: recorder.service_url),
    )
    env.service("orders")
    parent = trace.SpanContext(51, 91, True, trace.TraceFlags(1))
    prepared = requests.Request(
        "GET",
        recorder.service_url + "/digest",
        auth=requests.auth.HTTPDigestAuth("u", "p"),
    ).prepare()
    adapter = service_requests.Adapter()
    try:
        with (
            trace.use_span(trace.NonRecordingSpan(parent)),
            adapter.send(prepared) as response,
        ):
            assert (
                response.status_code == 401
            )  # Adapter.send does not dispatch auth hooks.
            assert len(backend.starts) == 1
            span = backend.only_span()
            assert span.attributes["http.response.status_code"] == 401
            assert span.status_code == trace.StatusCode.ERROR.value
    finally:
        adapter.close()
    assert len(recorder.requests) == 1
