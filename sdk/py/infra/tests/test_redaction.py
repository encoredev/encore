import subprocess
import sys

from encore import redaction


def test_deployed_redaction_policy():
    sdk = redaction.redactor()
    request = sdk.http("GET", "/private/synthetic-secret")
    assert request.request_url() == redaction.RequestUrl(
        "/private/{id}", "/private/REDACTED", None
    )
    original = [
        ("User-Agent", "synthetic-agent"),
        ("X-Other", "ok"),
        ("X-Other", "two"),
    ]
    assert request.request(headers=original).headers == [
        ("user-agent", "[REDACTED]"),
        ("x-other", "ok"),
        ("x-other", "two"),
    ]
    assert original[0][1] == "synthetic-agent"
    assert sdk.http("GET", "/unknown").request_url() == redaction.RequestUrl(
        None, None, None
    )
    topic = sdk.topic("unknown")
    assert topic.publish(b'{"private":"synthetic"}').body is None
    assert topic.delivery("worker", b'{"private":"synthetic"}').body is None


def test_redaction_import_needs_no_optional_protobuf():
    subprocess.run(
        [
            sys.executable,
            "-c",
            (
                "import encore.redaction; import sys; "
                "assert not any(name == 'protobuf' or name.startswith('protobuf.') "
                "for name in sys.modules)"
            ),
        ],
        check=True,
    )


def test_middleware_uses_public_target_redaction(monkeypatch):
    from encore.server import _tracing

    calls = []
    original = redaction.redactor

    def deployed():
        calls.append(True)
        return original()

    monkeypatch.setattr(redaction, "redactor", deployed)
    assert _tracing.trace_metadata("GET", b"/private/synthetic-secret") == (
        "/private/{id}",
        "/private/REDACTED",
        None,
        None,
    )
    assert calls == [True]
    assert _tracing.trace_metadata("GET", b"/unknown") == (None, None, None, None)


def test_middleware_target_has_no_raw_fallback():
    from encore.server import _tracing

    for raw in (
        b"/unknown",
        b"/private/secret?token=secret",
        b"/private/secret#fragment",
        b"/private/\xff",
        None,
    ):
        assert _tracing.trace_metadata("GET", raw) == (None, None, None, None)


def test_http_bridge_contract(monkeypatch):
    import json

    calls = []

    class Runtime:
        def redact(self, spec, payload):
            spec = json.loads(spec)
            calls.append((spec, payload))
            if spec["operation"] == "request_url":
                result = dict(
                    kind="request_url",
                    route="/items/{id}",
                    path="/items/safe",
                    query="q=safe",
                )
            else:
                result = dict(
                    kind="http",
                    headers=[["x-safe", "safe"]],
                    body=(
                        dict(kind="recorded", body="", truncated=False)
                        if spec["capture"]
                        else None
                    ),
                )
            return json.dumps(result).encode()

    monkeypatch.setattr(redaction, "runtime", Runtime)
    http = redaction.redactor().http("POST", "/items/secret?q=secret")
    assert http.request_url() == redaction.RequestUrl(
        "/items/{id}", "/items/safe", "q=safe"
    )
    assert calls[-1] == (
        dict(
            kind="http",
            method="POST",
            target="/items/secret?q=secret",
            operation="request_url",
        ),
        b"",
    )
    original = [("X-Input", "café"), ("X-Input", "two")]
    for response in (False, True):
        direction = http.response if response else http.request
        for body in (None, b"", b"wire"):
            result = direction(headers=iter(original), body=body)
            assert result.headers == [("x-safe", "safe")]
            assert result.body == (redaction.Payload(b"") if body is not None else None)
            spec, payload = calls[-1]
            assert spec == dict(
                kind="http",
                method="POST",
                target="/items/secret?q=secret",
                operation="exchange",
                response=response,
                headers=[["X-Input", "café"], ["X-Input", "two"]],
                capture=body is not None,
            )
            assert payload == (body if body is not None else b"")
    assert original == [("X-Input", "café"), ("X-Input", "two")]


def test_topic_bridge_contract(monkeypatch):
    import base64
    import json

    calls = []

    class Runtime:
        def redact(self, spec, payload):
            calls.append((json.loads(spec), payload))
            return json.dumps(
                dict(
                    kind="recorded",
                    body=base64.b64encode(payload).decode(),
                    truncated=False,
                )
            ).encode()

    monkeypatch.setattr(redaction, "runtime", Runtime)
    topic = redaction.redactor().topic("events")
    assert not hasattr(topic, "message")
    for original in (b"", b"\x00\xff"):
        assert topic.publish(original) == redaction.Payload(original)
        assert calls[-1] == (
            dict(kind="topic", name="events", operation="publish"),
            original,
        )
        assert topic.delivery("worker", original) == redaction.Payload(original)
        assert calls[-1] == (
            dict(
                kind="topic", name="events", operation="delivery", subscription="worker"
            ),
            original,
        )
