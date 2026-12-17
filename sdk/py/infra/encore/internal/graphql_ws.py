"""Zero-dependency asyncio `graphql-transport-ws` client for generated GraphQL subscriptions.

Internal to generated client code: application code should import error types
from [encore.clients]. This API may change alongside the client generator.
"""

from __future__ import annotations

import asyncio
import base64
import functools
import hashlib
import json
import os
import re
import ssl
import struct
from typing import Any, AsyncIterator, Mapping, Optional
from urllib.parse import urlsplit

from ..errs import ErrCode
from ..clients import (
    CallError,
    GraphQLRequestError,
    ResponseInfo,
    _propagate,
)

_WS_GUID = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
_GRAPHQL_WS_PROTOCOL = "graphql-transport-ws"
_SUBSCRIPTION_ID = "1"
_MAX_MESSAGE_SIZE = 64 * 1024 * 1024  # 64 MiB
_MAX_CONTROL_FRAME_SIZE = 125
# RFC 7230 token (tchar) for HTTP header field names.
_HEADER_NAME_RE = re.compile(r"^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$")


def _validate_header(name: str, value: str) -> None:
    if not _HEADER_NAME_RE.match(name):
        raise CallError(
            ErrCode.INVALID_ARGUMENT, f"invalid websocket header name: {name!r}", 0
        )
    for ch in value:
        code = ord(ch)
        if (
            ch in ("\r", "\n")
            or (code < 0x20 and ch != "\t")
            or code == 0x7F
            or code > 0xFF
        ):
            raise CallError(
                ErrCode.INVALID_ARGUMENT,
                f"invalid websocket header value for {name!r}",
                0,
            )


_OP_CONT = 0x0
_OP_TEXT = 0x1
_OP_BINARY = 0x2
_OP_CLOSE = 0x8
_OP_PING = 0x9
_OP_PONG = 0xA

_STATUS_CODES: dict[int, ErrCode] = {
    400: ErrCode.INVALID_ARGUMENT,
    401: ErrCode.UNAUTHENTICATED,
    403: ErrCode.PERMISSION_DENIED,
    404: ErrCode.NOT_FOUND,
    408: ErrCode.DEADLINE_EXCEEDED,
    409: ErrCode.ALREADY_EXISTS,
    429: ErrCode.RESOURCE_EXHAUSTED,
    499: ErrCode.CANCELED,
    500: ErrCode.INTERNAL,
    501: ErrCode.UNIMPLEMENTED,
    502: ErrCode.UNAVAILABLE,
    503: ErrCode.UNAVAILABLE,
    504: ErrCode.DEADLINE_EXCEEDED,
}


def _code_from_str(name: object) -> Optional[ErrCode]:
    if not isinstance(name, str):
        return None
    try:
        return ErrCode(name.lower())
    except ValueError:
        return None


def _graphql_error(errors: Any) -> GraphQLRequestError:
    raw = errors if isinstance(errors, list) else [errors]
    items: list[dict[str, Any]] = [
        item if isinstance(item, dict) else {"message": str(item)} for item in raw
    ]
    code = ErrCode.UNKNOWN
    if items:
        ext = items[0].get("extensions")
        if isinstance(ext, dict):
            parsed = _code_from_str(ext.get("code"))
            if parsed is not None:
                code = parsed
    message = "; ".join(
        item["message"] for item in items if isinstance(item.get("message"), str)
    )
    return GraphQLRequestError(code, message, items)


def _http_error(status: int, body: bytes) -> CallError:
    code = _STATUS_CODES.get(status, ErrCode.UNKNOWN)
    message = body.decode("utf-8", errors="replace").strip()
    try:
        parsed = json.loads(body)
    except ValueError:
        parsed = None
    if isinstance(parsed, dict):
        parsed_code = _code_from_str(parsed.get("code"))
        if parsed_code is not None:
            code = parsed_code
        if isinstance(parsed.get("message"), str) and parsed["message"]:
            message = parsed["message"]
    if not message:
        message = f"HTTP {status}"
    return CallError(code, message, status)


def _shown_url(url: str) -> str:
    parts = urlsplit(url)
    host = parts.hostname or ""
    if ":" in host:
        host = f"[{host}]"
    netloc = f"{host}:{parts.port}" if parts.port is not None else host
    return f"{parts.scheme}://{netloc}{parts.path}"


def _build_ssl_context() -> ssl.SSLContext:
    ctx = ssl.create_default_context()
    ca_file = os.environ.get("SSL_CERT_FILE")
    ca_dir = os.environ.get("SSL_CERT_DIR")
    if ca_file or ca_dir:
        ctx.load_verify_locations(
            cafile=ca_file if ca_file and os.path.isfile(ca_file) else None,
            capath=ca_dir if ca_dir and os.path.isdir(ca_dir) else None,
        )
    return ctx


@functools.cache
def _xor_table(key: int) -> bytes:
    # At most 256 tables, shared across frames regardless of the random mask.
    return bytes(i ^ key for i in range(256))


def _apply_mask(payload: bytes, mask: bytes) -> bytes:
    size = len(payload)
    if size < 1024:
        # XOR short frames in one operation without building translation tables.
        key = (mask * ((size + 3) // 4))[:size]
        value = int.from_bytes(payload, "little") ^ int.from_bytes(key, "little")
        return value.to_bytes(size, "little")

    # For larger frames, avoid large integers and a payload-sized key.
    # Each byte of the four-byte mask applies to every fourth byte.
    data = bytearray(payload)
    for i, key in enumerate(mask):
        data[i::4] = data[i::4].translate(_xor_table(key))
    return bytes(data)


def _encode_frame(opcode: int, payload: bytes) -> bytes:
    mask = os.urandom(4)
    length = len(payload)
    header = bytearray()
    header.append(0x80 | (opcode & 0x0F))
    if length < 126:
        header.append(0x80 | length)
    elif length < 65536:
        header.append(0x80 | 126)
        header.extend(struct.pack("!H", length))
    else:
        header.append(0x80 | 127)
        header.extend(struct.pack("!Q", length))
    header.extend(mask)
    masked = _apply_mask(payload, mask)
    return bytes(header) + masked


async def _send_text(writer: asyncio.StreamWriter, text: str) -> None:
    writer.write(_encode_frame(_OP_TEXT, text.encode("utf-8")))
    await writer.drain()


async def _send_close(writer: asyncio.StreamWriter, code: int = 1000) -> None:
    writer.write(_encode_frame(_OP_CLOSE, struct.pack("!H", code)))
    await writer.drain()


async def _read_frame(
    reader: asyncio.StreamReader,
) -> tuple[bool, int, bytes]:
    head = await reader.readexactly(2)
    b1, b2 = head[0], head[1]
    fin = bool(b1 & 0x80)
    opcode = b1 & 0x0F
    masked = bool(b2 & 0x80)
    length = b2 & 0x7F
    if length == 126:
        length = struct.unpack("!H", await reader.readexactly(2))[0]
    elif length == 127:
        length = struct.unpack("!Q", await reader.readexactly(8))[0]
    if opcode >= 0x8 and length > _MAX_CONTROL_FRAME_SIZE:
        raise CallError(
            ErrCode.INTERNAL, "websocket control frame exceeds 125 bytes", 0
        )
    if length > _MAX_MESSAGE_SIZE:
        raise CallError(
            ErrCode.RESOURCE_EXHAUSTED,
            f"websocket frame exceeds maximum size ({_MAX_MESSAGE_SIZE} bytes)",
            0,
        )
    mask = await reader.readexactly(4) if masked else None
    payload = await reader.readexactly(length) if length else b""
    if mask is not None:
        payload = _apply_mask(payload, mask)
    return fin, opcode, payload


async def _read_message(
    reader: asyncio.StreamReader,
    writer: asyncio.StreamWriter,
) -> tuple[str, Any]:
    """Read one logical WebSocket message, handling pings and fragmentation.

    Returns ``("text", str)`` or ``("close", (code, reason))``.
    """
    fragments: Optional[bytearray] = None
    first_opcode = 0
    while True:
        try:
            fin, opcode, payload = await _read_frame(reader)
        except (asyncio.IncompleteReadError, ConnectionError, OSError) as err:
            raise CallError(
                ErrCode.UNAVAILABLE,
                f"the subscription's connection was lost: {err}",
                0,
            ) from err

        if opcode == _OP_PING:
            writer.write(_encode_frame(_OP_PONG, payload))
            await writer.drain()
            continue
        if opcode == _OP_PONG:
            continue
        if opcode == _OP_CLOSE:
            code = 1005
            reason = ""
            if len(payload) >= 2:
                code = struct.unpack("!H", payload[:2])[0]
                reason = payload[2:].decode("utf-8", errors="replace")
            return ("close", (code, reason))

        if opcode == _OP_CONT:
            if fragments is None:
                raise CallError(
                    ErrCode.INTERNAL, "unexpected websocket continuation frame", 0
                )
            if len(fragments) + len(payload) > _MAX_MESSAGE_SIZE:
                raise CallError(
                    ErrCode.RESOURCE_EXHAUSTED,
                    f"websocket message exceeds maximum size ({_MAX_MESSAGE_SIZE} bytes)",
                    0,
                )
            fragments.extend(payload)
            if fin:
                data = bytes(fragments)
                fragments = None
                if first_opcode == _OP_TEXT:
                    return ("text", data.decode("utf-8", errors="replace"))
                return ("text", data.decode("utf-8", errors="replace"))
        elif opcode in (_OP_TEXT, _OP_BINARY):
            if fin:
                return ("text", payload.decode("utf-8", errors="replace"))
            first_opcode = opcode
            fragments = bytearray(payload)


async def graphql_subscribe(
    base_url: str,
    path: str,
    query: str,
    variables: dict[str, Any],
    headers: Optional[Mapping[str, str]] = None,
    timeout: Optional[float] = None,
    response_info: Optional[ResponseInfo] = None,
) -> AsyncIterator[dict[str, Any]]:
    """Execute a GraphQL subscription over ``graphql-transport-ws``.

    Yields the decoded ``data`` dict for each ``next`` message, completes when
    the server sends ``complete``, and raises :class:`GraphQLRequestError` or
    :class:`CallError` on protocol/GraphQL/transport errors.
    """
    if response_info is not None:
        response_info._reset()

    full_url = f"{base_url.rstrip('/')}{path}"
    parts = urlsplit(full_url)
    scheme = parts.scheme.lower()
    if scheme in ("https", "wss"):
        use_tls = True
        default_port = 443
        http_url = f"https://{parts.netloc}{parts.path}"
    elif scheme in ("http", "ws"):
        use_tls = False
        default_port = 80
        http_url = f"http://{parts.netloc}{parts.path}"
    else:
        raise CallError(
            ErrCode.INVALID_ARGUMENT, f"unsupported URL scheme: {parts.scheme!r}", 0
        )

    host = parts.hostname
    if not host:
        raise CallError(
            ErrCode.INVALID_ARGUMENT,
            f"invalid websocket URL: {_shown_url(full_url)}",
            0,
        )
    port = parts.port if parts.port is not None else default_port
    req_target = parts.path or "/"
    if parts.query:
        req_target = f"{req_target}?{parts.query}"
    if any(
        ch in ("\r", "\n", " ") or ord(ch) < 0x20 or ord(ch) >= 0x7F
        for ch in req_target
    ):
        raise CallError(
            ErrCode.INVALID_ARGUMENT,
            f"invalid websocket URL: {_shown_url(full_url)}",
            0,
        )

    req_headers: dict[str, str] = {}
    seen_lower: dict[str, str] = {}
    if headers:
        for k, v in headers.items():
            kl = k.lower()
            prev = seen_lower.get(kl)
            if prev is not None and prev != k:
                del req_headers[prev]
            seen_lower[kl] = k
            req_headers[k] = v
    _propagate.prepare(http_url, req_headers)

    ws_key = base64.b64encode(os.urandom(16)).decode("ascii")
    expected_accept = base64.b64encode(
        hashlib.sha1(ws_key.encode("ascii") + _WS_GUID).digest()
    ).decode("ascii")

    host_header = f"[{host}]" if ":" in host else host
    if port != default_port:
        host_header = f"{host_header}:{port}"

    lines = [
        f"GET {req_target} HTTP/1.1",
        f"Host: {host_header}",
        "Upgrade: websocket",
        "Connection: Upgrade",
        f"Sec-WebSocket-Key: {ws_key}",
        "Sec-WebSocket-Version: 13",
        f"Sec-WebSocket-Protocol: {_GRAPHQL_WS_PROTOCOL}",
    ]
    reserved = {
        "host",
        "upgrade",
        "connection",
        "sec-websocket-key",
        "sec-websocket-version",
        "sec-websocket-protocol",
    }
    for k, v in req_headers.items():
        _validate_header(k, v)
        if k.lower() not in reserved:
            lines.append(f"{k}: {v}")
    handshake_bytes = ("\r\n".join(lines) + "\r\n\r\n").encode("latin-1")

    sub_msg = json.dumps(
        {
            "type": "subscribe",
            "id": _SUBSCRIPTION_ID,
            "payload": {"query": query, "variables": variables},
        },
        allow_nan=False,
    )

    writer: Optional[asyncio.StreamWriter] = None

    async def _connect_and_handshake() -> tuple[
        asyncio.StreamReader, asyncio.StreamWriter
    ]:
        nonlocal writer
        ssl_ctx = _build_ssl_context() if use_tls else None
        try:
            reader, w = await asyncio.open_connection(
                host, port, ssl=ssl_ctx, server_hostname=host if use_tls else None
            )
        except OSError as err:
            raise CallError(
                ErrCode.UNAVAILABLE,
                f"GET {_shown_url(full_url)}: {err}",
                0,
            ) from err
        writer = w
        w.write(handshake_bytes)
        await w.drain()

        # Read HTTP upgrade response headers.
        raw_head = await reader.readuntil(b"\r\n\r\n")
        head_lines = raw_head.decode("latin-1").split("\r\n")
        status_parts = head_lines[0].split(" ", 2)
        if len(status_parts) < 2 or not status_parts[1].isdigit():
            raise CallError(
                ErrCode.UNAVAILABLE,
                f"invalid websocket handshake response from {_shown_url(full_url)}",
                0,
            )
        status = int(status_parts[1])
        resp_headers: list[tuple[str, str]] = []
        resp_map: dict[str, str] = {}
        for line in head_lines[1:]:
            if not line or ":" not in line:
                continue
            k, v = line.split(":", 1)
            k, v = k.strip(), v.strip()
            resp_headers.append((k, v))
            resp_map[k.lower()] = v
        if response_info is not None:
            response_info._set_headers(status, resp_headers)

        if status != 101:
            body = b""
            cl = resp_map.get("content-length")
            if cl and cl.isdigit():
                body = await reader.readexactly(min(int(cl), 65536))
            raise _http_error(status, body)

        if resp_map.get("sec-websocket-accept") != expected_accept:
            raise CallError(
                ErrCode.UNAVAILABLE,
                f"invalid Sec-WebSocket-Accept from {_shown_url(full_url)}",
                0,
            )

        # graphql-transport-ws handshake: connection_init -> connection_ack.
        await _send_text(w, '{"type":"connection_init"}')
        while True:
            kind, value = await _read_message(reader, w)
            if kind == "close":
                _, reason = value
                detail = (
                    f"graphql subscription handshake closed: {reason}"
                    if reason
                    else "connection closed during graphql-ws handshake"
                )
                raise CallError(ErrCode.UNAVAILABLE, detail, 0)
            try:
                msg = json.loads(value)
            except ValueError as err:
                raise CallError(
                    ErrCode.INTERNAL, f"decoding graphql-ws message: {err}", 0
                ) from err
            msg_type = msg.get("type") if isinstance(msg, dict) else None
            if msg_type == "connection_ack":
                break
            if msg_type == "ping":
                await _send_text(w, '{"type":"pong"}')

        await _send_text(w, sub_msg)
        return reader, w

    completed = False
    try:
        try:
            coro = _connect_and_handshake()
            if timeout is not None:
                reader, writer = await asyncio.wait_for(coro, timeout=timeout)
            else:
                reader, writer = await coro
        except asyncio.TimeoutError as err:
            raise CallError(
                ErrCode.DEADLINE_EXCEEDED,
                f"GET {_shown_url(full_url)}: timed out",
                0,
            ) from err

        while True:
            kind, value = await _read_message(reader, writer)
            if kind == "close":
                code, reason = value
                completed = True
                if code in (1000, 1005):
                    return
                detail = (
                    f"the service closed the subscription: {reason}"
                    if reason
                    else f"the service closed the subscription ({code})"
                )
                raise CallError(ErrCode.UNAVAILABLE, detail, 0)

            try:
                msg = json.loads(value)
            except ValueError as err:
                raise CallError(
                    ErrCode.INTERNAL, f"decoding graphql-ws message: {err}", 0
                ) from err
            if not isinstance(msg, dict):
                continue
            msg_type = msg.get("type")
            if msg_type == "next":
                if msg.get("id") != _SUBSCRIPTION_ID:
                    continue
                payload = msg.get("payload")
                if not isinstance(payload, dict):
                    raise CallError(
                        ErrCode.UNKNOWN,
                        "graphql: subscription next message has neither data nor errors",
                        0,
                    )
                errors = payload.get("errors")
                if errors:
                    raise _graphql_error(errors)
                data = payload.get("data")
                if data is None:
                    raise CallError(
                        ErrCode.UNKNOWN,
                        "graphql: subscription next message has neither data nor errors",
                        0,
                    )
                yield data
            elif msg_type == "error":
                if msg.get("id") != _SUBSCRIPTION_ID:
                    continue
                raise _graphql_error(msg.get("payload"))
            elif msg_type == "complete":
                if msg.get("id") != _SUBSCRIPTION_ID:
                    continue
                completed = True
                return
            elif msg_type == "ping":
                await _send_text(writer, '{"type":"pong"}')
    finally:
        if writer is not None:
            if not completed:
                try:
                    await _send_text(
                        writer,
                        json.dumps({"type": "complete", "id": _SUBSCRIPTION_ID}),
                    )
                    await _send_close(writer, 1000)
                except Exception:
                    pass
            try:
                writer.close()
                await writer.wait_closed()
            except Exception:
                pass
