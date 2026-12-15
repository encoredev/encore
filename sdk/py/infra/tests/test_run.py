"""``encore.run`` serving a real app, over real connections."""

from __future__ import annotations

import base64
import importlib.util
import json
import os
import re
import signal
import socket
import subprocess
import sys
import threading
import time
from collections.abc import Iterator
from pathlib import Path
from typing import Any, NamedTuple, Optional

import httpx
import pytest

import otlp_receiver
from runtime_config import runtime_config
from stop_signals import INTERRUPT, NEW_GROUP, STOP, StopEvent

APP = Path(__file__).with_name("server_app.py")
FASTAPI_APP = Path(__file__).with_name("server_fastapi_app.py")
TRACEPARENT = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"


# h2 is the dev group's on Python 3.10 and later only: its last release for 3.9
# has known vulnerabilities. httpx needs it for HTTP/2 too.
needs_h2 = pytest.mark.skipif(
    importlib.util.find_spec("h2") is None, reason="needs h2, on Python 3.10+"
)


def _h2c() -> httpx.Client:
    """A client that speaks HTTP/2 from the start (h2c), as gRPC's clients do."""
    return httpx.Client(http1=False, http2=True, timeout=30)


class _H2Stream(NamedTuple):
    headers: dict[bytes, bytes]
    body: bytes
    trailers: list[tuple[bytes, bytes]]
    reset: bool


def _h2c_stream(
    server: Server,
    path: str,
    *,
    method: bytes = b"GET",
    headers: tuple[tuple[bytes, bytes], ...] = (),
    body: bytes = b"",
) -> _H2Stream:
    """Send a request over h2c and read the response frame by frame.

    httpx shows neither a response's trailers nor whether its stream was
    reset or ended.
    """
    import h2.config
    import h2.connection
    import h2.events

    conn = h2.connection.H2Connection(h2.config.H2Configuration(client_side=True))
    conn.initiate_connection()
    conn.send_headers(
        1,
        [
            (b":method", method),
            (b":scheme", b"http"),
            (b":authority", f"127.0.0.1:{server.port}".encode()),
            (b":path", path.encode()),
            *headers,
        ],
        end_stream=not body,
    )
    if body:
        conn.send_data(1, body, end_stream=True)
    response_headers, response_body, trailers = {}, b"", []
    with socket.create_connection(server.address, timeout=30) as sock:
        while True:
            sock.sendall(conn.data_to_send())
            data = sock.recv(65536)
            assert data, "the connection closed before the stream ended"
            for event in conn.receive_data(data):
                if isinstance(event, h2.events.ResponseReceived):
                    response_headers = dict(event.headers)
                elif isinstance(event, h2.events.DataReceived):
                    response_body += event.data
                    conn.acknowledge_received_data(
                        event.flow_controlled_length, event.stream_id
                    )
                elif isinstance(event, h2.events.TrailersReceived):
                    trailers += event.headers
                elif isinstance(event, (h2.events.StreamEnded, h2.events.StreamReset)):
                    reset = isinstance(event, h2.events.StreamReset)
                    return _H2Stream(response_headers, response_body, trailers, reset)


class Server:
    """``server_app.py`` running under ``encore.run``."""

    def __init__(
        self, app: Path = APP, config: Optional[str] = None, **env: str
    ) -> None:
        environ = os.environ.copy()
        environ.pop("ENCORE_TEST", None)
        environ.pop("ENCORE_EXEC", None)
        environ["ENCORE_RUNTIME_CONFIG"] = config or runtime_config()
        environ.update(env)
        self.proc = subprocess.Popen(
            [sys.executable, str(app)],
            env=environ,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            creationflags=NEW_GROUP,
        )
        self.lines: list[str] = []
        self._ready = threading.Event()
        self.port: Optional[int] = None
        threading.Thread(target=self._read, daemon=True).start()
        if not self._ready.wait(30):
            self.stop()
            raise AssertionError("the server did not start:\n" + self.output())

    def _read(self) -> None:
        assert self.proc.stdout is not None
        for line in self.proc.stdout:
            self.lines.append(line.rstrip("\n"))
            match = re.search(r"serving on http://[^:]+:(\d+)", line)
            if match:
                self.port = int(match.group(1))
                self._ready.set()
        self._ready.set()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    @property
    def address(self) -> tuple[str, int]:
        assert self.port is not None
        return "127.0.0.1", self.port

    def output(self) -> str:
        return "\n".join(self.lines)

    def events(self) -> list[dict[str, Any]]:
        return [
            json.loads(line[6:]) for line in self.lines if line.startswith("event:")
        ]

    def wait_for_event(self, timeout: float = 10, **fields: Any) -> None:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if any(
                all(e.get(k) == v for k, v in fields.items()) for e in self.events()
            ):
                return
            time.sleep(0.02)
        raise AssertionError(f"no event {fields}:\n" + self.output())

    def stop(self, sig: int = STOP, timeout: float = 30) -> int:
        if self.proc.poll() is None:
            self.proc.send_signal(sig)
        return self.proc.wait(timeout)


@pytest.fixture
def server() -> Iterator[Server]:
    s = Server()
    yield s
    s.stop()


def field(value: Any) -> str:
    raw = json.dumps(value).encode()
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode()


def test_a_request_s_scope(server: Server) -> None:
    response = httpx.get(
        f"{server.url}/echo?a=1&b=%20",
        headers={"x-encore-meta-ctx-user": field("u1"), "X-Custom": "Yes"},
    )
    assert response.status_code == 200
    seen = response.json()
    assert seen["method"] == "GET"
    assert seen["path"] == "/echo"
    assert seen["query"] == "a=1&b=%20"
    assert seen["version"] == "1.1"
    # Trailers are HTTP/2's only.
    assert seen["extensions"] is None
    assert seen["headers"]["x-custom"] == "Yes"
    assert seen["headers"]["host"] == f"127.0.0.1:{server.port}"
    assert seen["client"][0] == "127.0.0.1"
    assert seen["server"] == ["127.0.0.1", server.port]
    # The worker's lifespan state, and the request's fields.
    assert seen["state"] == {"started": True}
    assert seen["own_loop"] is True
    assert seen["user"] == "u1"
    assert seen["length"] == 0


def test_paths_are_decoded_and_raw_paths_kept(server: Server) -> None:
    with socket.create_connection(server.address) as sock:
        sock.sendall(
            b"GET /echo%2Fx/%C3%A9?q HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n"
        )
        data = b""
        while chunk := sock.recv(65536):
            data += chunk
    assert data.startswith(b"HTTP/1.1 404")  # the app routes by the decoded path
    response = httpx.get(f"{server.url}/echo")
    assert response.json()["raw_path"] == "/echo"


def test_request_bodies_small_and_streamed(server: Server) -> None:
    for size in [0, 10, 64 * 1024, 64 * 1024 + 1, 3_000_000]:
        response = httpx.post(f"{server.url}/echo", content=b"x" * size)
        assert response.json()["length"] == size, size

    def chunks() -> Iterator[bytes]:
        for _ in range(50):
            yield b"y" * 10_000

    # Chunked: no length is declared, so the body streams.
    response = httpx.post(f"{server.url}/echo", content=chunks())
    assert response.json()["length"] == 500_000


def test_streamed_body_reaches_the_app_before_the_next_chunk(server: Server) -> None:
    def chunks() -> Iterator[bytes]:
        yield b"hello"
        # A receiver waiting to fill a batch would deadlock with this sender.
        server.wait_for_event(first_chunk=True)
        for i in range(256):
            yield bytes([i]) * 1024

    response = httpx.post(f"{server.url}/echo-stream", content=chunks())
    assert response.content == b"hello" + b"".join(
        bytes([i]) * 1024 for i in range(256)
    )


@needs_h2
def test_http2_streamed_body_keeps_byte_order(server: Server) -> None:
    chunks = [bytes([i]) * 1024 for i in range(256)]
    with _h2c() as client:
        response = client.post(f"{server.url}/echo-stream", content=iter(chunks))
    assert response.http_version == "HTTP/2"
    assert response.content == b"".join(chunks)


def test_a_long_response_streams_through_backpressure(server: Server) -> None:
    n = 200
    with httpx.stream("GET", f"{server.url}/stream?n={n}") as response:
        assert response.status_code == 200
        received = b""
        for chunk in response.iter_bytes():
            received += chunk
            if len(received) < 65536 * 4:
                # A slow reader: the app waits for room for its chunks.
                time.sleep(0.01)
    assert len(received) == n * 65536
    assert received[:8] == b"00000000"
    assert received[-65536 : -65536 + 8] == b"%08d" % (n - 1)


@pytest.mark.parametrize("flags", ["00", "01"])
def test_failures_are_answered(server: Server, flags: str) -> None:
    # Unsampled requests still log the exception and fail the response.
    raised = httpx.get(
        f"{server.url}/raise", headers={"traceparent": TRACEPARENT[:-2] + flags}
    )
    assert raised.status_code == 500
    assert raised.text == "Internal Server Error"
    assert httpx.get(f"{server.url}/nothing").status_code == 500
    started = httpx.get(f"{server.url}/started-only")
    assert (started.status_code, started.content) == (204, b"")
    assert "unhandled exception in ASGI application" in server.output()
    assert "RuntimeError: boom" in server.output()
    # The server goes on.
    assert httpx.get(f"{server.url}/echo").status_code == 200


def test_headers_as_lists_and_bodies_as_bytes_likes(server: Server) -> None:
    response = httpx.get(f"{server.url}/lists")
    assert response.headers["x-list"] == "yes"
    assert response.content == b"listed"


def test_a_second_interrupt_abandons_requests_in_flight() -> None:
    server = Server()
    thread = threading.Thread(
        target=lambda: pytest.raises(
            httpx.HTTPError, httpx.get, f"{server.url}/slow?s=30"
        )
    )
    thread.start()
    server.wait_for_event(slow="start")
    started = time.monotonic()
    server.proc.send_signal(INTERRUPT)
    time.sleep(1.3)
    server.stop(INTERRUPT, timeout=10)
    thread.join()
    assert time.monotonic() - started < 10
    assert "shutting down with 1 unfinished requests" in server.output()


def raw(
    server: Server, request: bytes, *, then: Optional[bytes] = None, delay: float = 0
) -> bytes:
    """Send ``request`` (and ``then``, after ``delay``), and read until the server closes."""
    with socket.create_connection(server.address) as sock:
        sock.sendall(request)
        if then is not None:
            time.sleep(delay)
            sock.sendall(then)
        sock.settimeout(10)
        data = b""
        try:
            while chunk := sock.recv(65536):
                data += chunk
        except (ConnectionResetError, socket.timeout):
            pass
        return data


def test_a_body_sent_whole_before_the_app_is_done_is_no_disconnect(
    server: Server,
) -> None:
    response = httpx.get(f"{server.url}/sized")
    assert response.content == b"hello"
    server.wait_for_event(sized="done")


def test_a_client_leaving_a_stream_is_noticed(server: Server) -> None:
    with httpx.stream("GET", f"{server.url}/forever") as response:
        for _ in response.iter_bytes():
            break
    # Its next sends raise, and a listener for the disconnect hears it.
    server.wait_for_event(forever="send raised", error="ConnectionResetError")
    server.wait_for_event(forever="listener", message="http.disconnect")


def test_a_body_cut_off_is_a_disconnect(server: Server) -> None:
    with socket.create_connection(server.address) as sock:
        sock.sendall(
            b"POST /upload HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n"
            b"5\r\nhello\r\n"
        )
        time.sleep(0.3)
    server.wait_for_event(upload="disconnect", total=5)
    assert not [e for e in server.events() if e.get("upload") == "complete"]


def test_a_response_cut_off_does_not_end_as_whole(server: Server) -> None:
    for query in [b"", b"?full"]:
        request = b"GET /cutoff" + query + b" HTTP/1.1\r\nHost: t\r\n\r\n"
        with socket.create_connection(server.address) as sock:
            sock.sendall(request)
            if query:
                # Read nothing until the app gave up on the full buffer.
                server.wait_for_event(cutoff="gave up")
            sock.settimeout(10)
            data = b""
            try:
                while chunk := sock.recv(65536):
                    data += chunk
            except (ConnectionResetError, socket.timeout):
                pass
        # Never a whole response: the connection closes before the last
        # chunk, or, with nothing yet sent, before any of it.
        assert not data.endswith(b"0\r\n\r\n"), query
        if query:
            assert data.startswith(b"HTTP/1.1 200"), data[:100]
            assert b"partial" in data


def test_a_receive_cancelled_loses_nothing(server: Server) -> None:
    data = raw(
        server,
        b"POST /cancel-receive HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n"
        b"Connection: close\r\n\r\n",
        then=b"5\r\nhello\r\n0\r\n\r\n",
        delay=0.5,
    )
    server.wait_for_event(cancel="timed out")
    assert data.startswith(b"HTTP/1.1 200")
    assert data.endswith(b"5")


@needs_h2
def test_http2_cookies_are_joined(server: Server) -> None:
    with _h2c() as client:
        response = client.get(
            f"{server.url}/echo", headers=[("cookie", "a=1"), ("cookie", "b=2")]
        )
    assert response.http_version == "HTTP/2"
    seen = response.json()
    assert seen["version"] == "2"
    assert seen["cookies"] == ["a=1; b=2"]


def test_a_signal_delivered_twice_is_one_stop() -> None:
    # A process group's SIGTERM, and the one a wrapper such as `uv run`
    # forwards, arrive at once: still a graceful stop.
    server = Server()
    result: dict[str, Any] = {}
    thread = threading.Thread(
        target=lambda: result.update(
            status=httpx.get(f"{server.url}/slow?s=1", timeout=10).status_code
        )
    )
    thread.start()
    server.wait_for_event(slow="start")
    server.proc.send_signal(STOP)
    server.proc.send_signal(STOP)
    assert server.proc.wait(30) == 0, server.output()
    thread.join()
    assert result == {"status": 200}
    assert "unfinished" not in server.output()
    assert "never retrieved" not in server.output()


def test_a_second_interrupt_ends_a_hung_lifespan_shutdown() -> None:
    server = Server(HANG_SHUTDOWN="1")
    started = time.monotonic()
    server.proc.send_signal(INTERRUPT)
    time.sleep(1.3)
    server.stop(INTERRUPT, timeout=10)
    assert time.monotonic() - started < 10
    assert "application shutdown did not finish in time" in server.output()


def test_a_client_going_away_is_a_disconnect(server: Server) -> None:
    with socket.create_connection(server.address) as sock:
        sock.sendall(b"GET /disconnect HTTP/1.1\r\nHost: t\r\n\r\n")
        time.sleep(0.2)
    server.wait_for_event(disconnect="http.disconnect")


def test_only_sampled_requests_format_span_exceptions(server: Server) -> None:
    for flags, sampled in (("00", False), ("01", True)):
        response = httpx.get(
            f"{server.url}/handled",
            headers={
                "traceparent": TRACEPARENT[:-2] + flags,
                "x-encore-meta-ctx-tenant": field("acme"),
            },
        )
        assert response.json() == {
            "formatted": sampled,
            "trace_id": "0af7651916cd43dd8448eb211c80319c",
            "tenant": "acme",
        }


def test_requests_continue_their_trace(server: Server) -> None:
    seen = httpx.get(f"{server.url}/echo", headers={"traceparent": TRACEPARENT}).json()
    assert seen["trace_id"] == "0af7651916cd43dd8448eb211c80319c"
    assert seen["recording"] is True
    other = httpx.get(f"{server.url}/echo").json()
    assert other["trace_id"] != seen["trace_id"]


@needs_h2
def test_http2_with_prior_knowledge(server: Server) -> None:
    with _h2c() as client:
        response = client.get(f"{server.url}/echo")
    assert response.http_version == "HTTP/2"
    seen = response.json()
    assert seen["version"] == "2"
    assert seen["extensions"] == {"http.response.trailers": {}}
    assert seen["headers"]["host"] == f"127.0.0.1:{server.port}"


@needs_h2
def test_http2_responses_end_in_trailers(server: Server) -> None:
    # The body, then the trailers the two messages sent, together.
    stream = _h2c_stream(server, "/trailers")
    assert stream.headers[b":status"] == b"200"
    assert stream.body == b"body"
    assert stream.trailers == [(b"x-one", b"yes"), (b"x-two", b"yes")]
    assert not stream.reset
    # Trailers the app said would come, and never sent, with or without a
    # body: the stream is reset, not ended as if whole.
    assert _h2c_stream(server, "/trailers?abandon").reset
    assert _h2c_stream(server, "/trailers?no-body").reset


def test_shutdown_lets_requests_in_flight_finish() -> None:
    server = Server()
    result: dict[str, Any] = {}

    def slow() -> None:
        try:
            response = httpx.get(f"{server.url}/slow?s=1", timeout=10)
            result["status"] = response.status_code
        except Exception as error:  # noqa: BLE001
            result["error"] = error

    thread = threading.Thread(target=slow)
    thread.start()
    server.wait_for_event(slow="start")
    code = server.stop()
    thread.join()
    assert result == {"status": 200}, server.output()
    assert code == 0, server.output()
    events = server.events()
    assert events.index({"slow": "end"}) < events.index({"lifespan": "shutdown"})
    # New connections are refused once shutdown began.
    with pytest.raises(httpx.ConnectError):
        httpx.get(f"{server.url}/echo")


@pytest.mark.skipif(sys.platform != "win32", reason="Encore's stop event is Windows'")
def test_a_stop_request_shuts_down_as_a_stop_signal_does() -> None:
    event = StopEvent()
    try:
        server = Server(ENCORE_STOP_EVENT=event.name)
        assert event.listened(10), server.output()
        result: dict[str, Any] = {}

        def slow() -> None:
            response = httpx.get(f"{server.url}/slow?s=1", timeout=10)
            result["status"] = response.status_code

        thread = threading.Thread(target=slow)
        thread.start()
        server.wait_for_event(slow="start")
        # As Encore asks a process waiting for it: no Ctrl-Break.
        event.request()
        code = server.proc.wait(30)
        thread.join()
    finally:
        event.close()
    assert result == {"status": 200}, server.output()
    assert code == 0, server.output()
    events = server.events()
    assert events.index({"slow": "end"}) < events.index({"lifespan": "shutdown"})


def test_a_failed_startup_exits() -> None:
    environ = os.environ.copy()
    environ.pop("ENCORE_TEST", None)
    environ["ENCORE_RUNTIME_CONFIG"] = runtime_config()
    environ["FAIL_STARTUP"] = "1"
    out = subprocess.run(
        [sys.executable, str(APP)],
        env=environ,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert out.returncode == 1
    assert "no database" in out.stdout + out.stderr
    assert "serving on" not in out.stdout


def test_a_slow_body_holds_no_concurrency_slot() -> None:
    server = Server(MAX_CONCURRENCY="1")
    try:
        with socket.create_connection(server.address) as slow:
            # A body declared, and not sent.
            slow.sendall(
                b"POST /echo HTTP/1.1\r\nHost: t\r\nContent-Length: 10\r\n\r\nhalf"
            )
            time.sleep(0.2)
            assert httpx.get(f"{server.url}/echo", timeout=5).status_code == 200
    finally:
        server.stop()


def test_max_concurrency_queues_requests() -> None:
    server = Server(MAX_CONCURRENCY="1")
    try:
        threads = [
            threading.Thread(
                target=lambda: httpx.get(f"{server.url}/slow?s=0.3", timeout=10)
            )
            for _ in range(2)
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        slow = [e["slow"] for e in server.events() if "slow" in e]
        assert slow == ["start", "end", "start", "end"]
    finally:
        server.stop()


def test_threads_share_requests_on_free_threaded_python() -> None:
    if getattr(sys, "_is_gil_enabled", lambda: True)():
        pytest.skip("needs free-threaded Python with the GIL disabled")
    server = Server(THREADS="4")
    try:
        with httpx.Client() as client:
            seen = [client.get(f"{server.url}/echo").json() for _ in range(8)]
        # Each request on a loop whose lifespan made its state.
        assert all(s["own_loop"] for s in seen)
        assert len({s["thread"] for s in seen}) > 1
    finally:
        assert server.stop() == 0, server.output()
    assert [e for e in server.events() if e.get("lifespan")] == [
        {"lifespan": "shutdown"}
    ] * 4


def test_more_than_one_thread_needs_free_threading() -> None:
    if not getattr(sys, "_is_gil_enabled", lambda: True)():
        pytest.skip("free-threaded Python allows threads")
    import encore

    async def app(scope: Any, receive: Any, send: Any) -> None:
        pass

    with pytest.raises(ValueError, match="free-threaded"):
        encore.run(app, threads=2)


class Traced:
    """A server exporting its telemetry to a receiver: its spans, once stopped."""

    def __init__(
        self,
        app: Path = APP,
        *,
        redact_item_id: bool = False,
        orders_schema: bool = False,
        **env: str,
    ) -> None:
        self.receiver = otlp_receiver.Receiver()
        self.server = Server(
            app,
            config=otlp_receiver.runtime_config(
                self.receiver.endpoint,
                redact_item_id=redact_item_id,
                orders_schema=orders_schema,
            ),
            **env,
        )

    def spans(self) -> list[dict]:
        assert self.server.stop() == 0, self.server.output()
        self.receiver.close()
        return [
            s for r in self.receiver.requests for s in otlp_receiver.span_details(r)
        ]


@pytest.mark.parametrize("providers", ["pristine", "external", "encore"])
def test_the_server_records_each_request_s_span(providers: str) -> None:
    traced = Traced(GLOBAL_PROVIDERS=providers)
    url = traced.server.url
    response = httpx.get(
        f"{url}/echo",
        headers={
            "traceparent": TRACEPARENT,
            "x-encore-meta-ctx-tenant": field("acme"),
            "user-agent": "tests/1",
        },
    )
    assert response.json()["headers"]["user-agent"] == "tests/1"
    httpx.get(f"{url}/raise")
    spans = traced.spans()

    servers = [s for s in spans if s["kind"] == 2]
    assert len(servers) == 2, spans
    assert {s["scope"] for s in servers} == {"encore.sdk"}
    echo, raised = sorted(
        servers, key=lambda s: s["attributes"]["http.response.status_code"]
    )
    assert all("url.path" not in span["attributes"] for span in servers)
    assert echo["kind"] == 2  # SERVER
    assert echo["name"] == "GET"
    assert echo["trace_id"] == "0af7651916cd43dd8448eb211c80319c"
    assert echo["parent_span_id"] == "b7ad6b7169203331"
    attrs = echo["attributes"]
    assert attrs["http.request.method"] == "GET"
    assert attrs["http.response.status_code"] == 200
    assert attrs["url.scheme"] == "http"
    assert attrs["network.protocol.version"] == "1.1"
    assert "user_agent.original" not in attrs
    assert attrs["server.address"] == "127.0.0.1"
    assert attrs["client.address"] == "127.0.0.1"
    # What the app did to the current span, and the field declared with record.
    assert attrs["app.custom"] == "yes"
    assert attrs["encore.ctx.tenant"] == '"acme"'
    assert echo["status"] == 0
    # The app's own span is the request span's child.
    (work,) = [s for s in spans if s["name"] == "work"]
    assert work["parent_span_id"] == echo["span_id"]
    assert work["trace_id"] == echo["trace_id"]
    (logged,) = [
        json.loads(line)
        for line in traced.server.lines
        if line.startswith("{") and json.loads(line).get("message") == "work done"
    ]
    assert logged["trace_id"] == work["trace_id"]
    assert logged["span_id"] == work["span_id"]

    assert raised["attributes"]["http.response.status_code"] == 500
    assert raised["attributes"]["error.type"] == "RuntimeError"
    assert raised["status"] == 2  # ERROR
    assert raised["events"] == ["exception"]


@pytest.mark.skipif(sys.version_info < (3, 10), reason="FastAPI needs Python 3.10")
def test_a_fastapi_request_has_one_server_span() -> None:
    traced = Traced(FASTAPI_APP, redact_item_id=True)
    assert httpx.get(
        f"{traced.server.url}/items/7?token=private&view=short"
    ).json() == {"id": 7}
    spans = traced.spans()
    servers = [s for s in spans if s["kind"] == 2]
    assert len(servers) == 1, spans
    assert servers[0]["scope"] == "encore.sdk"
    assert servers[0]["name"] == "GET /items/{item_id}"
    assert servers[0]["attributes"]["http.route"] == "/items/{item_id}"
    assert servers[0]["attributes"]["url.path"] == "/items/REDACTED"
    assert servers[0]["attributes"]["user_agent.original"] == "[REDACTED]"
    assert servers[0]["attributes"]["url.query"] == "token=REDACTED&view=short"
    assert not [s for s in spans if s["scope"] == "fastapi"], spans


@pytest.mark.skipif(sys.version_info < (3, 10), reason="FastAPI needs Python 3.10")
@pytest.mark.parametrize("server_spans", ["native", "middleware"])
@pytest.mark.parametrize("schema", [False, True], ids=["no-schema", "schema"])
def test_fastapi_order_span_route(server_spans: str, schema: bool) -> None:
    traced = Traced(FASTAPI_APP, orders_schema=schema, SERVER_SPANS=server_spans)
    try:
        response = httpx.get(
            f"{traced.server.url}/orders/synthetic?token=synthetic-token",
            headers={"user-agent": "synthetic-agent"},
            timeout=5,
        )
    finally:
        spans = traced.spans()
    assert response.status_code == 200
    assert response.json() == {"id": "synthetic"}
    (span,) = [s for s in spans if s["kind"] == 2]
    print(f"{server_spans} {schema=}: {span['name']}")
    assert span["scope"] == "encore.sdk"
    route = "/orders/{schema_id}" if schema else None
    assert span["name"] == (f"GET {route}" if route else "GET")
    attrs = span["attributes"]
    assert attrs.get("http.route") == route
    assert attrs.get("url.path") == ("/orders/REDACTED" if schema else None)
    assert attrs.get("url.query") == ("token=REDACTED" if schema else None)
    assert attrs.get("user_agent.original") == ("[REDACTED]" if schema else None)


@pytest.mark.parametrize("server_spans", ["native", "middleware"])
@pytest.mark.parametrize("schema", [False, True], ids=["no-schema", "schema"])
@pytest.mark.parametrize(
    "protocol,method,path,deployed_route",
    [
        pytest.param(
            "http", "GET", "/orders/synthetic", "/orders/{schema_id}", id="http"
        ),
        pytest.param("graphql", "POST", "/graphql", "/graphql", id="graphql"),
        pytest.param(
            "grpc",
            "POST",
            "/orders.Orders/Get",
            "/orders.Orders/Get",
            marks=needs_h2,
            id="grpc",
        ),
    ],
)
def test_protocol_server_spans(
    server_spans: str,
    schema: bool,
    protocol: str,
    method: str,
    path: str,
    deployed_route: str,
) -> None:
    traced = Traced(orders_schema=schema, SERVER_SPANS=server_spans)
    server = traced.server
    try:
        if protocol == "grpc":
            stream = _h2c_stream(
                server,
                path,
                method=b"POST",
                headers=(
                    (b"content-type", b"application/grpc"),
                    (b"te", b"trailers"),
                    (b"user-agent", b"synthetic-agent"),
                ),
                body=b"\x00\x00\x00\x00\x0b\x0a\x09synthetic",
            )
            assert not stream.reset
            assert stream.headers[b":status"] == b"200"
            assert stream.headers[b"content-type"] == b"application/grpc"
            assert b"grpc-status" not in stream.headers
            assert stream.body == b"\x00\x00\x00\x00\x12\x0a\x09synthetic\x12\x05ready"
            assert stream.trailers == [(b"grpc-status", b"0")]
        else:
            response = httpx.request(
                method,
                f"{server.url}{path}",
                headers={"user-agent": "synthetic-agent"},
                json={
                    "query": "query GetOrder { order { id } }",
                    "operationName": "GetOrder",
                }
                if protocol == "graphql"
                else None,
                timeout=5,
            )
            assert response.status_code == 200
            assert response.http_version == "HTTP/1.1"
            if protocol == "graphql":
                assert (
                    response.headers["content-type"]
                    == "application/graphql-response+json"
                )
                assert response.json() == {"data": {"order": {"id": "synthetic"}}}
            else:
                assert response.headers["content-type"] == "application/json"
                assert response.json() == {"id": "synthetic"}
    finally:
        spans = traced.spans()

    (span,) = [s for s in spans if s["kind"] == 2]  # SERVER
    attrs = span["attributes"]
    print(f"{server_spans} {protocol} {schema=}: {span['name']!r} {attrs}")
    assert span["scope"] == "encore.sdk"
    assert span["name"] == (f"{method} {deployed_route}" if schema else method)
    assert attrs["http.request.method"] == method
    assert attrs["http.response.status_code"] == 200
    assert attrs["url.scheme"] == "http"
    assert attrs["network.protocol.version"] == ("2" if protocol == "grpc" else "1.1")
    assert attrs["server.address"] == attrs["client.address"] == "127.0.0.1"
    assert attrs["server.port"] == server.port
    assert "url.query" not in attrs
    if schema:
        assert attrs["http.route"] == deployed_route
        assert attrs["url.path"] == ("/orders/REDACTED" if protocol == "http" else path)
        assert attrs["user_agent.original"] == (
            "[REDACTED]" if protocol == "http" else "synthetic-agent"
        )
    else:
        assert {"http.route", "url.path", "user_agent.original"}.isdisjoint(attrs)
    # These SDK spans record HTTP metadata, not the application protocol.
    assert "encore.request.protocol" not in attrs
    protocol_prefixes = (
        "rpc.",
        "graphql.",
        "grpc.",
        "encore.rpc.",
        "encore.graphql.",
        "encore.grpc.",
    )
    assert not [key for key in attrs if key.startswith(protocol_prefixes)]


@pytest.mark.skipif(sys.version_info < (3, 10), reason="FastAPI needs Python 3.10")
def test_without_server_spans_the_request_s_span_is_fastapi_s() -> None:
    traced = Traced(FASTAPI_APP, redact_item_id=True, SERVER_SPANS="0")
    assert httpx.get(f"{traced.server.url}/items/7").json() == {"id": 7}
    spans = traced.spans()
    servers = [s for s in spans if s["kind"] == 2]
    assert len(servers) == 1, spans
    assert servers[0]["scope"] == "fastapi"
    # Third-party spans bypass Encore's request metadata redaction.
    assert servers[0]["attributes"]["url.path"] == "/items/7"
    assert all(s["scope"] != "encore.sdk" for s in servers)


def test_run_without_an_app_runs_until_stopped() -> None:
    environ = os.environ.copy()
    environ.pop("ENCORE_TEST", None)
    environ["ENCORE_RUNTIME_CONFIG"] = runtime_config()
    proc = subprocess.Popen(
        [
            sys.executable,
            "-c",
            "import encore\nprint('ready', flush=True)\nencore.run()",
        ],
        env=environ,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        creationflags=NEW_GROUP,
    )
    try:
        assert proc.stdout is not None
        for line in proc.stdout:
            if line.strip() == "ready":
                break
        time.sleep(0.3)
        assert proc.poll() is None, "run() returned without a signal"
        proc.send_signal(STOP)
        assert proc.wait(20) == 0, proc.stdout.read()
    finally:
        proc.kill()


def test_the_port_refuses_connections_until_the_app_started() -> None:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    environ = os.environ.copy()
    environ.pop("ENCORE_TEST", None)
    environ["ENCORE_RUNTIME_CONFIG"] = runtime_config()
    # Windows tries a refused connection again for some 2 s before it says
    # it was refused: the app starts only once it has.
    refusal = 5.0 if sys.platform == "win32" else 1.0
    environ.update(SLOW_STARTUP=str(refusal + 0.5), LISTEN_PORT=str(port))
    proc = subprocess.Popen(
        [sys.executable, str(APP)],
        env=environ,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    try:
        assert proc.stdout is not None
        for line in proc.stdout:
            if "startup" in line:
                break
        # Starting: the address is bound, and not listened on.
        with pytest.raises(ConnectionRefusedError):
            socket.create_connection(("127.0.0.1", port), timeout=refusal).close()
        for line in proc.stdout:
            if "serving on" in line:
                break
        assert httpx.get(f"http://127.0.0.1:{port}/echo").status_code == 200
    finally:
        proc.send_signal(signal.SIGTERM)
        proc.wait(20)


def test_shutdown_tells_requests_waiting_for_a_disconnect() -> None:
    server = Server()
    thread = threading.Thread(
        target=lambda: httpx.get(f"{server.url}/disconnect", timeout=10)
    )
    thread.start()
    time.sleep(0.3)
    started = time.monotonic()
    server.proc.send_signal(STOP)
    server.wait_for_event(disconnect="http.disconnect")
    assert server.proc.wait(20) == 0, server.output()
    thread.join()
    # Well before Encore's shutdown deadline.
    assert time.monotonic() - started < 5


def test_a_small_body_sent_too_slowly_is_answered_408() -> None:
    server = Server(READ_TIMEOUT="0.5")
    try:
        started = time.monotonic()
        data = raw(
            server,
            b"POST /upload HTTP/1.1\r\nHost: t\r\nContent-Length: 10\r\n\r\nhalf",
        )
        assert data.startswith(b"HTTP/1.1 408"), data[:100]
        assert time.monotonic() - started < 5
        # The app never saw it.
        assert not [e for e in server.events() if "upload" in e]
        assert httpx.get(f"{server.url}/echo").status_code == 200
    finally:
        server.stop()


def test_a_streamed_body_that_stalls_reads_as_a_disconnect() -> None:
    server = Server(READ_TIMEOUT="0.5")
    try:
        with socket.create_connection(server.address) as sock:
            # More than is read before the request is handed over: it streams.
            sock.sendall(
                b"POST /upload HTTP/1.1\r\nHost: t\r\nContent-Length: 100000\r\n\r\n"
                + b"x" * 70000
            )
            server.wait_for_event(upload="disconnect", total=70000)
    finally:
        server.stop()


def test_shutdown_gives_up_on_bodies_not_yet_read() -> None:
    # A client that stops sending its body holds no one up at shutdown: the
    # app has not seen the request.
    server = Server()
    with socket.create_connection(server.address) as sock:
        sock.sendall(
            b"POST /upload HTTP/1.1\r\nHost: t\r\nContent-Length: 10\r\n\r\nhalf"
        )
        time.sleep(0.3)
        started = time.monotonic()
        server.proc.send_signal(STOP)
        sock.settimeout(5)
        assert sock.recv(100).startswith(b"HTTP/1.1 503")
    assert server.proc.wait(20) == 0, server.output()
    assert time.monotonic() - started < 5


def _frame(kind: int, flags: int, stream: int, payload: bytes = b"") -> bytes:
    """An HTTP/2 frame."""
    return (
        len(payload).to_bytes(3, "big")
        + bytes([kind, flags])
        + stream.to_bytes(4, "big")
        + payload
    )


def _closed_within(
    sock: socket.socket, seconds: float, keep_sending: bytes = b""
) -> bool:
    """Whether the server closes ``sock`` within ``seconds``, as it is sent ``keep_sending``."""
    deadline = time.monotonic() + seconds
    sock.settimeout(0.2)
    while time.monotonic() < deadline:
        try:
            if not sock.recv(65536):
                return True
        except socket.timeout:
            pass
        except (ConnectionResetError, BrokenPipeError):
            return True
        if keep_sending:
            try:
                sock.sendall(keep_sending)
            except (ConnectionResetError, BrokenPipeError):
                return True
    return False


def test_an_http2_connection_that_stalls_its_headers_is_closed() -> None:
    # h2 already caps the CONTINUATION frames a header block takes, so a
    # client trickling them is cut off; one that opens a header block and
    # sends nothing more holds its connection until the idle deadline.
    server = Server(READ_TIMEOUT="0.5")
    try:
        preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + _frame(0x4, 0, 0)
        with socket.create_connection(server.address) as sock:
            # HEADERS without END_HEADERS: `:method GET`, and never the rest.
            sock.sendall(preface + _frame(0x1, 0, 1, b"\x82"))
            assert _closed_within(sock, 3)
        with socket.create_connection(server.address) as sock:
            # A connection that never starts a request.
            sock.sendall(preface)
            assert _closed_within(sock, 3)
    finally:
        server.stop()


def test_an_idle_connection_is_closed_and_a_slow_request_is_not() -> None:
    server = Server(READ_TIMEOUT="0.5")
    try:
        with socket.create_connection(server.address) as sock:
            sock.sendall(b"GET /echo HTTP/1.1\r\nHost: t\r\n\r\n")
            sock.settimeout(5)
            assert sock.recv(65536).startswith(b"HTTP/1.1 200")
            # Kept alive, and asked nothing more.
            assert _closed_within(sock, 3)
        # A request in progress longer than the timeout is no idle connection,
        # nor is a response read slowly after its head.
        assert httpx.get(f"{server.url}/slow?s=1.2", timeout=10).status_code == 200
        received = 0
        with httpx.stream("GET", f"{server.url}/stream?n=20", timeout=10) as response:
            for chunk in response.iter_bytes():
                received += len(chunk)
                time.sleep(0.05)
        assert received == 20 * 65536
    finally:
        server.stop()
