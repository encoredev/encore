"""Redact telemetry copies using this service's deployed policy."""

from __future__ import annotations

import base64
import json
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, Iterable, Optional, Tuple

from ..internal.runtime import runtime

if TYPE_CHECKING:
    from protobuf import DescMethod

__all__ = [
    "Redactor",
    "Payload",
    "RequestUrl",
    "HttpExchange",
    "GrpcExchange",
    "redactor",
]

Headers = Iterable[Tuple[str, str]]


@dataclass(frozen=True)
class RequestUrl:
    """Redacted route template, path, and query (fields are ``None`` when unavailable)."""

    route: Optional[str]
    path: Optional[str]
    query: Optional[str]


@dataclass(frozen=True)
class Payload:
    """Redacted payload body to record, or the reason it was withheld.

    If both ``body`` and ``withheld`` are ``None``, omit the payload.
    """

    body: Optional[bytes] = None
    truncated: bool = False
    withheld: Optional[str] = None


@dataclass(frozen=True)
class HttpExchange:
    """Redacted HTTP headers and optional captured body."""

    headers: list[tuple[str, str]]
    body: Optional[Payload]


@dataclass(frozen=True)
class GrpcExchange:
    """Redacted gRPC metadata, optional captured message, and trailers."""

    metadata: list[tuple[str, str]]
    message: Optional[Payload]
    trailers: list[tuple[str, str]]


def _apply(spec: dict[str, Any], payload: bytes = b"") -> dict[str, Any]:
    return json.loads(runtime().redact(json.dumps(spec).encode("utf-8"), payload))


def _text_pairs(pairs: Headers) -> list[tuple[str, str]]:
    return [(name, value) for name, value in pairs]


def _decode_payload(result: dict[str, Any]) -> Payload:
    if result["kind"] == "recorded":
        return Payload(base64.b64decode(result["body"]), result["truncated"])
    return Payload(withheld=result.get("reason"))


@dataclass(frozen=True)
class _Http:
    _spec: dict[str, Any]

    def request_url(self) -> RequestUrl:
        """Return safe URL fields. Never substitute originals for absent fields."""
        result = _apply(dict(self._spec, operation="request_url"))
        return RequestUrl(result["route"], result["path"], result["query"])

    def _exchange(
        self, response: bool, headers: Headers, body: Optional[bytes]
    ) -> HttpExchange:
        result = _apply(
            dict(
                self._spec,
                operation="exchange",
                response=response,
                headers=_text_pairs(headers),
                capture=body is not None,
            ),
            body if body is not None else b"",
        )
        return HttpExchange(
            _text_pairs(result["headers"]),
            _decode_payload(result["body"]) if result["body"] is not None else None,
        )

    def request(
        self, *, headers: Headers, body: Optional[bytes] = None
    ) -> HttpExchange:
        """Redact original request headers and an optional complete wire body."""
        return self._exchange(False, headers, body)

    def response(
        self, *, headers: Headers, body: Optional[bytes] = None
    ) -> HttpExchange:
        """Redact original response headers and an optional complete wire body."""
        return self._exchange(True, headers, body)


@dataclass(frozen=True)
class _Grpc:
    _spec: dict[str, Any]

    def _exchange(
        self,
        response: bool,
        metadata: Headers,
        message: Optional[bytes],
        trailers: Headers = (),
    ) -> GrpcExchange:
        result = _apply(
            dict(
                self._spec,
                operation="exchange",
                response=response,
                metadata=_text_pairs(metadata),
                trailers=_text_pairs(trailers),
                capture=message is not None,
            ),
            message if message is not None else b"",
        )
        return GrpcExchange(
            _text_pairs(result["metadata"]),
            _decode_payload(result["message"])
            if result["message"] is not None
            else None,
            _text_pairs(result["trailers"]) if response else [],
        )

    def request(
        self, *, metadata: Headers, message: Optional[bytes] = None
    ) -> GrpcExchange:
        """Redact original metadata and an optional unframed protobuf message."""
        return self._exchange(False, metadata, message)

    def response(
        self,
        *,
        metadata: Headers,
        message: Optional[bytes] = None,
        trailers: Headers = (),
    ) -> GrpcExchange:
        """Redact original metadata, an optional message, and response trailers."""
        return self._exchange(True, metadata, message, trailers)


@dataclass(frozen=True)
class _Topic:
    _name: str

    def publish(self, original: bytes) -> Payload:
        """Redact a publish payload using the topic's deployed policy."""
        return _decode_payload(
            _apply(dict(kind="topic", name=self._name, operation="publish"), original)
        )

    def delivery(self, subscription: str, original: bytes) -> Payload:
        """Redact a delivery payload using the subscription's deployed policy."""
        return _decode_payload(
            _apply(
                dict(
                    kind="topic",
                    name=self._name,
                    operation="delivery",
                    subscription=subscription,
                ),
                original,
            )
        )


class Redactor:
    """Apply the service's deployed redaction policy without modifying traffic or emitting telemetry."""

    def http(self, method: str, path_and_query: str) -> _Http:
        """Select the policy for an HTTP method and original path with query."""
        return _Http(dict(kind="http", method=method, target=path_and_query))

    def grpc(self, descriptor: DescMethod) -> _Grpc:
        """Select the policy for a protobuf-py ``DescMethod``."""
        kind = descriptor.method_kind
        if kind not in {
            "unary",
            "client_streaming",
            "server_streaming",
            "bidi_streaming",
        }:
            raise ValueError("invalid gRPC method kind")
        return _Grpc(
            dict(
                kind="grpc",
                service=descriptor.parent.type_name,
                method=descriptor.name,
                client_streaming=kind in {"client_streaming", "bidi_streaming"},
                server_streaming=kind in {"server_streaming", "bidi_streaming"},
            )
        )

    def topic(self, name: str) -> _Topic:
        """Select the policy for a Pub/Sub topic name."""
        return _Topic(name)


def redactor() -> Redactor:
    """Return the process's deployed telemetry redactor."""
    return Redactor()
