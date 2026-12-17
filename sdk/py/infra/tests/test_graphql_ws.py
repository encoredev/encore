"""Tests for encore.internal.graphql_ws (graphql-transport-ws client)."""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import struct
from typing import Any

import pytest

from encore.errs import ErrCode
from encore.internal import graphql_ws
from encore.internal.clients import graphql_subscribe
from encore.clients import CallError, GraphQLRequestError, ResponseInfo

_WS_GUID = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def _server_frame(opcode: int, payload: bytes) -> bytes:
    header = bytearray([0x80 | opcode])
    length = len(payload)
    if length < 126:
        header.append(length)
    elif length < 65536:
        header.append(126)
        header.extend(struct.pack("!H", length))
    else:
        header.append(127)
        header.extend(struct.pack("!Q", length))
    return bytes(header) + payload


async def _read_client_frame(reader: asyncio.StreamReader) -> tuple[int, bytes]:
    head = await reader.readexactly(2)
    opcode = head[0] & 0x0F
    masked = bool(head[1] & 0x80)
    length = head[1] & 0x7F
    if length == 126:
        length = struct.unpack("!H", await reader.readexactly(2))[0]
    elif length == 127:
        length = struct.unpack("!Q", await reader.readexactly(8))[0]
    mask = await reader.readexactly(4) if masked else b"\x00\x00\x00\x00"
    payload = await reader.readexactly(length) if length else b""
    if masked:
        payload = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
    return opcode, payload


@pytest.mark.parametrize(
    "size", [0, 1, 2, 3, 4, 125, 126, 1023, 1024, 1025, 1026, 1027, 65535, 65536]
)
async def test_masked_frame(size: int) -> None:
    payload = (bytes(range(256)) * ((size + 255) // 256))[:size]
    frame = graphql_ws._encode_frame(2, payload)
    assert frame[1] & 0x80

    # Decode once with the independent test server and once with the client.
    reader = asyncio.StreamReader()
    reader.feed_data(frame + frame)
    reader.feed_eof()
    assert await _read_client_frame(reader) == (2, payload)
    assert await graphql_ws._read_frame(reader) == (True, 2, payload)
    assert reader.at_eof()


async def _handle_ws(
    reader: asyncio.StreamReader, writer: asyncio.StreamWriter
) -> None:
    try:
        raw_head = await reader.readuntil(b"\r\n\r\n")
        lines = raw_head.decode("latin-1").split("\r\n")
        headers: dict[str, str] = {}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()

        if headers.get("x-reject") == "401":
            body = b'{"code":"unauthenticated","message":"bad token"}'
            writer.write(
                b"HTTP/1.1 401 Unauthorized\r\n"
                b"Content-Type: application/json\r\n"
                + f"Content-Length: {len(body)}\r\n".encode("ascii")
                + b"\r\n"
                + body
            )
            await writer.drain()
            return

        assert headers.get("sec-websocket-protocol") == "graphql-transport-ws"
        key = headers["sec-websocket-key"]
        accept = base64.b64encode(
            hashlib.sha1(key.encode("ascii") + _WS_GUID).digest()
        ).decode("ascii")
        writer.write(
            (
                "HTTP/1.1 101 Switching Protocols\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                f"Sec-WebSocket-Accept: {accept}\r\n"
                "Sec-WebSocket-Protocol: graphql-transport-ws\r\n"
                "X-GQL-Sub: ok\r\n\r\n"
            ).encode("latin-1")
        )
        await writer.drain()

        # 1. connection_init -> ping -> pong -> connection_ack
        _, raw_init = await _read_client_frame(reader)
        assert json.loads(raw_init)["type"] == "connection_init"
        writer.write(_server_frame(0x1, b'{"type":"ping"}'))
        await writer.drain()
        _, raw_pong = await _read_client_frame(reader)
        assert json.loads(raw_pong)["type"] == "pong"
        writer.write(_server_frame(0x1, b'{"type":"connection_ack"}'))
        await writer.drain()

        # 2. subscribe
        _, raw_sub = await _read_client_frame(reader)
        sub: dict[str, Any] = json.loads(raw_sub)
        assert sub["type"] == "subscribe"
        sub_id = sub["id"]
        if sub["payload"]["variables"].get("fail"):
            err_msg = json.dumps(
                {
                    "type": "error",
                    "id": sub_id,
                    "payload": [
                        {
                            "message": "denied",
                            "extensions": {"code": "PERMISSION_DENIED"},
                        }
                    ],
                }
            ).encode("utf-8")
            writer.write(_server_frame(0x1, err_msg))
            await writer.drain()
            return

        for tick in (1, 2):
            nxt = json.dumps(
                {"type": "next", "id": sub_id, "payload": {"data": {"tick": tick}}}
            ).encode("utf-8")
            writer.write(_server_frame(0x1, nxt))
            await writer.drain()
        done = json.dumps({"type": "complete", "id": sub_id}).encode("utf-8")
        writer.write(_server_frame(0x1, done))
        await writer.drain()
    finally:
        writer.close()
        await writer.wait_closed()


async def test_graphql_subscribe_streams_and_errors() -> None:
    server = await asyncio.start_server(_handle_ws, "127.0.0.1", 0)
    port = server.sockets[0].getsockname()[1]
    base_url = f"http://127.0.0.1:{port}"

    async with server:
        # Happy path + ResponseInfo
        info = ResponseInfo()
        ticks: list[int] = []
        async for item in graphql_subscribe(
            base_url,
            "/graphql",
            "subscription OnTick { tick }",
            {},
            response_info=info,
        ):
            ticks.append(item["tick"])
        assert ticks == [1, 2]
        assert info.status == 101
        assert info.headers["x-gql-sub"] == "ok"

        # GraphQL error -> GraphQLRequestError
        with pytest.raises(GraphQLRequestError) as exc_info:
            async for _ in graphql_subscribe(
                base_url,
                "/graphql",
                "subscription OnTick($fail: Boolean) { tick }",
                {"fail": True},
            ):
                pass
        assert exc_info.value.code is ErrCode.PERMISSION_DENIED
        assert exc_info.value.errors[0]["message"] == "denied"

        # HTTP rejection -> CallError + ResponseInfo
        err_info = ResponseInfo()
        with pytest.raises(CallError) as http_exc:
            async for _ in graphql_subscribe(
                base_url,
                "/graphql",
                "subscription OnTick { tick }",
                {},
                headers={"X-Reject": "401"},
                response_info=err_info,
            ):
                pass
        assert http_exc.value.code is ErrCode.UNAUTHENTICATED
        assert http_exc.value.status == 401
        assert err_info.status == 401


@pytest.mark.parametrize(
    "bad_headers",
    [
        {"X-Test": "ok\r\nX-Injected: evil"},
        {"X-Test": "ok\nX-Injected: evil"},
        {"X-Test": "ok\x00null"},
        {"X-Test": "non-latin1-\u2603"},
        {"X-Bad\r\nName": "value"},
        {"Bad Name": "value"},
        {"": "value"},
    ],
)
async def test_graphql_subscribe_rejects_invalid_headers(
    bad_headers: dict[str, str],
) -> None:
    with pytest.raises(CallError) as exc_info:
        async for _ in graphql_subscribe(
            "http://127.0.0.1:1",
            "/graphql",
            "subscription OnTick { tick }",
            {},
            headers=bad_headers,
        ):
            pass
    assert exc_info.value.code is ErrCode.INVALID_ARGUMENT


async def test_graphql_subscribe_merges_headers_case_insensitively() -> None:
    seen_auth: list[str] = []

    async def handle(
        reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        try:
            raw_head = await reader.readuntil(b"\r\n\r\n")
            lines = raw_head.decode("latin-1").split("\r\n")
            ws_key = ""
            for line in lines[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    if k.strip().lower() == "authorization":
                        seen_auth.append(v.strip())
                    if k.strip().lower() == "sec-websocket-key":
                        ws_key = v.strip()
            accept = base64.b64encode(
                hashlib.sha1(ws_key.encode("ascii") + _WS_GUID).digest()
            ).decode("ascii")
            writer.write(
                (
                    "HTTP/1.1 101 Switching Protocols\r\n"
                    "Upgrade: websocket\r\n"
                    "Connection: Upgrade\r\n"
                    f"Sec-WebSocket-Accept: {accept}\r\n"
                    "Sec-WebSocket-Protocol: graphql-transport-ws\r\n\r\n"
                ).encode("latin-1")
            )
            await writer.drain()
            _, _ = await _read_client_frame(reader)
            writer.write(_server_frame(0x1, b'{"type":"connection_ack"}'))
            await writer.drain()
            _, raw_sub = await _read_client_frame(reader)
            sub_id = json.loads(raw_sub)["id"]
            writer.write(
                _server_frame(
                    0x1,
                    json.dumps({"type": "complete", "id": sub_id}).encode("utf-8"),
                )
            )
            await writer.drain()
        finally:
            writer.close()
            await writer.wait_closed()

    server = await asyncio.start_server(handle, "127.0.0.1", 0)
    port = server.sockets[0].getsockname()[1]
    async with server:
        async for _ in graphql_subscribe(
            f"http://127.0.0.1:{port}",
            "/graphql",
            "subscription OnTick { tick }",
            {},
            headers={"Authorization": "Bearer old", "authorization": "Bearer new"},
        ):
            pass
    assert seen_auth == ["Bearer new"]
