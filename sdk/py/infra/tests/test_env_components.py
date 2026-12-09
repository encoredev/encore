"""Tests for looking up the app's services, frontends, and gateways."""

from __future__ import annotations

from collections.abc import Iterator

import pytest

from encore import env
from encore.env import FrontendMeta, GatewayMeta, _decode_components

RAW = {
    "gateways": {
        "api": {
            "name": "api",
            "url": "https://api.example.com/",
            "origins": ["https://api.example.com/", "*"],
        },
        "internal": {"name": "internal", "url": "", "origins": []},
    },
    "frontends": {
        "web-app": {
            "name": "web-app",
            "url": "https://example.com",
            "origins": ["https://example.com", "https://*.example.com"],
        },
    },
}


@pytest.fixture(autouse=True)
def components(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    monkeypatch.setattr(env, "_components", _decode_components(RAW))
    yield


def test_a_frontend_is_its_name_and_origins() -> None:
    web = env.frontend("web-app")
    assert web == FrontendMeta(
        name="web-app",
        url="https://example.com",
        origins=["https://example.com", "https://*.example.com"],
    )
    assert env.frontend(name="web-app") is web


def test_an_unknown_frontend_raises() -> None:
    # A name is spelled one way: `web_app` is not `web-app`.
    for name in ["web_app", "missing"]:
        with pytest.raises(
            RuntimeError, match=f"no URL is configured for frontend {name!r}"
        ):
            env.frontend(name)


def test_a_gateway_s_url_is_its_first_origin_without_a_trailing_slash() -> None:
    api = env.gateway("api")
    assert api == GatewayMeta(
        name="api",
        url="https://api.example.com",
        origins=["https://api.example.com/", "*"],
    )
    assert env.gateway(name="api") is api


def test_a_gateway_without_origins_or_of_no_name_raises() -> None:
    with pytest.raises(RuntimeError, match="configures no origins for it"):
        env.gateway("internal")
    with pytest.raises(RuntimeError, match="no gateway with that name"):
        env.gateway("a_pi")


def test_a_process_with_no_components_has_none_to_look_up() -> None:
    assert _decode_components({}) == ({}, {})
