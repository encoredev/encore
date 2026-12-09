"""An OTLP/gRPC receiver over cleartext HTTP/2, enough for one client.

Hand-rolled rather than built on grpcio: the SDK's tests have no gRPC
dependency. Request headers are not decoded; every request is taken as an
`Export` call, of traces or, for a receiver given as the metrics
destination, metrics.
"""

from __future__ import annotations

import base64
import socket
import struct
import threading

PREFACE = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"
DATA, HEADERS, SETTINGS, PING, GOAWAY = 0x0, 0x1, 0x4, 0x6, 0x7
END_STREAM, ACK, END_HEADERS, PADDED = 0x1, 0x1, 0x4, 0x8


class Receiver:
    """Serves on a free local port.

    `spans` holds (name, finished) received, `requests` every request's message.
    """

    def __init__(self) -> None:
        self.spans: list[tuple[str, bool]] = []
        self.requests: list[bytes] = []
        self._sock = socket.socket()
        self._sock.bind(("127.0.0.1", 0))
        self._sock.listen()
        self.endpoint = f"http://127.0.0.1:{self._sock.getsockname()[1]}"
        threading.Thread(target=self._accept, daemon=True).start()

    def close(self) -> None:
        self._sock.close()

    def _accept(self) -> None:
        while True:
            try:
                conn, _ = self._sock.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn: socket.socket) -> None:
        with conn:
            try:
                if _read(conn, len(PREFACE)) != PREFACE:
                    return
                _frame(conn, SETTINGS, 0, 0)
                bodies: dict[int, bytearray] = {}
                while True:
                    length, kind, flags, stream = struct.unpack(
                        ">I B B I", b"\x00" + _read(conn, 9)
                    )
                    payload = _read(conn, length)
                    stream &= 0x7FFFFFFF
                    if kind == SETTINGS and not flags & ACK:
                        _frame(conn, SETTINGS, ACK, 0)
                    elif kind == PING and not flags & ACK:
                        _frame(conn, PING, ACK, 0, payload)
                    elif kind == GOAWAY:
                        return
                    elif kind == DATA:
                        if flags & PADDED:
                            payload = payload[1 : len(payload) - payload[0]]
                        bodies.setdefault(stream, bytearray()).extend(payload)
                        if flags & END_STREAM:
                            self._respond(conn, stream, bytes(bodies.pop(stream)))
            except (OSError, ConnectionError):
                return

    def _respond(self, conn: socket.socket, stream: int, body: bytes) -> None:
        # gRPC frame: compression flag, length, message.
        self.requests.append(body[5:])
        try:
            self.spans.extend(_spans(body[5:]))
        except (IndexError, UnicodeDecodeError):
            pass
        _frame(
            conn,
            HEADERS,
            END_HEADERS,
            stream,
            b"\x88" + _header("content-type", "application/grpc"),
        )
        _frame(conn, DATA, 0, stream, b"\x00" * 5)
        _frame(
            conn, HEADERS, END_HEADERS | END_STREAM, stream, _header("grpc-status", "0")
        )


def _read(conn: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            raise ConnectionError("closed")
        buf.extend(chunk)
    return bytes(buf)


def _frame(
    conn: socket.socket, kind: int, flags: int, stream: int, payload: bytes = b""
) -> None:
    conn.sendall(
        struct.pack(">I B B I", len(payload), kind, flags, stream)[1:] + payload
    )


def _header(name: str, value: str) -> bytes:
    """An HPACK literal header field without indexing, new name."""
    n, v = name.encode(), value.encode()
    return b"\x00" + bytes([len(n)]) + n + bytes([len(v)]) + v


def _spans(buf: bytes) -> list[tuple[str, bool]]:
    """The (name, finished) spans of an `ExportTraceServiceRequest`."""
    out = []
    # ExportTraceServiceRequest{resource_spans=1}, ResourceSpans{scope_spans=2},
    # ScopeSpans{spans=2}, Span{name=5, end_time_unix_nano=8}.
    for rs in _fields(buf, 1):
        for ss in _fields(rs, 2):
            for span in _fields(ss, 2):
                name = b"".join(_fields(span, 5)).decode()
                end = b"".join(_fields(span, 8))
                out.append((name, any(end)))
    return out


def _fields(buf: bytes, want: int) -> list[bytes]:
    """The raw values of field `want` in protobuf message `buf`."""
    out = []
    i = 0

    def varint() -> int:
        nonlocal i
        n = shift = 0
        while True:
            b = buf[i]
            i += 1
            n |= (b & 0x7F) << shift
            if b < 0x80:
                return n
            shift += 7

    while i < len(buf):
        key = varint()
        field, wire = key >> 3, key & 7
        start = i
        if wire == 0:
            varint()
        elif wire == 1:
            i += 8
        elif wire == 2:
            n = varint()
            start = i
            i += n
        elif wire == 5:
            i += 4
        else:
            raise IndexError(f"wire type {wire}")
        if field == want:
            out.append(buf[start:i])
    return out


def runtime_config(
    collector: str,
    total_secs: int | None = None,
    env_type: int | None = None,
    metrics: str | None = None,
    redact_item_id: bool = False,
    orders_schema: bool = False,
) -> str:
    """Return a base64-encoded runtime configuration for a local collector.

    Args:
        collector: The collector endpoint to export telemetry to.
        total_secs: The shutdown deadline in seconds, when specified.
        env_type: The Environment.Type value, when specified.
        metrics: The endpoint to export metrics to, when specified.
        redact_item_id: Redact the item route parameter in telemetry.
        orders_schema: Deploy the HTTP, GraphQL, and gRPC order routes.
    """

    def varint(n: int) -> bytes:
        out = bytearray()
        while True:
            b = n & 0x7F
            n >>= 7
            out.append(b | (0x80 if n else 0))
            if not n:
                return bytes(out)

    def msg(field: int, body: bytes) -> bytes:
        return varint((field << 3) | 2) + varint(len(body)) + body

    def s(field: int, value: str) -> bytes:
        return msg(field, value.encode())

    def enum(field: int, value: int) -> bytes:
        return varint(field << 3) + varint(value)

    # Environment{app_id=1, env_name=4, env_type=5}
    environment = s(1, "app") + s(4, "test")
    if env_type is not None:
        environment += enum(5, env_type)
    # Observability{tracing=1, metrics=2}; TracingProvider{otlp_grpc=11};
    # MetricsProvider{otlp_grpc=15}; OtlpGrpc{endpoint=1}.
    observability = msg(1, msg(11, s(1, collector)))
    if metrics is not None:
        observability += msg(2, msg(15, s(1, metrics)))
    hosted = s(1, "svc")
    if redact_item_id:
        endpoint = s(1, "item") + msg(
            3, s(3, "user-agent") + s(5, "token") + s(6, "item_id")
        )
        hosted += msg(4, s(1, "/items/{item_id}") + s(2, "GET") + msg(3, endpoint))
    if orders_schema:
        endpoint = s(1, "order") + msg(
            3, s(3, "user-agent") + s(5, "token") + s(6, "schema_id")
        )
        hosted += msg(4, s(1, "/orders/{schema_id}") + s(2, "GET") + msg(3, endpoint))
        for path, name in [("/graphql", "graphql"), ("/orders.Orders/Get", "Get")]:
            hosted += msg(4, s(1, path) + s(2, "POST") + msg(3, s(1, name)))
    deployment = msg(5, hosted) + msg(7, observability)
    if total_secs is not None:
        deployment += msg(9, msg(1, enum(1, total_secs)))
    # RuntimeConfig{environment=1, deployment=3}
    cfg = msg(1, environment) + msg(3, deployment)
    return base64.b64encode(cfg).decode()


def metrics(buf: bytes) -> list[dict]:
    """Return the metrics of an `ExportMetricsServiceRequest`.

    Each is its resource's `service.name`, scope name, name, unit, kind
    (`sum`, `gauge`, `histogram`), and points, each `(attributes, value,
    exemplar span ids)`, a histogram's value `(count, sum, bounds)`.
    """
    out = []
    # ExportMetricsServiceRequest{resource_metrics=1}; ResourceMetrics{
    # resource=1, scope_metrics=2}; Resource{attributes=1}; ScopeMetrics{
    # scope=1, metrics=2}; InstrumentationScope{name=1}; Metric{name=1,
    # unit=3, gauge=5, sum=7, histogram=9}; Gauge, Sum, Histogram{
    # data_points=1}.
    for rm in _fields(buf, 1):
        resource = _attributes(b"".join(_fields(rm, 1)), 1)
        for sm in _fields(rm, 2):
            scope = b"".join(_fields(b"".join(_fields(sm, 1)), 1)).decode()
            for m in _fields(sm, 2):
                for kind, field in [("gauge", 5), ("sum", 7), ("histogram", 9)]:
                    for data in _fields(m, field):
                        out.append(
                            {
                                "service": resource.get("service.name"),
                                "scope": scope,
                                "name": b"".join(_fields(m, 1)).decode(),
                                "unit": b"".join(_fields(m, 3)).decode(),
                                "kind": kind,
                                "points": [
                                    _point(p, kind == "histogram")
                                    for p in _fields(data, 1)
                                ],
                            }
                        )
    return out


def _point(p: bytes, histogram: bool) -> tuple:
    if histogram:
        # HistogramDataPoint{count=4, sum=5, explicit_bounds=7, attributes=9}
        bounds = b"".join(_fields(p, 7))
        value = (
            struct.unpack("<Q", _fields(p, 4)[0])[0],
            struct.unpack("<d", _fields(p, 5)[0])[0],
            list(struct.unpack(f"<{len(bounds) // 8}d", bounds)),
        )
        return _attributes(p, 9), value, []
    # NumberDataPoint{as_double=4, exemplars=5, as_int=6, attributes=7};
    # Exemplar{span_id=4}
    double = _fields(p, 4)
    value = (
        struct.unpack("<d", double[0])[0]
        if double
        else struct.unpack("<q", _fields(p, 6)[0])[0]
    )
    exemplars = [b"".join(_fields(e, 4)) for e in _fields(p, 5)]
    return _attributes(p, 7), value, exemplars


def _attributes(buf: bytes, field: int) -> dict:
    """Return scalar attributes.

    KeyValue{key=1, value=2}; AnyValue{string=1, bool=2, int=3, double=4}.
    """
    out = {}
    for kv in _fields(buf, field):
        key = b"".join(_fields(kv, 1)).decode()
        value = b"".join(_fields(kv, 2))
        if s := _fields(value, 1):
            out[key] = s[0].decode()
        elif b := _fields(value, 2):
            out[key] = bool(_varint(b[0]))
        elif n := _fields(value, 3):
            i = _varint(n[0])
            out[key] = i - (1 << 64) if i >= 1 << 63 else i
        elif d := _fields(value, 4):
            out[key] = struct.unpack("<d", d[0])[0]
    return out


def _varint(buf: bytes) -> int:
    n = shift = 0
    for b in buf:
        n |= (b & 0x7F) << shift
        shift += 7
    return n


def span_details(buf: bytes) -> list[dict]:
    """The finished spans of an `ExportTraceServiceRequest`, decoded.

    Each has its scope, name, kind, trace, span and parent ids (hex), scalar
    attributes, event names, and status code.
    """
    out = []
    # ResourceSpans{scope_spans=2}; ScopeSpans{scope=1, spans=2};
    # InstrumentationScope{name=1}; Span{trace_id=1, span_id=2,
    # parent_span_id=4, name=5, kind=6, end_time_unix_nano=8, attributes=9,
    # events=11, status=15}; Event{name=2}; Status{code=3}.
    for rs in _fields(buf, 1):
        for ss in _fields(rs, 2):
            scope = b"".join(_fields(b"".join(_fields(ss, 1)), 1)).decode()
            for span in _fields(ss, 2):
                if not any(b"".join(_fields(span, 8))):
                    continue
                status = b"".join(_fields(span, 15))
                out.append(
                    {
                        "scope": scope,
                        "name": b"".join(_fields(span, 5)).decode(),
                        "kind": _varint(b"".join(_fields(span, 6))),
                        "trace_id": b"".join(_fields(span, 1)).hex(),
                        "span_id": b"".join(_fields(span, 2)).hex(),
                        "parent_span_id": b"".join(_fields(span, 4)).hex(),
                        "attributes": dict(_attribute(kv) for kv in _fields(span, 9)),
                        "events": [
                            b"".join(_fields(e, 2)).decode() for e in _fields(span, 11)
                        ],
                        "status": _varint(b"".join(_fields(status, 3))),
                    }
                )
    return out


def _varint(raw: bytes) -> int:
    n = shift = 0
    for b in raw:
        n |= (b & 0x7F) << shift
        shift += 7
    return n


def _attribute(kv: bytes) -> tuple[str, object]:
    """A `KeyValue`'s key and scalar value: AnyValue{string=1, bool=2, int=3, double=4}."""
    key = b"".join(_fields(kv, 1)).decode()
    value = b"".join(_fields(kv, 2))
    if s := _fields(value, 1):
        return key, s[0].decode()
    if b := _fields(value, 2):
        return key, bool(_varint(b[0]))
    if i := _fields(value, 3):
        return key, _varint(i[0])
    if d := _fields(value, 4):
        return key, struct.unpack("<d", d[0])[0]
    return key, None
