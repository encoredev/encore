"""A gateway program in a process of its own, on the runtime's gateway variant.

It serves its Middleware through the real gateway core in front of a fake
runtime proxy, and is stopped as Encore stops it.
"""

from __future__ import annotations

import base64
import http.client
import json
import os
import signal
import socket
import subprocess
import sys
import textwrap
import threading
import time
from pathlib import Path
from socketserver import ThreadingMixIn
from typing import Any, Callable, Iterable, Iterator
from wsgiref.simple_server import WSGIRequestHandler, WSGIServer, make_server

import pytest

from encore.internal import reqfields
from encore.internal._loader import _runtime_relative_path
from encore.server import wsgi

SDK = Path(__file__).resolve().parents[1]
GATEWAY_RUNTIME = SDK / "encore" / _runtime_relative_path(gateway=True)

pytestmark = pytest.mark.skipif(
    sys.platform == "win32" or not GATEWAY_RUNTIME.is_file(),
    reason="no gateway variant of the runtime: run `cargo xtask build-py-runtime`",
)

PROGRAM = textwrap.dedent(
    """
    import asyncio
    import json
    import sys
    from dataclasses import dataclass
    from datetime import timedelta

    import encore
    from encore import gateway, reqctx
    from encore.errs import ErrCode
    from encore.gateway import match

    log = open(sys.argv[1], "a", buffering=1)


    @dataclass
    class User:
        id: str


    current_user = reqctx.Field[User]("user")


    class Auth(gateway.Middleware):
        timeout = timedelta(milliseconds=500)

        async def on_request(self, req):
            token = req.header("authorization")
            if token is None or not token.startswith("Bearer "):
                raise gateway.reject(ErrCode.UNAUTHENTICATED, "missing token")
            user = token[len("Bearer "):]
            if req.path_param("id") == "slow":
                # Past its timeout: undone, and the gateway answers 503.
                req.state = {"user": user, "body": b""}
                await asyncio.sleep(5)
            req.set_header("x-user", user)
            req.set(current_user, User(user))
            req.set_attributes({"user.id": user})
            req.state = {
                "user": user,
                "body": b"",
                "theme": req.cookie("theme"),
                "verbose": req.query("verbose"),
            }

        async def on_request_body(self, req, chunk, end):
            req.state["body"] += chunk

        async def on_response(self, req, resp):
            resp.set_header("x-authenticated-as", req.state["user"])
            resp.set_header("x-upstream-type", resp.header("Content-Type") or "none")

        async def on_complete(self, done):
            state = done.request.state or {}
            log.write(json.dumps({
                "middleware": "auth",
                "path": done.request.path,
                "status": done.status,
                "rejected_by": done.rejected_by,
                "user": state.get("user"),
                "context_user": getattr(done.request.get(current_user), "id", None),
                "body": state.get("body", b"").decode(),
                "theme": state.get("theme"),
                "verbose": state.get("verbose"),
            }) + "\\n")


    class Audit(gateway.Middleware):
        match = match.header("x-tenant")

        async def on_complete(self, done):
            log.write(json.dumps({
                "middleware": "audit",
                "tenant": done.request.header("x-tenant"),
            }) + "\\n")


    async def main():
        await encore.start()
        await gateway.serve(Auth(), Audit())
        log.write(json.dumps({"stopped": True}) + "\\n")


    asyncio.run(main())
    """
)


class Proxy(WSGIRequestHandler):
    """The runtime proxy every service URL points at, as a WSGI server.

    A WSGI server gives a header spelled with ``_`` for ``-`` the same environ
    key. It answers each request with the service it names, recording what it
    was sent and the Request Context ``wsgi.Middleware`` gave the app.
    """

    seen: list[dict[str, Any]] = []

    def get_environ(self) -> dict[str, Any]:
        environ = super().get_environ()
        environ["test.headers"] = {k.lower(): v for k, v in self.headers.items()}
        return environ

    def log_message(self, format: str, *args: Any) -> None:
        pass


def service(
    environ: dict[str, Any], start_response: Callable[..., Any]
) -> Iterable[bytes]:
    length = int(environ.get("CONTENT_LENGTH") or 0)
    body = environ["wsgi.input"].read(length) if length else b""
    Proxy.seen.append(
        {
            "headers": environ["test.headers"],
            "context": dict(reqfields.current()),
            "body": body.decode(),
        }
    )
    answer = f"hello from {environ.get('HTTP_X_ENCORE_SERVICE')}".encode()
    start_response(
        "200 OK",
        [("content-type", "text/plain"), ("content-length", str(len(answer)))],
    )
    return [answer]


class ThreadingWSGIServer(ThreadingMixIn, WSGIServer):
    daemon_threads = True


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@pytest.fixture
def proxy() -> Iterator[str]:
    Proxy.seen = []
    server = make_server(
        "127.0.0.1",
        0,
        wsgi.Middleware(service, tracing=False),
        server_class=ThreadingWSGIServer,
        handler_class=Proxy,
    )
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    yield f"http://127.0.0.1:{server.server_address[1]}"
    server.shutdown()


def runtime_config(proxy: str) -> str:
    return json.dumps(
        {
            "environment": {
                "app_id": "test-app",
                "app_slug": "test-app",
                "env_id": "test-env",
                "env_name": "test",
                "env_type": "development",
                "cloud": "local",
            },
            "deployment": {
                "deploy_id": "test-deploy",
                "hosted_services": [{"name": "edge"}],
                "hosted_gateways": ["edge"],
                "service_discovery": {
                    "services": {"users": {"base_url": f"{proxy}/users"}}
                },
            },
            "infra": {
                "resources": {
                    "gateways": [
                        {
                            "rid": "gw:edge",
                            "encore_name": "edge",
                            "routes": [
                                {
                                    "path": "/users/{id}",
                                    "methods": ["GET", "POST"],
                                    "service": "users",
                                }
                            ],
                        }
                    ]
                }
            },
        }
    )


def request(
    port: int,
    method: str,
    path: str,
    headers: dict[str, str] | None = None,
    body: bytes = b"",
) -> tuple[int, dict[str, str], bytes]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        conn.request(method, path, body=body or None, headers=headers or {})
        resp = conn.getresponse()
        return resp.status, {k.lower(): v for k, v in resp.getheaders()}, resp.read()
    finally:
        conn.close()


def wait_listening(port: int, program: subprocess.Popen[str]) -> None:
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if program.poll() is not None:
            out, err = program.communicate()
            pytest.fail(f"the gateway program exited {program.returncode}:\n{err}")
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
            return
        except OSError:
            time.sleep(0.05)
    program.kill()
    pytest.fail("the gateway program never listened")


def test_a_gateway_program_serves_its_middleware_through_the_core(
    proxy: str, tmp_path: Path
) -> None:
    script = tmp_path / "program.py"
    script.write_text(PROGRAM)
    log = tmp_path / "completed.jsonl"
    port = free_port()
    env = {k: v for k, v in os.environ.items() if not k.startswith("ENCORE_")}
    env.update(
        ENCORE_RUNTIME_CONFIG=runtime_config(proxy),
        ENCORE_GATEWAY_LISTEN=f"tcp:127.0.0.1:{port}",
        PYTHONPATH=str(SDK),
    )
    program = subprocess.Popen(
        [sys.executable, str(script), str(log)],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        wait_listening(port, program)

        # Refused by the Middleware: never forwarded.
        status, _, body = request(port, "GET", "/users/7")
        assert status == 401, body
        assert json.loads(body)["code"] == "unauthenticated"
        assert Proxy.seen == []

        # Let through, edited, with its response edited too. What it says of
        # its Request Context, in a spelling a WSGI app reads as Encore's, is
        # the client's and goes no further.
        forged = reqfields.encode("mallory")
        status, headers, body = request(
            port,
            "GET",
            "/users/7?verbose=yes",
            {
                "Authorization": "Bearer ada",
                "X-Tenant": "acme",
                "Cookie": 'session=abc; theme="dark"',
                "x_encore_meta_ctx_user": forged,
                "x_encore-meta_ctx-user": forged,
            },
        )
        assert status == 200, body
        assert body == b"hello from users"
        assert headers["x-authenticated-as"] == "ada"
        assert headers["x-upstream-type"] == "text/plain"
        assert Proxy.seen[0]["headers"]["x-user"] == "ada"
        # Its Request Context, as the service is sent it and a WSGI app reads it.
        ada = base64.urlsafe_b64encode(b'{"id":"ada"}').rstrip(b"=").decode()
        assert Proxy.seen[0]["headers"]["x-encore-meta-ctx-user"] == ada
        assert forged not in Proxy.seen[0]["headers"].values()
        assert Proxy.seen[0]["context"] == {"user": ada}

        # A hook past its timeout: a timeout, retryable, never forwarded.
        status, _, body = request(
            port, "GET", "/users/slow", {"Authorization": "Bearer eve"}
        )
        assert status == 503, body
        assert json.loads(body)["code"] == "unavailable"
        assert len(Proxy.seen) == 1

        # Its body observed on its way.
        status, _, _ = request(
            port, "POST", "/users/8", {"Authorization": "Bearer bob"}, body=b"payload"
        )
        assert status == 200
        assert Proxy.seen[1]["body"] == "payload"
    finally:
        program.send_signal(signal.SIGTERM)
        try:
            _, err = program.communicate(timeout=30)
        except subprocess.TimeoutExpired:
            program.kill()
            _, err = program.communicate()
            pytest.fail(f"the gateway program did not stop on SIGTERM:\n{err}")
    assert program.returncode == 0, err

    lines = [json.loads(line) for line in log.read_text().splitlines()]
    auth = {
        line["path"] + " " + str(line["user"]): line
        for line in lines
        if line.get("middleware") == "auth"
    }
    assert auth["/users/7 None"]["status"] == 401
    assert auth["/users/7 None"]["rejected_by"] == "auth"
    assert auth["/users/7 ada"]["status"] == 200
    assert auth["/users/7 ada"]["context_user"] == "ada"
    # Its cookie, unquoted, and query parameter, read in Rust as asked for.
    assert (auth["/users/7 ada"]["theme"], auth["/users/7 ada"]["verbose"]) == (
        "dark",
        "yes",
    )
    assert auth["/users/8 bob"]["theme"] is None
    # What the timed-out hook kept for the request was undone.
    assert auth["/users/slow None"]["status"] == 503
    assert auth["/users/slow None"]["rejected_by"] == "auth"
    assert auth["/users/7 None"]["context_user"] is None
    assert auth["/users/8 bob"]["body"] == "payload"
    # Only for the request it matches.
    assert [line for line in lines if line.get("middleware") == "audit"] == [
        {"middleware": "audit", "tenant": "acme"}
    ]
    # Serving returned once every hook had been called.
    assert lines[-1] == {"stopped": True}
