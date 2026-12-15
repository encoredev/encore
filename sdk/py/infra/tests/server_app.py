"""An ASGI app served by ``encore.run``, for test_run.

Run as a script with the runtime configured; it logs the address it serves on
and what its handlers see, one ``event:`` line each, to stdout.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import sys
import threading

from opentelemetry import _logs, metrics as otel_metrics, trace

import encore
from encore import logs, metrics, reqctx, tracing
from encore.server import asgi

if os.environ.get("GLOBAL_PROVIDERS") == "external":
    trace.set_tracer_provider(trace.NoOpTracerProvider())
    otel_metrics.set_meter_provider(otel_metrics.NoOpMeterProvider())
    _logs.set_logger_provider(_logs.NoOpLoggerProvider())


def global_providers() -> tuple:
    return (
        trace.get_tracer_provider(),
        otel_metrics.get_meter_provider(),
        _logs.get_logger_provider(),
    )


providers = global_providers()

if os.environ.get("GLOBAL_PROVIDERS") == "encore":
    trace.set_tracer_provider(tracing.tracer_provider())
    otel_metrics.set_meter_provider(metrics.meter_provider())
    providers = global_providers()
    tracer = trace.get_tracer("app")
else:
    tracer = tracing.tracer_provider().get_tracer("app")

# The globals once ``encore.run`` serves: Encore's tracer provider where the
# app registered none, the others as they were.
serving = providers
if os.environ.get("GLOBAL_PROVIDERS") != "external":
    serving = (tracing.tracer_provider(), *providers[1:])

work_log = logging.getLogger("work")
work_log.setLevel(logging.INFO)
work_log.propagate = False
work_log.addHandler(logs.StructuredLogHandler(sys.stdout))

logging.basicConfig(level=logging.INFO, stream=sys.stdout, format="%(message)s")

user = reqctx.Field[str]("user")
tenant = reqctx.Field[str]("tenant", trace=True)


def event(**fields: object) -> None:
    print("event:" + json.dumps(fields), flush=True)


async def read_body(receive) -> bytes:
    body = b""
    while True:
        message = await receive()
        body += message.get("body", b"")
        if not message.get("more_body"):
            return body


async def respond(
    send, status: int, body: bytes, content_type: bytes = b"text/plain"
) -> None:
    await send(
        {
            "type": "http.response.start",
            "status": status,
            "headers": [(b"content-type", content_type)],
        }
    )
    await send({"type": "http.response.body", "body": body})


async def app(scope, receive, send):
    # Encore registers its tracer provider once the lifespan has started.
    expected = providers if scope["type"] == "lifespan" else serving
    assert all(a is b for a, b in zip(global_providers(), expected))
    if scope["type"] == "lifespan":
        while True:
            message = await receive()
            if message["type"] == "lifespan.startup":
                event(startup="begin")
                await asyncio.sleep(float(os.environ.get("SLOW_STARTUP", "0")))
                if os.environ.get("FAIL_STARTUP"):
                    await send(
                        {"type": "lifespan.startup.failed", "message": "no database"}
                    )
                    return
                scope["state"]["started"] = True
                scope["state"]["loop"] = id(asyncio.get_running_loop())
                await send({"type": "lifespan.startup.complete"})
            else:
                if os.environ.get("HANG_SHUTDOWN"):
                    await asyncio.sleep(60)
                event(lifespan="shutdown")
                await send({"type": "lifespan.shutdown.complete"})
                return

    path = scope["path"]
    if path == "/echo":
        body = await read_body(receive)
        span = trace.get_current_span()
        # The app's code changes the request's span, and starts its own.
        span.set_attribute("app.custom", "yes")
        with tracer.start_as_current_span("work"):
            work_log.info("work done")
        sc = span.get_span_context()
        out = {
            "method": scope["method"],
            "path": scope["path"],
            "raw_path": scope["raw_path"].decode(),
            "query": scope["query_string"].decode(),
            "version": scope["http_version"],
            "extensions": scope.get("extensions"),
            "headers": {k.decode(): v.decode() for k, v in scope["headers"]},
            "cookies": [v.decode() for k, v in scope["headers"] if k == b"cookie"],
            "client": scope["client"],
            "server": scope["server"],
            "state": scope["state"],
            "length": len(body),
            "user": user.get(),
            "trace_id": f"{sc.trace_id:032x}",
            "thread": threading.current_thread().name,
            "own_loop": scope["state"].pop("loop") == id(asyncio.get_running_loop()),
            "recording": span.is_recording(),
        }
        await respond(send, 200, json.dumps(out).encode(), b"application/json")
    elif path == "/handled":

        class HandledError(Exception):
            formatted = False

            def __str__(self) -> str:
                self.formatted = True
                return "handled"

        span = trace.get_current_span()
        error = HandledError()
        span.record_exception(error)
        out = {
            "formatted": error.formatted,
            "trace_id": f"{span.get_span_context().trace_id:032x}",
            "tenant": tenant.get(),
        }
        await respond(send, 200, json.dumps(out).encode(), b"application/json")
    elif path == "/orders/synthetic":
        assert scope["method"] == "GET"
        await respond(send, 200, b'{"id":"synthetic"}', b"application/json")
    elif path == "/graphql":
        assert scope["method"] == "POST"
        assert dict(scope["headers"])[b"content-type"] == b"application/json"
        assert json.loads(await read_body(receive)) == {
            "query": "query GetOrder { order { id } }",
            "operationName": "GetOrder",
        }
        await respond(
            send,
            200,
            b'{"data":{"order":{"id":"synthetic"}}}',
            b"application/graphql-response+json",
        )
    elif path == "/orders.Orders/Get":
        assert scope["method"] == "POST"
        assert scope["http_version"] == "2"
        assert "http.response.trailers" in scope["extensions"]
        headers = dict(scope["headers"])
        assert headers[b"content-type"] == b"application/grpc"
        assert headers[b"te"] == b"trailers"
        # Uncompressed gRPC frame containing GetOrderRequest { string id = 1; }.
        assert await read_body(receive) == b"\x00\x00\x00\x00\x0b\x0a\x09synthetic"
        await send(
            {
                "type": "http.response.start",
                "status": 200,
                "headers": [(b"content-type", b"application/grpc")],
                "trailers": True,
            }
        )
        # GetOrderResponse { string id = 1; string state = 2; }.
        await send(
            {
                "type": "http.response.body",
                "body": b"\x00\x00\x00\x00\x12\x0a\x09synthetic\x12\x05ready",
            }
        )
        await send(
            {"type": "http.response.trailers", "headers": [(b"grpc-status", b"0")]}
        )
    elif path == "/stream":
        chunks = int(
            dict(p.split("=") for p in scope["query_string"].decode().split("&"))["n"]
        )
        await send({"type": "http.response.start", "status": 200, "headers": []})
        for i in range(chunks):
            await send(
                {
                    "type": "http.response.body",
                    "body": b"%08d" % i + b"." * 65528,
                    "more_body": True,
                }
            )
        await send({"type": "http.response.body", "body": b"", "more_body": False})
    elif path == "/slow":
        event(slow="start")
        await asyncio.sleep(
            float(scope["query_string"].decode().partition("=")[2] or "1")
        )
        event(slow="end")
        await respond(send, 200, b"slow")
    elif path == "/disconnect":
        await read_body(receive)
        message = await receive()
        event(disconnect=message["type"])
    elif path == "/lists":
        # Headers as lists, and a body that is not bytes, as ASGI allows.
        await send(
            {
                "type": "http.response.start",
                "status": 200,
                "headers": [[b"x-list", bytearray(b"yes")]],
            }
        )
        await send({"type": "http.response.body", "body": bytearray(b"listed")})
    elif path == "/forever":
        # A stream that runs until the client goes away, as server-sent
        # events do, with a listener for the disconnect.

        async def listen() -> str:
            await read_body(receive)
            return (await receive())["type"]

        listener = asyncio.ensure_future(listen())
        await send({"type": "http.response.start", "status": 200, "headers": []})
        try:
            while True:
                await send(
                    {
                        "type": "http.response.body",
                        "body": b"x" * 1024,
                        "more_body": True,
                    }
                )
                await asyncio.sleep(0.001)
        except OSError as error:
            event(forever="send raised", error=type(error).__name__)
        event(forever="listener", message=await asyncio.wait_for(listener, 5))
    elif path == "/echo-stream":
        chunks = []
        while True:
            message = await receive()
            assert message["type"] == "http.request"
            chunks.append(message["body"])
            if len(chunks) == 1:
                event(first_chunk=bool(chunks[0]))
            if not message["more_body"]:
                break
        await respond(send, 200, b"".join(chunks))
    elif path == "/upload":
        total = 0
        while True:
            message = await receive()
            if message["type"] == "http.disconnect":
                event(upload="disconnect", total=total)
                return
            total += len(message.get("body", b""))
            if not message.get("more_body"):
                break
        event(upload="complete", total=total)
        await respond(send, 200, str(total).encode())
    elif path == "/cutoff":
        await send({"type": "http.response.start", "status": 200, "headers": []})
        await send(
            {"type": "http.response.body", "body": b"partial", "more_body": True}
        )
        if scope["query_string"] == b"full":
            # Gives up on a slow client: a send that times out, with the
            # response's buffer full.
            try:
                while True:
                    chunk = {
                        "type": "http.response.body",
                        "body": b"y" * 262144,
                        "more_body": True,
                    }
                    await asyncio.wait_for(send(chunk), 0.3)
            except asyncio.TimeoutError:
                event(cutoff="gave up")
    elif path == "/cancel-receive":
        try:
            await asyncio.wait_for(receive(), 0.2)
            event(cancel="early")
        except asyncio.TimeoutError:
            event(cancel="timed out")
        body = await read_body(receive)
        await respond(send, 200, str(len(body)).encode())
    elif path == "/sized":
        # A body as long as the head says, sent before the app says it is
        # done, as WSGI adapters send one: no client went away.
        await send(
            {
                "type": "http.response.start",
                "status": 200,
                "headers": [(b"content-length", b"5")],
            }
        )
        await send({"type": "http.response.body", "body": b"hello", "more_body": True})
        await asyncio.sleep(0.1)
        try:
            await send({"type": "http.response.body", "body": b"", "more_body": False})
            event(sized="done")
        except OSError as error:
            event(sized=type(error).__name__)
    elif path == "/trailers":
        # A body that ends in trailers, as gRPC's does, sent in two messages;
        # with "?abandon", the trailers never sent, and with "?no-body",
        # neither is the body.
        await send(
            {
                "type": "http.response.start",
                "status": 200,
                "headers": [(b"content-type", b"text/plain")],
                "trailers": True,
            }
        )
        if scope["query_string"] == b"no-body":
            return
        await send({"type": "http.response.body", "body": b"body", "more_body": True})
        await send({"type": "http.response.body", "body": b"", "more_body": False})
        if scope["query_string"] == b"abandon":
            return
        for name, more in [(b"x-one", True), (b"x-two", False)]:
            await send(
                {
                    "type": "http.response.trailers",
                    "headers": [(name, b"yes")],
                    "more_trailers": more,
                }
            )
    elif path == "/raise":
        raise RuntimeError("boom")
    elif path == "/nothing":
        return
    elif path == "/started-only":
        await send({"type": "http.response.start", "status": 204, "headers": []})
    else:
        await respond(send, 404, b"not found")


if __name__ == "__main__":
    concurrency = os.environ.get("MAX_CONCURRENCY")
    middleware = os.environ.get("SERVER_SPANS") == "middleware"
    encore.run(
        asgi.Middleware(app) if middleware else app,
        server_spans=not middleware,
        host="127.0.0.1",
        port=int(os.environ.get("LISTEN_PORT", "0")),
        max_concurrency=int(concurrency) if concurrency else None,
        threads=int(os.environ.get("THREADS", "1")),
        read_timeout=float(os.environ.get("READ_TIMEOUT", "30")),
    )
    assert all(a is b for a, b in zip(global_providers(), serving))
