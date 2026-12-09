"""Calls generated Python clients against local servers.

Run by tests/python_run.rs, with ``encore_gen/clients/shop`` (OpenAPI module
``openapi``, GraphQL ``storefront``, gRPC ``grpc``, its messages protobuf-py's
in ``encore_gen/protos``) and ``.../ghost`` (OpenAPI) on the path, and the SDK
and its tests directory. One hypercorn server serves all three APIs, the gRPC
one with connectrpc's ASGI app, which speaks gRPC over HTTP/2 (h2c) as well as
Connect, recording what each request carried; the runtime is told it is the
``shop`` service's.

A gRPC call behaves as connectrpc 0.13 makes it (encore_parser ADR 0019): the
checks of its cancellation, deadlines and failing requests pin that, so that
an upgrade that changes it is noticed.
"""

from __future__ import annotations

import asyncio
import faulthandler
import json
import math
import os
import socket
import subprocess
import sys
import textwrap
import threading
from typing import Any

from hypercorn.asyncio import serve
from hypercorn.config import Config

from runtime_config import runtime_config

PREFIX = "x-encore-meta-ctx-"

#: How long a slow answer takes, in seconds.
SLOW = 1.0

#: Each request the server got: its path, headers and client port.
requests: list[tuple[str, dict[str, str], int]] = []

#: The HTTP version of each request the server got, as ``requests`` lists them.
http_versions: list[str] = []


async def read_body(receive: Any) -> bytes:
    body = b""
    while True:
        message = await receive()
        body += message.get("body", b"")
        if not message.get("more_body"):
            return body


async def respond(send: Any, status: int, payload: Any) -> None:
    data = json.dumps(payload).encode()
    await send(
        {
            "type": "http.response.start",
            "status": status,
            "headers": [
                (b"content-type", b"application/json"),
                (b"content-length", str(len(data)).encode()),
            ],
        }
    )
    await send({"type": "http.response.body", "body": data})


async def respond_bare(send: Any, status: int) -> None:
    """An error answer with no body, as a proxy's: Encore's answers 502 when
    the service can't be reached."""
    start = [(b"content-length", b"0")]
    await send({"type": "http.response.start", "status": status, "headers": start})
    await send({"type": "http.response.body", "body": b""})


async def openapi(scope: Any, receive: Any, send: Any) -> None:
    path, method = scope["path"], scope["method"]
    body = await read_body(receive)
    if method == "POST" and path == "/products":
        await respond(send, 200, json.loads(body))
    elif method == "GET" and path == "/products":
        query = scope["query_string"].decode()
        headers = dict((k.decode(), v.decode()) for k, v in scope["headers"])
        name = f"{query} {headers.get('x-tenant', '')}".strip()
        await respond(send, 200, [{"sku": "a", "name": name}])
    elif path == "/products/missing":
        await respond(send, 404, {"code": "not_found", "message": "no product missing"})
    elif path == "/products/unreachable":
        await respond_bare(send, 502)
    elif path == "/products/request-timeout":
        await respond_bare(send, 408)
    elif path == "/products/garbled":
        start = {"type": "http.response.start", "status": 200, "headers": []}
        await send(start)
        await send({"type": "http.response.body", "body": b"not json"})
    elif path == "/products/shapeless":
        # A product without the name its schema requires.
        await respond(send, 200, {"sku": "shapeless"})
    elif path == "/products/shouting":
        await respond(send, 400, {"code": "PERMISSION_DENIED", "message": "not yours"})
    elif path == "/products/plain":
        # Not Encore's error body, as FastAPI's own 404.
        await respond(send, 404, {"detail": "Not Found"})
    elif path == "/products/slow":
        await asyncio.sleep(SLOW)
        await respond(send, 200, {"sku": "slow", "name": "Slow"})
    elif path == "/products/drip":
        # An answer that starts at once and trickles in: no read waits long.
        start = {"type": "http.response.start", "status": 200, "headers": []}
        await send(start)
        for part in [b'{"sku": "drip", ', b'"name": ', b'"Drip"', b"}"]:
            await asyncio.sleep(SLOW / 4)
            await send({"type": "http.response.body", "body": part, "more_body": True})
        await send({"type": "http.response.body", "body": b""})
    else:
        await respond(send, 200, {"sku": path.rsplit("/", 1)[1], "name": "Mug"})


async def graphql(scope: Any, receive: Any, send: Any) -> None:
    request = json.loads(await read_body(receive))
    if "fail" in request["query"]:
        errors = [{"message": "nope", "extensions": {"code": "NOT_FOUND"}}]
        await respond(send, 200, {"errors": errors, "data": None})
        return
    variables = request["variables"]
    skus = variables["skus"]
    if "unreachable" in skus:
        await respond_bare(send, 502)
        return
    if "null" in skus:
        # Null, which the schema's [Product!]! says it is not.
        await respond(send, 200, {"data": {"products": None}})
        return
    if "slow" in skus:
        await asyncio.sleep(SLOW)
    suffix = f" timeout={variables['timeout']}" if "timeout" in variables else ""
    products = [{"sku": sku, "name": f"Name {sku}{suffix}"} for sku in skus]
    await respond(send, 200, {"data": {"products": products}})


def newer_values(grpc: Any) -> Any:
    """shop.v1.Values of a newer schema: a field the client lacks, ``added``
    (99), and a value of its Kind, 7."""
    from protobuf.wkt import FileDescriptorSet
    from protobuf.wkt.google.protobuf.descriptor_pb import FieldDescriptorProto

    def closure(file: Any) -> list[Any]:
        files = []
        for dep in file.dependencies:
            files.extend(f for f in closure(dep) if f not in files)
        return [*files, file.proto]

    files = closure(grpc.Values.desc().file)
    shop = next(f for f in files if f.name == "shop/v1/shop.proto")
    values = next(m for m in shop.message_type if m.name == "Values")
    values.field.append(
        FieldDescriptorProto(
            name="added",
            number=99,
            type=FieldDescriptorProto.Type.STRING,
            label=FieldDescriptorProto.Label.OPTIONAL,
            json_name="added",
        )
    )
    kind = next(e for e in shop.enum_type if e.name == "Kind")
    kind.value.append(type(kind.value[0])(name="KIND_BOWL", number=7))
    registry = FileDescriptorSet(file=files).to_registry()
    return registry.message("shop.v1.Values").type


def grpc_app(grpc: Any) -> Any:
    """connectrpc's ASGI app for shop.v1.ShopService, of the generated module's
    messages."""
    from connectrpc.code import Code
    from connectrpc.errors import ConnectError
    from connectrpc.method import IdempotencyLevel, MethodInfo, StreamType
    from connectrpc.server import ConnectASGIApplication, Endpoint

    newer = newer_values(grpc)

    def method(name: str, request: Any, response: Any, stream_type: Any) -> Any:
        return MethodInfo(
            name=name,
            service_name="shop.v1.ShopService",
            input=request,
            output=response,
            idempotency_level=IdempotencyLevel.UNKNOWN,
            stream_type=stream_type,
        )

    class Shop:
        async def get_item(self, request: Any, ctx: Any) -> Any:
            if request.sku == "missing":
                raise ConnectError(Code.NOT_FOUND, "no item missing")
            if request.sku == "detailed":
                note = grpc.Note(text="why")
                raise ConnectError(Code.FAILED_PRECONDITION, "not now", details=[note])
            if request.sku == "slow":
                await asyncio.sleep(SLOW)
            return grpc.Item(sku=request.sku, stock=7)

        async def watch(self, request: Any, ctx: Any) -> Any:
            for i, sku in enumerate(request.skus):
                if i and request.pause_ms:
                    await asyncio.sleep(request.pause_ms / 1000)
                yield grpc.Item(sku=sku, stock=1)

        async def upload(self, requests: Any, ctx: Any) -> Any:
            count = 0
            async for _ in requests:
                count += 1
            return grpc.Count(count=count)

        async def echo(self, requests: Any, ctx: Any) -> Any:
            async for request in requests:
                yield request

        async def mirror(self, request: Any, ctx: Any) -> Any:
            # Read with the newer schema: what the client sends back of
            # one it got is seen.
            if request.field == "newer":
                return newer(field="from a newer schema", kind=7, added="added")
            if request.added:
                request.classmethod = f"sent back {request.added}"
            return request

    class App(ConnectASGIApplication):
        @property
        def path(self) -> str:
            return "/shop.v1.ShopService"

    item, unary = grpc.Item, StreamType.UNARY
    return App(
        service=Shop(),
        endpoints=lambda svc: {
            "/shop.v1.ShopService/GetItem": Endpoint.unary(
                method("GetItem", grpc.GetItemRequest, item, unary), svc.get_item
            ),
            "/shop.v1.ShopService/Watch": Endpoint.server_stream(
                method("Watch", grpc.WatchRequest, item, StreamType.SERVER_STREAM),
                svc.watch,
            ),
            "/shop.v1.ShopService/Upload": Endpoint.client_stream(
                method("Upload", item, grpc.Count, StreamType.CLIENT_STREAM),
                svc.upload,
            ),
            "/shop.v1.ShopService/Echo": Endpoint.bidi_stream(
                method("Echo", item, item, StreamType.BIDI_STREAM), svc.echo
            ),
            "/shop.v1.ShopService/Mirror": Endpoint.unary(
                method("Mirror", newer, newer, unary), svc.mirror
            ),
        },
    )


def start_server(sock: socket.socket, grpc: Any) -> None:
    """Serve the APIs on ``sock``, which listens already."""
    grpc_asgi = grpc_app(grpc)

    async def app(scope: Any, receive: Any, send: Any) -> None:
        if scope["type"] == "lifespan":
            while True:
                message = await receive()
                await send({"type": message["type"] + ".complete"})
                if message["type"] == "lifespan.shutdown":
                    return
        # A header sent more than once has its values joined, as HTTP joins
        # them.
        headers: dict[str, str] = {}
        for k, v in scope["headers"]:
            name = k.decode().lower()
            headers[name] = (
                f"{headers[name]}, {v.decode()}" if name in headers else v.decode()
            )
        requests.append((scope["path"], headers, scope["client"][1]))
        http_versions.append(scope["http_version"])
        if scope["path"].startswith("/shop.v1."):
            await grpc_asgi(scope, receive, send)
        elif scope["path"] == "/graphql":
            await graphql(scope, receive, send)
        else:
            await openapi(scope, receive, send)

    config = Config()
    config.bind = [f"fd://{sock.fileno()}"]
    config.accesslog = None
    failed: list[BaseException] = []

    def run() -> None:
        try:
            # Never shut down: the process ends with the checks. A trigger
            # of its own keeps hypercorn from the signals, which a thread
            # cannot take.
            forever = lambda: asyncio.get_running_loop().create_future()  # noqa: E731
            asyncio.run(serve(app, config, shutdown_trigger=forever))
        except BaseException as error:
            failed.append(error)
            raise

    threading.Thread(target=run, daemon=True).start()
    # Serving once it answers.
    host, port = sock.getsockname()
    for _ in range(200):
        if failed:
            raise RuntimeError("the server failed to start") from failed[0]
        try:
            with socket.create_connection((host, port), timeout=1) as probe:
                probe.sendall(b"GET /products/probe HTTP/1.1\r\nHost: x\r\n\r\n")
                if probe.recv(12).startswith(b"HTTP/1.1 200"):
                    return
        except OSError:
            pass
        threading.Event().wait(0.05)
    raise RuntimeError("the server did not answer")


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def made_since(start: int) -> list[tuple[str, dict[str, str], int]]:
    return requests[start:]


def main() -> None:
    # A call that hangs fails the run, saying where.
    faulthandler.dump_traceback_later(120, exit=True)
    # The server's port, for the runtime config, before anything imports
    # encore: the generated modules import the descriptors the server needs,
    # and so the SDK.
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    sock.listen()
    base = f"http://127.0.0.1:{sock.getsockname()[1]}"
    os.environ["ENCORE_RUNTIME_CONFIG"] = runtime_config(services={"shop": base})

    from encore_gen import clients
    from encore_gen.clients import shop

    # Each service's package is imported on first use too.
    assert clients.shop is shop
    assert clients.__all__ == ["ghost", "shop"]
    assert {"ghost", "shop"} <= set(dir(clients))

    # Imported on first use, so a module's libraries are only needed then.
    assert set(shop.__all__) == {"grpc", "openapi", "storefront"}
    assert {"grpc", "openapi", "storefront"} <= set(dir(shop))
    assert shop.openapi.AsyncClient
    assert "connectrpc" not in sys.modules
    start_server(sock, shop.grpc)

    check_module_functions(shop)
    check_protocol(shop)
    check_field_names(shop)
    check_special_floats(shop)
    check_any(shop)
    check_proto2(shop)
    check_newer(shop)
    check_details(shop)
    check_request_context(shop)
    check_clients_share_connections(shop)
    check_transport(shop)
    check_errors(shop)
    check_call_options(shop)
    check_response_info(shop)
    check_streams(shop)
    check_cancellation(shop)
    check_stream_deadlines(shop)
    check_request_errors(shop)
    check_unknown_service()
    check_missing_library()
    print("ok")


def check_module_functions(shop: Any) -> None:
    """Each kind, through the module's functions, on loops one after another."""

    async def calls() -> None:
        product = await shop.openapi.get_product("mug")
        assert (product.sku, product.name) == ("mug", "Mug")
        listed = await shop.openapi.list_products(limit=2, x_tenant="t")
        assert [p.name for p in listed] == ["limit=2 t"]
        bowl = shop.openapi.Product(sku="b", name="Bowl")
        assert await shop.openapi.create_product(bowl) == bowl
        products = (await shop.storefront.products(["a", "b"])).products
        assert [p.name for p in products] == ["Name a", "Name b"]
        item = await shop.grpc.shop_service.get_item(shop.grpc.GetItemRequest(sku="x"))
        assert (item.sku, item.stock) == ("x", 7)

    # A test's loops, one after another: the default clients made on the
    # first must work on the next.
    for _ in range(3):
        asyncio.run(calls())


def check_protocol(shop: Any) -> None:
    """gRPC calls speak the gRPC protocol over HTTP/2: h2c, to an http URL."""

    async def calls() -> None:
        await shop.grpc.shop_service.get_item(shop.grpc.GetItemRequest(sku="x"))
        watch = shop.grpc.shop_service.watch(shop.grpc.WatchRequest(skus=["a"]))
        assert [i.sku async for i in watch] == ["a"]

    start = len(requests)
    asyncio.run(calls())
    made = made_since(start)
    assert [h.get("content-type") for _, h, _ in made] == ["application/grpc+proto"] * 2, made
    assert all(h.get("te") == "trailers" for _, h, _ in made), made
    assert http_versions[start:] == ["2", "2"], http_versions[start:]


def check_field_names(shop: Any) -> None:
    """Fields named as what a generated class's body uses: the module imports,
    and they pass through."""
    grpc = shop.grpc

    async def calls() -> None:
        got = await grpc.shop_service.mirror(grpc.Values(field="f", classmethod="c"))
        assert (got.field, got.classmethod) == ("f", "c"), got

    asyncio.run(calls())


def check_special_floats(shop: Any) -> None:
    """NaN and the infinities, which JSON has no number for, pass through."""
    from protobuf.wkt import DoubleValue

    grpc = shop.grpc

    async def calls() -> None:
        got = await grpc.shop_service.mirror(
            grpc.Values(
                d=math.nan,
                f=math.inf,
                ds=[-math.inf, math.nan, 0.5],
                by_name={"x": math.nan, "y": -math.inf},
                maybe_d=DoubleValue(value=math.inf),
            )
        )
        assert math.isnan(got.d) and got.f == math.inf, got
        assert got.ds[0] == -math.inf and math.isnan(got.ds[1]), got
        assert got.ds[2] == 0.5, got
        assert math.isnan(got.by_name["x"]) and got.by_name["y"] == -math.inf, got
        assert got.maybe_d is not None and got.maybe_d.value == math.inf, got

    asyncio.run(calls())


def check_any(shop: Any) -> None:
    """An Any of a type of the module's protos passes through both ways, and
    one of a type they lack as its bytes."""
    from protobuf.wkt import Any as AnyMessage

    grpc = shop.grpc
    note = AnyMessage.pack(grpc.Note(text="hi"))
    unknown = AnyMessage(type_url="type.googleapis.com/elsewhere.Thing", value=b"\n\x01x")

    async def calls() -> None:
        for packed in [note, unknown]:
            got = await grpc.shop_service.mirror(grpc.Values(packed=packed))
            assert got.packed == packed, got.packed
        got = await grpc.shop_service.mirror(grpc.Values(packed=note))
        assert got.packed is not None
        assert got.packed.unpack(grpc.Note) == grpc.Note(text="hi")

    asyncio.run(calls())


def check_proto2(shop: Any) -> None:
    """A proto2 field reads its default until it is set, and is sent only once
    set, as the answer, which has only what was sent, shows."""
    grpc = shop.grpc

    async def calls() -> None:
        legacy = grpc.Legacy()
        assert (legacy.n, legacy.s, legacy.z) == (5, "x", 0), legacy
        assert (legacy.quoted, legacy.raw) == ('say "hé"\n\\', b'\x00\xff"'), legacy
        assert legacy.inf == -math.inf and math.isnan(legacy.nan), legacy
        assert (legacy.yes, legacy.size, legacy.big) == (
            True,
            grpc.Size.LARGE,
            2**64 - 1,
        )
        got = await grpc.shop_service.mirror(grpc.Values(legacy=grpc.Legacy(z=0)))
        assert got.legacy is not None
        assert (got.legacy.n, got.legacy.s, got.legacy.z) == (5, "x", 0), got.legacy
        set_ = {f for f in ("n", "s", "z") if got.legacy.has_field(f)}
        assert set_ == {"z"}, got.legacy

    asyncio.run(calls())


def check_newer(shop: Any) -> None:
    """A newer schema's enum value reads as its number, and its field goes back
    with the message."""
    from protobuf import enum_is_unknown

    grpc = shop.grpc

    async def calls() -> None:
        newer = await grpc.shop_service.mirror(grpc.Values(field="newer"))
        assert newer.field == "from a newer schema", newer
        assert int(newer.kind) == 7 and enum_is_unknown(newer.kind), newer
        got = await grpc.shop_service.mirror(newer)
        assert (int(got.kind), got.classmethod) == (7, "sent back added"), got

    asyncio.run(calls())


def check_details(shop: Any) -> None:
    """A status's details, decoded with the types of the module's protos."""
    from encore.clients import CallError

    grpc = shop.grpc

    async def calls() -> None:
        try:
            await grpc.shop_service.get_item(grpc.GetItemRequest(sku="detailed"))
        except CallError as error:
            assert error.message == "not now", error
            assert error.details == [grpc.Note(text="why")], error.details
        else:
            raise AssertionError("the call did not fail")

    asyncio.run(calls())


def check_request_context(shop: Any) -> None:
    """Every kind sends the Request Context, and the headers it is given."""
    from opentelemetry import context

    from encore.internal import reqfields

    async def calls() -> None:
        token = context.attach(reqfields.with_fields({"user": "eyJpZCI6MX0"}))
        try:
            await shop.openapi.get_product("mug")
            await shop.storefront.products(["a"])
            await shop.grpc.shop_service.get_item(shop.grpc.GetItemRequest(sku="x"))
            tenant = {"x-tenant": "acme"}
            await shop.openapi.AsyncClient(headers=tenant).get_product("mug")
            await shop.storefront.AsyncClient(headers=tenant).products(["a"])
            await shop.grpc.AsyncClient(headers=tenant).shop_service.get_item(
                shop.grpc.GetItemRequest(sku="x")
            )
        finally:
            context.detach(token)

    start = len(requests)
    asyncio.run(calls())
    made = made_since(start)
    assert len(made) == 6, made
    for path, headers, _ in made:
        assert headers.get(f"{PREFIX}user") == "eyJpZCI6MX0", (path, headers)
    assert [h.get("x-tenant") for _, h, _ in made] == [None] * 3 + ["acme"] * 3


def check_transport(shop: Any) -> None:
    """A client given a transport sends through it, and closes what it opened."""
    import httpx

    class Counting(httpx.AsyncBaseTransport):
        def __init__(self) -> None:
            self.sent = 0
            self.closed = False
            self.base = httpx.AsyncHTTPTransport()

        async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
            self.sent += 1
            return await self.base.handle_async_request(request)

        async def aclose(self) -> None:
            self.closed = True
            await self.base.aclose()

    async def calls() -> None:
        counting = Counting()
        async with shop.openapi.AsyncClient(transport=counting) as client:
            assert (await client.get_product("mug")).sku == "mug"
        async with shop.storefront.AsyncClient(transport=counting) as client:
            await client.products(["a"])
        assert counting.sent == 2 and counting.closed, vars(counting)
        try:
            shop.openapi.AsyncClient(http_client=httpx.AsyncClient(), transport=counting)
        except ValueError:
            pass
        else:
            raise AssertionError("a client took an http_client and a transport")

    asyncio.run(calls())


def check_clients_share_connections(shop: Any) -> None:
    """Clients with other settings share the SDK's connections, which
    closing one leaves open."""
    from encore.internal import clients

    async def calls() -> None:
        shared = clients.httpx_client()
        await shop.openapi.get_product("a")
        async with shop.openapi.AsyncClient(headers={"x-a": "1"}) as client:
            await client.get_product("b")
        await shop.openapi.AsyncClient(timeout=5.0).get_product("c")
        await shop.storefront.AsyncClient(headers={"x-b": "1"}).products(["d"])
        # The client is closed, as httpx's is; the connections are not.
        try:
            await client.get_product("e")
        except RuntimeError as error:
            assert "closed" in str(error)
        else:
            raise AssertionError("a closed client called")
        await shop.openapi.get_product("f")
        assert clients.httpx_client() is shared and not shared.is_closed

    start = len(requests)
    asyncio.run(calls())
    ports = {port for _, _, port in made_since(start)}
    assert len(ports) == 1, f"httpx calls used {len(ports)} connections"

    # gRPC's connections serve every loop.
    async def grpc_calls() -> None:
        await shop.grpc.shop_service.get_item(shop.grpc.GetItemRequest(sku="x"))
        await shop.grpc.AsyncClient(timeout=5.0).shop_service.get_item(
            shop.grpc.GetItemRequest(sku="y")
        )

    start = len(requests)
    for _ in range(3):
        asyncio.run(grpc_calls())
    ports = {port for _, _, port in made_since(start)}
    assert len(ports) == 1, f"gRPC calls used {len(ports)} connections"


def check_errors(shop: Any) -> None:
    """Every failed call raises a CallError."""
    from encore.clients import CallError, GraphQLRequestError, unless_not_found
    from encore.errs import ErrCode

    async def fails(call: Any) -> CallError:
        try:
            await call
        except CallError as error:
            return error
        raise AssertionError("the call did not fail")

    closed = f"http://127.0.0.1:{free_port()}"

    async def calls() -> None:
        # Encore's error body.
        e = await fails(shop.openapi.get_product("missing"))
        assert (e.code, e.message, e.status) == (
            ErrCode.NOT_FOUND,
            "no product missing",
            404,
        )
        # Not found as None, for a call for something that may not be there.
        assert await unless_not_found(shop.openapi.get_product("missing")) is None
        # Its code in either case, as Go's client reads it.
        e = await fails(shop.openapi.get_product("shouting"))
        assert e.code is ErrCode.PERMISSION_DENIED, e
        # Any other, by its status.
        e = await fails(shop.openapi.get_product("plain"))
        assert (e.code, e.status) == (ErrCode.NOT_FOUND, 404)
        assert "Not Found" in e.message
        # A header or body no request can carry.
        unencodable = shop.openapi.Product(sku=object(), name="x")  # type: ignore[arg-type]
        for call in [
            shop.openapi.get_product("x", headers={"x-tenant": "a\nb"}),
            shop.openapi.AsyncClient(headers={"a b": "x"}).get_product("x"),
            shop.openapi.create_product(unencodable),
        ]:
            e = await fails(call)
            assert (e.code, e.status) == (ErrCode.INVALID_ARGUMENT, 0), e
        # An answer that is not what the API says.
        for call in [
            shop.openapi.get_product("garbled"),
            shop.openapi.get_product("shapeless"),
            shop.storefront.products(["null"]),
        ]:
            e = await fails(call)
            assert (e.code, e.status) == (ErrCode.INTERNAL, 0), e
        # GraphQL errors.
        e = await fails(shop.storefront.fail())
        assert isinstance(e, GraphQLRequestError)
        assert (e.code, e.message) == (ErrCode.NOT_FOUND, "nope")
        assert e.errors[0]["message"] == "nope"
        # A gRPC status.
        e = await fails(
            shop.grpc.shop_service.get_item(shop.grpc.GetItemRequest(sku="missing"))
        )
        assert (e.code, e.message, e.status) == (
            ErrCode.NOT_FOUND,
            "no item missing",
            404,
        )
        # A bare error status, as a proxy answers: Encore's answers 502 when
        # the service can't be reached.
        for call, code, status in [
            (shop.openapi.get_product("unreachable"), ErrCode.UNAVAILABLE, 502),
            (shop.storefront.products(["unreachable"]), ErrCode.UNAVAILABLE, 502),
            (
                shop.openapi.get_product("request-timeout"),
                ErrCode.DEADLINE_EXCEEDED,
                408,
            ),
        ]:
            e = await fails(call)
            assert (e.code, e.status) == (code, status), e
        # No answer at all.
        for call in [
            shop.openapi.AsyncClient(closed).get_product("x"),
            shop.storefront.AsyncClient(closed).products(["x"]),
            shop.grpc.AsyncClient(closed).shop_service.get_item(
                shop.grpc.GetItemRequest(sku="x")
            ),
        ]:
            e = await fails(call)
            # No answer, so no status.
            assert (e.code, e.status) == (ErrCode.UNAVAILABLE, 0), e
        # Too slow, with the timeout in seconds for every kind.
        e = await fails(shop.openapi.AsyncClient(timeout=0.2).get_product("slow"))
        assert (e.code, e.status) == (ErrCode.DEADLINE_EXCEEDED, 0), e
        e = await fails(
            shop.grpc.AsyncClient(timeout=0.2).shop_service.get_item(
                shop.grpc.GetItemRequest(sku="slow")
            )
        )
        assert (e.code, e.status) == (ErrCode.DEADLINE_EXCEEDED, 0), e

    asyncio.run(calls())


def check_call_options(shop: Any) -> None:
    """Every call takes a timeout and headers of its own, over its client's."""
    from encore.clients import CLIENT_DEFAULT, CallError
    from encore.errs import ErrCode

    item = shop.grpc.GetItemRequest

    async def deadline_exceeded(call: Any) -> None:
        try:
            await call
        except CallError as error:
            assert error.code is ErrCode.DEADLINE_EXCEEDED, error
        else:
            raise AssertionError("the call did not time out")

    async def calls() -> None:
        # A call's timeout, through the module's functions and a client's.
        await asyncio.gather(
            deadline_exceeded(shop.openapi.get_product("slow", timeout=0.2)),
            deadline_exceeded(shop.storefront.products(["slow"], timeout=0.2)),
            deadline_exceeded(
                shop.grpc.shop_service.get_item(item(sku="slow"), timeout=0.2)
            ),
            deadline_exceeded(
                shop.openapi.AsyncClient().get_product("slow", timeout=0.2)
            ),
            # A limit on the whole call, which an answer that trickles in
            # passes one read at a time.
            deadline_exceeded(shop.openapi.get_product("drip", timeout=SLOW / 2)),
        )
        # It takes the place of the client's: a longer one, or None, no limit.
        short = {"timeout": 0.2}
        slow = await asyncio.gather(
            shop.openapi.AsyncClient(**short).get_product("slow", timeout=SLOW * 5),
            shop.openapi.AsyncClient(**short).get_product("slow", timeout=None),
            shop.storefront.AsyncClient(**short).products(["slow"], timeout=None),
            shop.grpc.AsyncClient(**short).shop_service.get_item(
                item(sku="slow"), timeout=None
            ),
            shop.openapi.AsyncClient(**short).get_product("drip", timeout=None),
        )
        assert [type(answer).__name__ for answer in slow] == [
            "Product",
            "Product",
            "ProductsResult",
            "Item",
            "Product",
        ], slow
        # Left out, or passed on as CLIENT_DEFAULT, it is the client's.
        await deadline_exceeded(
            shop.grpc.AsyncClient(**short).shop_service.get_item(
                item(sku="slow"), timeout=CLIENT_DEFAULT
            )
        )
        await deadline_exceeded(shop.storefront.AsyncClient(**short).products(["slow"]))

    asyncio.run(calls())

    # A call's headers win over its client's, whatever their case, and an
    # operation's own header parameters over both.
    async def headers() -> None:
        own = {"X-Tenant": "client", "x-kept": "1"}
        call = {"x-tenant": "call"}
        await shop.openapi.AsyncClient(headers=own).get_product("mug", headers=call)
        await shop.storefront.AsyncClient(headers=own).products(["a"], headers=call)
        await shop.grpc.AsyncClient(headers=own).shop_service.get_item(
            item(sku="x"), headers=call
        )
        await shop.openapi.list_products(x_tenant="parameter", headers=call)

    start = len(requests)
    asyncio.run(headers())
    made = made_since(start)
    assert [h.get("x-tenant") for _, h, _ in made] == ["call"] * 3 + ["parameter"], made
    assert [h.get("x-kept") for _, h, _ in made[:3]] == ["1"] * 3, made

    # A spec's own parameter named like an option is renamed: timeout2.
    async def renamed() -> None:
        listed = await shop.openapi.list_products(limit=1, timeout2=7)
        assert [p.name for p in listed] == ["limit=1&timeout=7"], listed
        products = (await shop.storefront.products(["a"], timeout2=7)).products
        assert [p.name for p in products] == ["Name a timeout=7"], products

    asyncio.run(renamed())


def check_streams(shop: Any) -> None:
    """Server streams are async iterators; client streams take async iterables."""
    import pyqwest

    async def items(*skus: str) -> Any:
        for sku in skus:
            yield shop.grpc.Item(sku=sku)

    async def ping_pong(service: Any) -> list[str]:
        """A bidi stream that sends each message once the last one's answer came."""
        answered: asyncio.Queue[None] = asyncio.Queue()

        async def requests() -> Any:
            yield shop.grpc.Item(sku="x")
            await answered.get()
            yield shop.grpc.Item(sku="y")

        got = []
        async for reply in service.echo(requests()):
            got.append(reply.sku)
            answered.put_nowait(None)
        return got

    async def calls() -> None:
        watched = [
            i.sku
            async for i in shop.grpc.shop_service.watch(
                shop.grpc.WatchRequest(skus=["a", "b"])
            )
        ]
        assert watched == ["a", "b"]
        count = await shop.grpc.shop_service.upload(items("a", "b", "c"))
        assert count.count == 3
        # Bidi streams through the shared connections, which speak HTTP/2 to
        # an http URL: with every message sent at once, and one at a time.
        echo = shop.grpc.shop_service.echo(items("x", "y"))
        assert [i.sku async for i in echo] == ["x", "y"]
        assert await asyncio.wait_for(ping_pong(shop.grpc.shop_service), 10) == [
            "x",
            "y",
        ]
        # And through a client of one's own.
        h2 = pyqwest.Client(
            pyqwest.HTTPTransport(http_version=pyqwest.HTTPVersion.HTTP2)
        )
        own = shop.grpc.AsyncClient(http_client=h2).shop_service
        assert await asyncio.wait_for(ping_pong(own), 10) == ["x", "y"]

    asyncio.run(calls())


def check_cancellation(shop: Any) -> None:
    """Cancelling the task making a call fails it with CANCELED, as connectrpc
    has it: a CallError, which a timeout around the call does not take for
    its own."""
    from encore.errs import ErrCode
    from encore.clients import CallError

    item = shop.grpc.GetItemRequest(sku="slow")

    async def calls() -> None:
        task = asyncio.current_task()
        assert task is not None
        for call in [
            lambda: shop.grpc.shop_service.get_item(item),
            lambda: shop.grpc.shop_service.upload(items_after(SLOW, "a")),
        ]:
            # A timeout around the call.
            try:
                async with asyncio.timeout(0.2):
                    await call()
            except CallError as error:
                assert error.code is ErrCode.CANCELED, error
            else:
                raise AssertionError("the call did not fail")
            assert task.cancelling() == 0
            # The task cancelled.
            calling = asyncio.create_task(call())
            await asyncio.sleep(0.1)
            calling.cancel()
            try:
                await calling
            except CallError as error:
                assert (error.code, error.status) == (ErrCode.CANCELED, 0), error
                assert isinstance(error.__cause__, asyncio.CancelledError), error
            else:
                raise AssertionError("the call was not cancelled")

    asyncio.run(calls())


async def items_after(delay: float, *skus: str) -> Any:
    from encore_gen.clients.shop import grpc

    await asyncio.sleep(delay)
    for sku in skus:
        yield grpc.Item(sku=sku)


def check_stream_deadlines(shop: Any) -> None:
    """A call's timeout is connectrpc's, applied to each read: the caller's own
    work between messages is not cancelled, and the stream ends with
    DEADLINE_EXCEEDED at the read after it."""
    from encore.errs import ErrCode
    from encore.clients import CallError

    watch = shop.grpc.shop_service.watch
    request = shop.grpc.WatchRequest

    async def read(stream: Any, work: float = 0) -> list[str]:
        got = []
        try:
            async for i in stream:
                got.append(i.sku)
                if work:
                    # The caller's own: not the stream's to cancel.
                    await asyncio.sleep(work)
        except CallError as error:
            assert (error.code, error.status) == (ErrCode.DEADLINE_EXCEEDED, 0), error
            got.append("deadline")
        return got

    async def calls() -> None:
        task = asyncio.current_task()
        assert task is not None
        pause = request(skus=["a", "b", "c"], pause_ms=int(SLOW * 1000))
        start = loop_time()
        assert await read(watch(pause, timeout=0.3)) == ["a", "deadline"]
        assert loop_time() - start < SLOW, "the deadline did not end the stream"
        assert task.cancelling() == 0
        # What a read holds arrives past the deadline: "b" may come with "a".
        got = await read(watch(request(skus=["a", "b"]), timeout=0.3), work=0.5)
        assert got in (["a", "deadline"], ["a", "b", "deadline"]), got
        assert task.cancelling() == 0
        # A bidi stream's, waiting for an answer.
        stalled = shop.grpc.shop_service.echo(items_after(SLOW, "x"), timeout=0.3)
        assert await read(stalled) == ["deadline"]
        assert task.cancelling() == 0

    asyncio.run(calls())


def loop_time() -> float:
    return asyncio.get_running_loop().time()


def check_request_errors(shop: Any) -> None:
    """What the caller's requests raise fails the call with UNAVAILABLE, that
    exception its cause; so does a request protobuf-py cannot encode, as
    connectrpc has them."""
    from encore.errs import ErrCode
    from encore.clients import CallError

    grpc = shop.grpc

    class Boom(Exception):
        pass

    async def failing() -> Any:
        yield grpc.Item(sku="a")
        raise Boom("the caller's")

    async def unencodable() -> Any:
        yield grpc.Item(sku=object())  # type: ignore[arg-type]

    async def calls() -> None:
        for call, cause in [
            (lambda: grpc.shop_service.upload(failing()), Boom),
            (lambda: drain(grpc.shop_service.echo(failing())), Boom),
            (
                lambda: grpc.shop_service.get_item(grpc.GetItemRequest(sku=7)),  # type: ignore[arg-type]
                TypeError,
            ),
            (lambda: grpc.shop_service.upload(unencodable()), TypeError),
            (lambda: drain(grpc.shop_service.echo(unencodable())), TypeError),
        ]:
            try:
                await call()
            except CallError as error:
                assert (error.code, error.status) == (ErrCode.UNAVAILABLE, 0), error
                assert isinstance(error.__cause__, cause), error.__cause__
            else:
                raise AssertionError("the call did not fail")

    asyncio.run(calls())


async def drain(stream: Any) -> None:
    async for _ in stream:
        pass


def check_response_info(shop: Any) -> None:
    """Every generated client kind populates ResponseInfo on success, errors, and streams."""
    from encore.errs import ErrCode
    from encore.clients import CallError, GraphQLRequestError, ResponseInfo

    async def calls() -> None:
        info = ResponseInfo()

        # OpenAPI success
        product = await shop.openapi.get_product("mug", response_info=info)
        assert product.sku == "mug"
        assert info.status == 200
        assert info.headers["content-type"] == "application/json"
        assert len(info.trailers) == 0

        # OpenAPI error still captures status & headers
        try:
            await shop.openapi.get_product("missing", response_info=info)
        except CallError as error:
            assert error.code is ErrCode.NOT_FOUND
        else:
            raise AssertionError("expected 404 CallError")
        assert info.status == 404
        assert info.headers["content-type"] == "application/json"

        # GraphQL success, raw execute & GraphQL error
        res = await shop.storefront.products(["a"], response_info=info)
        assert [p.sku for p in res.products] == ["a"]
        assert info.status == 200
        assert info.headers["content-type"] == "application/json"

        raw = await shop.storefront.execute(
            "query Products($skus: [String!]!) { products(skus: $skus) { sku name } }",
            {"skus": ["z"]},
            response_info=info,
        )
        assert raw["products"] == [{"sku": "z", "name": "Name z"}]
        assert info.status == 200

        try:
            await shop.storefront.fail(response_info=info)
        except GraphQLRequestError:
            pass
        else:
            raise AssertionError("expected GraphQLRequestError")
        assert info.status == 200
        assert info.headers["content-type"] == "application/json"

        # gRPC unary success & error
        item = await shop.grpc.shop_service.get_item(
            shop.grpc.GetItemRequest(sku="mug"),
            response_info=info,
        )
        assert item.sku == "mug"
        assert info.status == 200
        assert "application/grpc" in info.headers.get("content-type", "")
        assert info.trailers.get("grpc-status") == "0"

        try:
            await shop.grpc.shop_service.get_item(
                shop.grpc.GetItemRequest(sku="missing"),
                response_info=info,
            )
        except CallError as error:
            assert error.code is ErrCode.NOT_FOUND
        else:
            raise AssertionError("expected NOT_FOUND CallError")
        assert info.status == 200

        # gRPC server stream
        seen: list[str] = []
        async for it in shop.grpc.shop_service.watch(
            shop.grpc.WatchRequest(skus=["x", "y"]),
            response_info=info,
        ):
            assert info.status == 200
            assert "application/grpc" in info.headers.get("content-type", "")
            seen.append(it.sku)
        assert seen == ["x", "y"]
        assert info.trailers.get("grpc-status") == "0"

    asyncio.run(calls())


def check_unknown_service() -> None:
    """A client imports where its service is unknown: the base URL is looked
    up on the first call, which raises as `encore.env.service` does, since
    Encore gives a service every service it has clients of."""
    from encore_gen.clients import ghost

    try:
        asyncio.run(ghost.openapi.get_product("x"))
    except RuntimeError as error:
        assert "unknown service 'ghost'" in str(error), error
    else:
        raise AssertionError("a call to an unknown service did not fail")


def check_missing_library() -> None:
    """A module whose library is missing says what it needs; the others
    still import."""
    script = textwrap.dedent("""
        import sys

        class Missing:
            def find_spec(self, name, path=None, target=None):
                if name.split(".")[0] == "connectrpc":
                    raise ModuleNotFoundError(f"No module named {name!r}", name=name)

        sys.meta_path.insert(0, Missing())
        from encore_gen.clients import shop

        shop.openapi
        try:
            shop.grpc
        except ImportError as error:
            assert "shop.grpc needs connectrpc 0.13 and protobuf-py 0.7" in str(error), error
            assert "pip install 'encore-dev[grpc]'" in str(error), error
        else:
            raise AssertionError("shop.grpc imported without connectrpc")
        """)
    result = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, text=True, timeout=60
    )
    assert result.returncode == 0, result.stdout + result.stderr


if __name__ == "__main__":
    main()
