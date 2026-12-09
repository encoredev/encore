"""Redaction accepts the descriptors generated with the optional gRPC extra."""

import sys

import pytest

if sys.version_info < (3, 11):
    pytest.skip("protobuf-py requires Python 3.11", allow_module_level=True)
pytest.importorskip("protobuf")

from protobuf.wkt import FileDescriptorProto, FileDescriptorSet  # noqa: E402
from protobuf.wkt.google.protobuf.descriptor_pb import (  # noqa: E402
    DescriptorProto,
    FieldDescriptorProto,
    MethodDescriptorProto,
    ServiceDescriptorProto,
)

from encore.redaction import redactor  # noqa: E402


def method_descriptor(client_streaming=False, server_streaming=False):
    registry = FileDescriptorSet(
        file=[
            FileDescriptorProto(
                name="redaction.proto",
                package="probe",
                syntax="proto3",
                message_type=[
                    DescriptorProto(
                        name="Message",
                        field=[
                            FieldDescriptorProto(
                                name="token",
                                number=1,
                                type=FieldDescriptorProto.Type.STRING,
                                label=FieldDescriptorProto.Label.OPTIONAL,
                            )
                        ],
                    )
                ],
                service=[
                    ServiceDescriptorProto(
                        name="Check",
                        method=[
                            MethodDescriptorProto(
                                name="Run",
                                input_type=".probe.Message",
                                output_type=".probe.Message",
                                client_streaming=client_streaming,
                                server_streaming=server_streaming,
                            )
                        ],
                    )
                ],
            )
        ]
    ).to_registry()
    service = registry.service("probe.Check")
    assert service is not None
    method = service.methods[0]
    return method


@pytest.mark.parametrize(
    "client_streaming,server_streaming",
    [(False, False), (True, False), (False, True), (True, True)],
)
def test_protobuf_py_method_descriptor(client_streaming, server_streaming):
    method = method_descriptor(client_streaming, server_streaming)
    message_type = method.input.type
    original = message_type(token="synthetic-secret")
    wire = original.to_binary()
    rpc = redactor().grpc(method)
    for direction, streaming in [
        (rpc.request, client_streaming),
        (rpc.response, server_streaming),
    ]:
        exchange = direction(metadata=[], message=wire)
        result = exchange.message
        assert result is not None
        if streaming:
            assert result.body is None
            assert result.withheld == "streaming"
        else:
            assert result.body == message_type(token="[REDACTED]").to_binary()
            assert result.withheld is None
        assert original.token == "synthetic-secret"
        assert original.to_binary() == wire


def test_grpc_bridge_contract(monkeypatch):
    import json

    from encore import redaction

    calls = []

    class Runtime:
        def redact(self, spec, payload):
            spec = json.loads(spec)
            calls.append((spec, payload))
            return json.dumps(
                dict(
                    kind="grpc",
                    metadata=[["x-safe", "safe"]],
                    message=dict(kind="withheld", reason="streaming")
                    if spec["capture"]
                    else None,
                    trailers=[["x-trailer", "safe"]],
                )
            ).encode()

    monkeypatch.setattr(redaction, "runtime", Runtime)
    rpc = redactor().grpc(method_descriptor())
    for response in (False, True):
        direction = rpc.response if response else rpc.request
        for message in (None, b"", b"wire"):
            kwargs = dict(trailers=[("X-Trailer", "original")]) if response else {}
            result = direction(
                metadata=[("X-Meta", "original")], message=message, **kwargs
            )
            assert result.metadata == [("x-safe", "safe")]
            assert result.trailers == ([("x-trailer", "safe")] if response else [])
            assert result.message == (
                redaction.Payload(withheld="streaming") if message is not None else None
            )
            spec, payload = calls[-1]
            assert spec == dict(
                kind="grpc",
                service="probe.Check",
                method="Run",
                client_streaming=False,
                server_streaming=False,
                operation="exchange",
                response=response,
                capture=message is not None,
                metadata=[["X-Meta", "original"]],
                trailers=[["X-Trailer", "original"]] if response else [],
            )
            assert payload == (message if message is not None else b"")
